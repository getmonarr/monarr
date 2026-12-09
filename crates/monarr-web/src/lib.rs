pub mod arr_compat;
mod assets;
pub mod auth;
mod cache;
pub mod globe;
pub mod livetv_routes;
pub(crate) use cache::*;
pub mod parity_routes;
pub mod prowlarr_routes;
pub mod radarr_compat;
pub mod seerr_compat;
pub mod sonarr_compat;
pub mod transfer_ops;

use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Extension, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use monarr_core::config::WebConfig;
use monarr_core::{
    redact_url_secrets, AddTransferRequest, CatalogItem, DeletePolicy, EventBus, MediaKind, Module,
    ModuleId, MonarrError, MonarrEvent, Result, SearchQuery, SecretString, TransferAction,
    TransferInfo, TransferSource, TransferState,
};
use monarr_kernel::{
    read_bounded_json, validate_http_url_with_policy, ControlPlane, HttpClientPool, IpScopePolicy,
    McpHttpAuthContext, McpHttpAuthError, McpHttpBridge,
};
use monarr_scoring::{parse_episode_title, parse_movie_title};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

#[derive(Clone)]
pub struct WebAppState {
    pub cfg: WebConfig,
    pub control: Arc<dyn ControlPlane>,
    pub mcp: Option<Arc<dyn McpHttpBridge>>,
    pub events: EventBus,
}

/// Request-scoped snapshot of the effective (live-reloaded or boot) `WebConfig`.
#[derive(Clone)]
pub(crate) struct EffectiveWebConfig(pub(crate) Arc<WebConfig>);

pub use auth::internal_session_auth_header;

const MAX_TELEMETRY_ROUTES: usize = 512;
const MAX_TELEMETRY_ERRORS: usize = 200;
const MAX_ACTIVE_SITE_ERRORS: usize = 64;
const AUTO_REMEDIATE_COOLDOWN: Duration = Duration::from_secs(15 * 60);
const AUTO_REMEDIATE_MAX_PER_HOUR: usize = 6;
const MAX_CONCURRENT_WS_CONNECTIONS: usize = 32;
pub(crate) const WS_PING_INTERVAL: Duration = Duration::from_secs(30);
pub(crate) const WS_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
pub const INTERNAL_AUTH_FAILED_HEADER: &str = "x-monarr-auth-failed";

fn is_unsafe_unsigned_artwork_url(s: &str) -> bool {
    let trimmed = s.trim();
    let Some(pos) = trimmed.find("/api/v1/artwork/") else {
        return false;
    };
    let after = &trimmed[pos..];
    let after = after.split('#').next().unwrap_or(after);
    let Some((_, query)) = after.split_once('?') else {
        return true;
    };
    !query.split('&').any(|pair| {
        pair.strip_prefix("sig=")
            .is_some_and(|val| !val.trim().is_empty())
    })
}

fn sanitize_unsigned_artwork_urls(val: &mut Value) {
    match val {
        Value::String(s) => {
            if is_unsafe_unsigned_artwork_url(s) {
                *val = Value::Null;
            }
        }
        Value::Array(arr) => {
            for item in arr {
                sanitize_unsigned_artwork_urls(item);
            }
        }
        Value::Object(map) => {
            map.retain(|_, v| !matches!(v, Value::String(s) if is_unsafe_unsigned_artwork_url(s)));
            for (_, v) in map.iter_mut() {
                sanitize_unsigned_artwork_urls(v);
            }
        }
        _ => {}
    }
}

fn enrich_library_item_value(item: &CatalogItem, now: chrono::DateTime<chrono::Utc>) -> Value {
    let (avail_state, eff_date) = classify_movie_availability(item, now);
    let mut val = serde_json::to_value(item).unwrap_or(Value::Null);
    if let Some(obj) = val.as_object_mut() {
        obj.insert("availability_state".into(), json!(avail_state));
        obj.insert("effective_release_date".into(), json!(eff_date));
    }
    sanitize_unsigned_artwork_urls(&mut val);
    val
}

fn apply_plex_enrichment_to_value(val: &mut Value, item_id: &str, art_enrich: &Value) {
    let mode = art_enrich
        .get("artwork_mode")
        .and_then(Value::as_str)
        .unwrap_or("fallback");
    let Some(entry) = art_enrich.get("items").and_then(|m| m.get(item_id)) else {
        sanitize_unsigned_artwork_urls(val);
        return;
    };
    let Some(obj) = val.as_object_mut() else {
        return;
    };

    if let Some(px) = entry.get("plex") {
        obj.insert("plex".to_string(), px.clone());
    } else if entry.get("matched").is_some() {
        obj.insert("plex".to_string(), entry.clone());
    }

    if let Some(signed_poster) = entry
        .get("signed_poster_url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && !is_unsafe_unsigned_artwork_url(s))
    {
        if let Some(meta) = obj.get_mut("metadata_json").and_then(Value::as_object_mut) {
            meta.insert("poster_url".to_string(), json!(signed_poster));
        }
    } else if !mode.eq_ignore_ascii_case("off") {
        if let Some(signed_legacy) = entry
            .get("signed_artwork_url")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && !is_unsafe_unsigned_artwork_url(s))
        {
            let has_native_poster = obj
                .get("metadata_json")
                .and_then(|m| m.get("poster_url"))
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty() && !is_unsafe_unsigned_artwork_url(s));
            if mode.eq_ignore_ascii_case("prefer_plex") || !has_native_poster {
                if let Some(meta) = obj.get_mut("metadata_json").and_then(Value::as_object_mut) {
                    meta.insert("poster_url".to_string(), json!(signed_legacy));
                }
            }
        }
    }

    if let Some(signed_fanart) = entry
        .get("signed_fanart_url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && !is_unsafe_unsigned_artwork_url(s))
    {
        if let Some(meta) = obj.get_mut("metadata_json").and_then(Value::as_object_mut) {
            meta.insert("fanart_url".to_string(), json!(signed_fanart));
        }
    }

    if entry.get("poster_source").is_some()
        || entry.get("fanart_source").is_some()
        || entry.get("poster_pinned").is_some()
        || entry.get("fanart_pinned").is_some()
    {
        obj.insert(
            "artwork".to_string(),
            json!({
                "poster_source": entry.get("poster_source").cloned().unwrap_or(Value::Null),
                "fanart_source": entry.get("fanart_source").cloned().unwrap_or(Value::Null),
                "poster_pinned": entry.get("poster_pinned").and_then(Value::as_bool).unwrap_or(false),
                "fanart_pinned": entry.get("fanart_pinned").and_then(Value::as_bool).unwrap_or(false),
            }),
        );
    }
    sanitize_unsigned_artwork_urls(val);
}

pub(crate) fn bytes_json_response(bytes: Bytes) -> Response {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        bytes,
    )
        .into_response()
}

#[derive(Debug, Default, Clone, Serialize)]
struct RouteStats {
    count: u64,
    errors_4xx: u64,
    errors_5xx: u64,
    total_ms: u64,
    max_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
struct HttpErrorRecord {
    at: String,
    method: String,
    path: String,
    status: u16,
    duration_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
struct ClientErrorRecord {
    at: String,
    kind: String,
    message: String,
    source: String,
    line: Option<u32>,
    col: Option<u32>,
    tab: String,
}

#[derive(Debug, Deserialize)]
struct ClientErrorBody {
    kind: Option<String>,
    severity: Option<String>,
    message: String,
    source: Option<String>,
    line: Option<u32>,
    col: Option<u32>,
    tab: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ErrorConfigBody {
    auto_remediate_enabled: bool,
}

#[derive(Debug, Clone, Serialize)]
struct ActiveErrorEntry {
    fingerprint: String,
    severity: String,
    kind: String,
    source: String,
    route_or_tab: String,
    message: String,
    count: u64,
    first_seen: String,
    last_seen: String,
    dismissed: bool,
    remediation_stage: String,
    root_cause: Option<String>,
    plan: Option<String>,
    summary: Option<String>,
    branch: Option<String>,
    pr_url: Option<String>,
    diff_stat: Option<String>,
    #[serde(skip_serializing)]
    last_remediated_instant: Option<Instant>,
}

#[derive(Default)]
struct TelemetryBuffers {
    routes: HashMap<String, RouteStats>,
    recent_http_errors: VecDeque<HttpErrorRecord>,
    recent_client_errors: VecDeque<ClientErrorRecord>,
    active_errors: VecDeque<ActiveErrorEntry>,
    remediate_runs_hour: VecDeque<Instant>,
}

pub(crate) struct WebTelemetryState {
    started_at: Instant,
    started_utc: String,
    total_requests: AtomicU64,
    in_flight: AtomicU64,
    max_in_flight: AtomicU64,
    status_1xx: AtomicU64,
    status_2xx: AtomicU64,
    status_3xx: AtomicU64,
    status_4xx: AtomicU64,
    status_5xx: AtomicU64,
    status_503_module_unavailable: AtomicU64,
    slow_requests_gt_1s: AtomicU64,
    ws_events_active: AtomicU64,
    ws_globe_active: AtomicU64,
    ws_total_connected: AtomicU64,
    ws_errors: AtomicU64,
    ws_conn_sem: Arc<Semaphore>,
    auto_remediate_enabled: AtomicBool,
    remediate_semaphore: Arc<Semaphore>,
    events: Option<EventBus>,
    assistant_url: String,
    buffers: Mutex<TelemetryBuffers>,
}

impl WebTelemetryState {
    pub(crate) fn with_runtime(events: EventBus, assistant_url: String) -> Self {
        Self::new_inner(Some(events), assistant_url)
    }

    pub(crate) fn try_acquire_ws_permit(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        Arc::clone(&self.ws_conn_sem).try_acquire_owned().ok()
    }

    fn new_inner(events: Option<EventBus>, assistant_url: String) -> Self {
        Self {
            started_at: Instant::now(),
            started_utc: chrono::Utc::now().to_rfc3339(),
            total_requests: AtomicU64::new(0),
            in_flight: AtomicU64::new(0),
            max_in_flight: AtomicU64::new(0),
            status_1xx: AtomicU64::new(0),
            status_2xx: AtomicU64::new(0),
            status_3xx: AtomicU64::new(0),
            status_4xx: AtomicU64::new(0),
            status_5xx: AtomicU64::new(0),
            status_503_module_unavailable: AtomicU64::new(0),
            slow_requests_gt_1s: AtomicU64::new(0),
            ws_events_active: AtomicU64::new(0),
            ws_globe_active: AtomicU64::new(0),
            ws_total_connected: AtomicU64::new(0),
            ws_errors: AtomicU64::new(0),
            ws_conn_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_WS_CONNECTIONS)),
            auto_remediate_enabled: AtomicBool::new(true),
            remediate_semaphore: Arc::new(Semaphore::new(1)),
            events,
            assistant_url,
            buffers: Mutex::new(TelemetryBuffers::default()),
        }
    }

    fn record_http(
        &self,
        method: &str,
        raw_path: &str,
        status: u16,
        duration_ms: u64,
        is_module_unavailable: bool,
    ) {
        self.total_requests.fetch_add(1, Ordering::Relaxed);
        if is_module_unavailable {
            self.status_503_module_unavailable
                .fetch_add(1, Ordering::Relaxed);
        } else {
            match status {
                100..=199 => {
                    self.status_1xx.fetch_add(1, Ordering::Relaxed);
                }
                200..=299 => {
                    self.status_2xx.fetch_add(1, Ordering::Relaxed);
                }
                300..=399 => {
                    self.status_3xx.fetch_add(1, Ordering::Relaxed);
                }
                400..=499 => {
                    self.status_4xx.fetch_add(1, Ordering::Relaxed);
                }
                500..=599 => {
                    self.status_5xx.fetch_add(1, Ordering::Relaxed);
                }
                _ => {}
            }
        }
        if duration_ms > 1000 {
            self.slow_requests_gt_1s.fetch_add(1, Ordering::Relaxed);
        }

        let norm_path = normalize_route_path(raw_path);
        let route_key = format!("{method} {norm_path}");
        let mut guard = self.buffers.lock().unwrap_or_else(|e| e.into_inner());
        let key =
            if guard.routes.contains_key(&route_key) || guard.routes.len() < MAX_TELEMETRY_ROUTES {
                route_key
            } else {
                "other".to_string()
            };
        let entry = guard.routes.entry(key).or_default();
        entry.count = entry.count.saturating_add(1);
        entry.total_ms = entry.total_ms.saturating_add(duration_ms);
        entry.max_ms = entry.max_ms.max(duration_ms);
        if !is_module_unavailable {
            if (400..=499).contains(&status) {
                entry.errors_4xx = entry.errors_4xx.saturating_add(1);
            } else if status >= 500 {
                entry.errors_5xx = entry.errors_5xx.saturating_add(1);
            }

            if status >= 400 {
                if guard.recent_http_errors.len() >= MAX_TELEMETRY_ERRORS {
                    guard.recent_http_errors.pop_front();
                }
                guard.recent_http_errors.push_back(HttpErrorRecord {
                    at: chrono::Utc::now().to_rfc3339(),
                    method: truncate_ascii(method, 16),
                    path: truncate_ascii(&norm_path, 120),
                    status,
                    duration_ms,
                });
            }
        }
    }

    pub(crate) fn record_ws_error(&self) {
        self.ws_errors.fetch_add(1, Ordering::Relaxed);
    }

    fn record_client_error(&self, req: &ClientErrorBody) {
        let mut guard = self.buffers.lock().unwrap_or_else(|e| e.into_inner());
        if guard.recent_client_errors.len() >= MAX_TELEMETRY_ERRORS {
            guard.recent_client_errors.pop_front();
        }
        let rec = ClientErrorRecord {
            at: chrono::Utc::now().to_rfc3339(),
            kind: truncate_ascii(req.kind.as_deref().unwrap_or("error"), 32),
            message: truncate_ascii(req.message.trim(), 500),
            source: truncate_ascii(req.source.as_deref().unwrap_or(""), 200),
            line: req.line,
            col: req.col,
            tab: truncate_ascii(req.tab.as_deref().unwrap_or(""), 64),
        };
        warn!(
            kind = %rec.kind,
            tab = %rec.tab,
            source = %rec.source,
            line = ?rec.line,
            msg = %rec.message,
            "browser client error reported"
        );
        guard.recent_client_errors.push_back(rec);
    }

    fn errors_snapshot(&self) -> Value {
        let guard = self.buffers.lock().unwrap_or_else(|e| e.into_inner());
        let items: Vec<ActiveErrorEntry> = guard.active_errors.iter().rev().cloned().collect();
        let active_count = items.iter().filter(|it| !it.dismissed).count();
        json!({
            "auto_remediate_enabled": self.auto_remediate_enabled.load(Ordering::Relaxed),
            "active_count": active_count,
            "total_count": items.len(),
            "items": items,
        })
    }

    fn dismiss_error(&self, fingerprint: &str) -> bool {
        let mut guard = self.buffers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard
            .active_errors
            .iter_mut()
            .find(|it| it.fingerprint == fingerprint)
        {
            entry.dismissed = true;
            return true;
        }
        false
    }

    #[allow(dead_code)]
    fn snapshot(&self) -> Value {
        self.snapshot_with_rss(read_process_rss_bytes_cached())
    }

    fn snapshot_with_rss(&self, rss_bytes: Option<u64>) -> Value {
        let guard = self.buffers.lock().unwrap_or_else(|e| e.into_inner());
        let mut routes: Vec<Value> = guard
            .routes
            .iter()
            .map(|(route, s)| {
                let avg_ms = if s.count > 0 {
                    (s.total_ms as f64 / s.count as f64 * 100.0).round() / 100.0
                } else {
                    0.0
                };
                json!({
                    "route": route,
                    "count": s.count,
                    "errors_4xx": s.errors_4xx,
                    "errors_5xx": s.errors_5xx,
                    "avg_ms": avg_ms,
                    "max_ms": s.max_ms,
                })
            })
            .collect();
        routes.sort_by(|a, b| {
            let am = b.get("max_ms").and_then(Value::as_u64).unwrap_or(0);
            let bm = a.get("max_ms").and_then(Value::as_u64).unwrap_or(0);
            am.cmp(&bm)
        });
        routes.truncate(60);

        let recent_http_errors: Vec<HttpErrorRecord> = guard
            .recent_http_errors
            .iter()
            .rev()
            .take(100)
            .cloned()
            .collect();
        let recent_client_errors: Vec<ClientErrorRecord> = guard
            .recent_client_errors
            .iter()
            .rev()
            .take(100)
            .cloned()
            .collect();

        let active_stack_errors = guard.active_errors.iter().filter(|e| !e.dismissed).count();
        json!({
            "uptime_secs": self.started_at.elapsed().as_secs(),
            "started_utc": self.started_utc,
            "process_rss_bytes": rss_bytes,
            "http": {
                "total_requests": self.total_requests.load(Ordering::Relaxed),
                "in_flight": self.in_flight.load(Ordering::Relaxed),
                "max_in_flight": self.max_in_flight.load(Ordering::Relaxed),
                "status_1xx": self.status_1xx.load(Ordering::Relaxed),
                "status_2xx": self.status_2xx.load(Ordering::Relaxed),
                "status_3xx": self.status_3xx.load(Ordering::Relaxed),
                "status_4xx": self.status_4xx.load(Ordering::Relaxed),
                "status_5xx": self.status_5xx.load(Ordering::Relaxed),
                "status_503_module_unavailable": self.status_503_module_unavailable.load(Ordering::Relaxed),
                "slow_requests_gt_1s": self.slow_requests_gt_1s.load(Ordering::Relaxed),
            },
            "websocket": {
                "ws_events_active": self.ws_events_active.load(Ordering::Relaxed),
                "ws_globe_active": self.ws_globe_active.load(Ordering::Relaxed),
                "ws_total_connected": self.ws_total_connected.load(Ordering::Relaxed),
                "ws_errors": self.ws_errors.load(Ordering::Relaxed),
            },
            "routes": routes,
            "recent_http_errors": recent_http_errors,
            "recent_client_errors": recent_client_errors,
            "client_error_count": guard.recent_client_errors.len(),
            "active_stack_error_count": active_stack_errors,
            "auto_remediate_enabled": self.auto_remediate_enabled.load(Ordering::Relaxed),
        })
    }
}

fn error_fingerprint(kind: &str, source: &str, route_or_tab: &str, message: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for part in [kind, "|", source, "|", route_or_tab, "|", message] {
        for b in part.bytes() {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    let kind_slug = monarr_core::normalize_incident_slug(kind);
    let target_slug = monarr_core::normalize_incident_slug(route_or_tab);
    format!("{kind_slug}:{target_slug}:{hash:08x}")
}

fn capture_site_error(
    tel: &Arc<WebTelemetryState>,
    severity: &str,
    kind: &str,
    source: &str,
    route_or_tab: &str,
    message: &str,
    force_remediate: bool,
) -> String {
    let sev = if severity.eq_ignore_ascii_case("warning") {
        "warning".to_string()
    } else {
        "error".to_string()
    };
    let clean_kind = truncate_ascii(kind.trim(), 32);
    let clean_src = truncate_ascii(source.trim(), 120);
    let clean_route = truncate_ascii(route_or_tab.trim(), 120);
    let clean_msg = truncate_ascii(message.trim(), 800);
    let fp = error_fingerprint(&clean_kind, &clean_src, &clean_route, &clean_msg);
    let now_utc = chrono::Utc::now();
    let now_str = now_utc.to_rfc3339();

    let (count, should_dispatch, entry_snapshot) = {
        let mut guard = tel.buffers.lock().unwrap_or_else(|e| e.into_inner());
        let now_inst = Instant::now();
        while let Some(&front) = guard.remediate_runs_hour.front() {
            if now_inst.saturating_duration_since(front) >= Duration::from_secs(3600) {
                guard.remediate_runs_hour.pop_front();
            } else {
                break;
            }
        }
        let hour_budget_ok = guard.remediate_runs_hour.len() < AUTO_REMEDIATE_MAX_PER_HOUR;

        let idx_opt = guard
            .active_errors
            .iter()
            .position(|it| it.fingerprint == fp);
        let idx = if let Some(pos) = idx_opt {
            pos
        } else {
            if guard.active_errors.len() >= MAX_ACTIVE_SITE_ERRORS {
                guard.active_errors.pop_front();
            }
            guard.active_errors.push_back(ActiveErrorEntry {
                fingerprint: fp.clone(),
                severity: sev.clone(),
                kind: clean_kind.clone(),
                source: clean_src.clone(),
                route_or_tab: clean_route.clone(),
                message: clean_msg.clone(),
                count: 0,
                first_seen: now_str.clone(),
                last_seen: now_str.clone(),
                dismissed: false,
                remediation_stage: "captured".to_string(),
                root_cause: None,
                plan: None,
                summary: None,
                branch: None,
                pr_url: None,
                diff_stat: None,
                last_remediated_instant: None,
            });
            guard.active_errors.len() - 1
        };

        let entry = &mut guard.active_errors[idx];
        entry.count = entry.count.saturating_add(1);
        entry.last_seen = now_str.clone();
        entry.dismissed = false;
        if sev == "error" {
            entry.severity = "error".to_string();
        }

        let cooldown_ok = entry
            .last_remediated_instant
            .is_none_or(|t| now_inst.saturating_duration_since(t) >= AUTO_REMEDIATE_COOLDOWN);
        let auto_ok = tel.auto_remediate_enabled.load(Ordering::Relaxed)
            && cooldown_ok
            && hour_budget_ok
            && entry.remediation_stage != "researching_and_planning";
        let dispatch = (force_remediate || auto_ok) && !tel.assistant_url.is_empty();
        let snap = entry.clone();
        (snap.count, dispatch, snap)
    };

    if let Some(ref bus) = tel.events {
        bus.publish(MonarrEvent::SiteErrorCaptured {
            fingerprint: fp.clone(),
            severity: sev,
            source: clean_src,
            message: clean_msg,
            route_or_tab: clean_route,
            count,
            at: now_utc,
        });
    }

    if should_dispatch {
        spawn_auto_remediate(Arc::clone(tel), entry_snapshot, false);
    }

    fp
}

fn spawn_auto_remediate(tel: Arc<WebTelemetryState>, entry: ActiveErrorEntry, force: bool) {
    let Ok(permit) = Arc::clone(&tel.remediate_semaphore).try_acquire_owned() else {
        return;
    };
    let now_inst = Instant::now();
    {
        let mut guard = tel.buffers.lock().unwrap_or_else(|e| e.into_inner());
        guard.remediate_runs_hour.push_back(now_inst);
        if let Some(cur) = guard
            .active_errors
            .iter_mut()
            .find(|it| it.fingerprint == entry.fingerprint)
        {
            cur.remediation_stage = "researching_and_planning".to_string();
            cur.last_remediated_instant = Some(now_inst);
        }
    }

    if let Some(ref bus) = tel.events {
        bus.publish(MonarrEvent::AutoRemediationUpdated {
            fingerprint: entry.fingerprint.clone(),
            stage: "researching_and_planning".to_string(),
            summary: "AGY is researching root cause & drafting a first-principles plan...".into(),
            plan_excerpt: None,
            branch: None,
            pr_url: None,
            at: chrono::Utc::now(),
        });
    }

    tokio::spawn(async move {
        let _permit = permit;
        let url = format!(
            "{}/v1/auto-remediate",
            tel.assistant_url.trim_end_matches('/')
        );
        let recent_events = tel
            .events
            .as_ref()
            .map(|b| b.recent(15))
            .unwrap_or_default();
        let mut body = json!({
            "fingerprint": entry.fingerprint,
            "severity": entry.severity,
            "event_type": entry.kind,
            "title": if entry.route_or_tab.is_empty() {
                format!("{}: {}", entry.kind, entry.source)
            } else {
                entry.route_or_tab.clone()
            },
            "summary": entry.message,
            "kind": entry.kind,
            "source": entry.source,
            "route_or_tab": entry.route_or_tab,
            "message": entry.message,
            "count": entry.count,
            "raw_event": {
                "kind": entry.kind,
                "source": entry.source,
                "route_or_tab": entry.route_or_tab,
                "message": entry.message,
                "count": entry.count,
            },
            "recent_events": recent_events,
            "apply": true,
            "auto_repair": true,
            "force": force,
            "async_mode": true,
        });
        monarr_core::secret::redact_json_secrets(&mut body);
        let (status, resp) = assistant_json_post(url, body, 15).await;
        let inc = resp.get("incident").and_then(Value::as_object);
        let skipped_reason = resp.get("skipped").and_then(Value::as_str);
        let stage = if skipped_reason.is_some() {
            "skipped".to_string()
        } else if resp.get("queued").and_then(Value::as_bool) == Some(true)
            || resp.get("deduped").and_then(Value::as_bool) == Some(true)
        {
            inc.and_then(|o| o.get("status"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| "queued".to_string())
        } else {
            resp.get("stage")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| {
                    if status.is_success() && resp.get("ok").and_then(Value::as_bool) == Some(true)
                    {
                        "queued".to_string()
                    } else {
                        "failed".to_string()
                    }
                })
        };
        let root_cause = resp
            .get("root_cause")
            .and_then(Value::as_str)
            .map(|s| truncate_ascii(s, 1500));
        let plan = resp
            .get("plan")
            .and_then(Value::as_str)
            .map(|s| truncate_ascii(s, 2500));
        let branch = resp
            .get("branch")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let pr_url = resp
            .get("pr_url")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let diff_stat = resp
            .get("diff_stat")
            .and_then(Value::as_str)
            .map(|s| truncate_ascii(s, 1200));
        let summary = skipped_reason
            .map(|reason| format!("Skipped by assistant: {reason}"))
            .or_else(|| {
                resp.get("summary")
                    .or_else(|| resp.get("error"))
                    .and_then(Value::as_str)
                    .map(|s| truncate_ascii(s, 1800))
            })
            .unwrap_or_else(|| format!("AGY finished with HTTP {status}"));

        {
            let mut guard = tel.buffers.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cur) = guard
                .active_errors
                .iter_mut()
                .find(|it| it.fingerprint == entry.fingerprint)
            {
                cur.remediation_stage = stage.clone();
                if root_cause.is_some() {
                    cur.root_cause = root_cause.clone();
                }
                if plan.is_some() {
                    cur.plan = plan.clone();
                }
                cur.summary = Some(summary.clone());
                if branch.is_some() {
                    cur.branch = branch.clone();
                }
                if pr_url.is_some() {
                    cur.pr_url = pr_url.clone();
                }
                if diff_stat.is_some() {
                    cur.diff_stat = diff_stat;
                }
            }
        }

        if let Some(ref bus) = tel.events {
            bus.publish(MonarrEvent::AutoRemediationUpdated {
                fingerprint: entry.fingerprint,
                stage,
                summary: truncate_ascii(&summary, 400),
                plan_excerpt: plan.as_deref().map(|p| truncate_ascii(p, 400)),
                branch,
                pr_url,
                at: chrono::Utc::now(),
            });
        }
    });
}

#[derive(Clone, Copy)]
pub(crate) enum WsKind {
    Events,
    Globe,
}

pub(crate) struct WsActiveGuard {
    tel: Arc<WebTelemetryState>,
    kind: WsKind,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl WsActiveGuard {
    pub(crate) fn new(
        tel: Arc<WebTelemetryState>,
        kind: WsKind,
        permit: tokio::sync::OwnedSemaphorePermit,
    ) -> Self {
        tel.ws_total_connected.fetch_add(1, Ordering::Relaxed);
        match kind {
            WsKind::Events => {
                tel.ws_events_active.fetch_add(1, Ordering::Relaxed);
            }
            WsKind::Globe => {
                tel.ws_globe_active.fetch_add(1, Ordering::Relaxed);
            }
        }
        Self {
            tel,
            kind,
            _permit: permit,
        }
    }
}

pub(crate) async fn send_ws_with_timeout(socket: &mut WebSocket, msg: Message) -> bool {
    matches!(
        tokio::time::timeout(Duration::from_secs(5), socket.send(msg)).await,
        Ok(Ok(()))
    )
}

impl Drop for WsActiveGuard {
    fn drop(&mut self) {
        match self.kind {
            WsKind::Events => {
                self.tel.ws_events_active.fetch_sub(1, Ordering::Relaxed);
            }
            WsKind::Globe => {
                self.tel.ws_globe_active.fetch_sub(1, Ordering::Relaxed);
            }
        }
    }
}

struct InFlightGuard {
    tel: Arc<WebTelemetryState>,
}

impl InFlightGuard {
    fn enter(tel: Arc<WebTelemetryState>) -> Self {
        let cur = tel.in_flight.fetch_add(1, Ordering::Relaxed) + 1;
        let _ = tel.max_in_flight.fetch_max(cur, Ordering::Relaxed);
        Self { tel }
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.tel.in_flight.fetch_sub(1, Ordering::Relaxed);
    }
}

fn truncate_ascii(raw: &str, max_chars: usize) -> String {
    raw.chars().take(max_chars).collect()
}

fn normalize_api_v1_route(segs: &[&str]) -> Option<String> {
    if segs.len() < 4 || segs[0] != "api" || segs[1] != "v1" {
        return None;
    }
    match segs[2] {
        "artwork" => Some("/api/v1/artwork/:id".to_string()),
        "posters" if segs.len() == 4 => Some("/api/v1/posters/:id".to_string()),
        "tv-alerts" if segs.len() == 5 && segs[3] != "clear-all" && segs[4] == "clear" => {
            Some("/api/v1/tv-alerts/:id/clear".to_string())
        }
        "web"
            if segs.len() == 6
                && segs[3] == "errors"
                && segs[4] != "config"
                && matches!(segs[5], "remediate" | "dismiss") =>
        {
            Some(format!("/api/v1/web/errors/:id/{}", segs[5]))
        }
        "modules" if segs.len() == 5 && segs[4] == "toggle" => {
            Some("/api/v1/modules/:id/toggle".to_string())
        }
        "naming" => match segs.len() {
            4 => Some("/api/v1/naming/:kind".to_string()),
            5 if segs[4] == "preview" => Some("/api/v1/naming/:kind/preview".to_string()),
            _ => None,
        },
        "secrets" if !matches!(segs[3], "visibility" | "extract-passkey") => match segs.len() {
            4 => Some("/api/v1/secrets/:key".to_string()),
            5 if segs[4] == "test" => Some("/api/v1/secrets/:key/test".to_string()),
            _ => None,
        },
        "indexers" if !matches!(segs[3], "presets" | "sync" | "telemetry") => match segs.len() {
            4 => Some("/api/v1/indexers/:id".to_string()),
            5 => Some(format!("/api/v1/indexers/:id/{}", segs[4])),
            _ => None,
        },
        "transfers"
            if !matches!(
                segs[3],
                "limits"
                    | "routing"
                    | "batch"
                    | "categories"
                    | "tags"
                    | "migrate"
                    | "ban-peers"
                    | "create-torrent"
                    | "bt-telemetry"
                    | "bt-diagnose"
                    | "bt-rl"
                    | "bt-dials"
                    | "bt-strict-mode"
                    | "bt-banned-ips"
            ) =>
        {
            match segs.len() {
                4 => Some("/api/v1/transfers/:id".to_string()),
                5 => Some(format!("/api/v1/transfers/:id/{}", segs[4])),
                _ => None,
            }
        }
        "transfers" if matches!(segs[3], "categories" | "tags") && segs.len() == 5 => {
            Some(format!("/api/v1/transfers/{}/:name", segs[3]))
        }
        "bt" if matches!(segs[3], "categories" | "tags") && segs.len() == 5 => {
            Some(format!("/api/v1/bt/{}/:name", segs[3]))
        }
        "qbit" if segs[3] == "instances" => match segs.len() {
            5 if segs[4] == "test" => Some("/api/v1/qbit/instances/test".to_string()),
            5 => Some("/api/v1/qbit/instances/:id".to_string()),
            6 => Some(format!("/api/v1/qbit/instances/:id/{}", segs[5])),
            7 if segs[5] == "db" => Some(format!("/api/v1/qbit/instances/:id/db/{}", segs[6])),
            _ => None,
        },
        "library" if !matches!(segs[3], "wall" | "discover" | "bulk-delete") => match segs.len() {
            4 => Some("/api/v1/library/:id".to_string()),
            5 => Some(format!("/api/v1/library/:id/{}", segs[4])),
            6 if segs[4] == "nodes" => Some("/api/v1/library/:id/nodes/:node_id".to_string()),
            6 if segs[4] == "files" => Some("/api/v1/library/:id/files/:file_id".to_string()),
            6 if segs[4] == "artwork" => Some(format!("/api/v1/library/:id/artwork/{}", segs[5])),
            7 if segs[4] == "nodes" && segs[6] == "priority" => {
                Some("/api/v1/library/:id/nodes/:node_id/priority".to_string())
            }
            7 if segs[4] == "files" && segs[6] == "probe" => {
                Some("/api/v1/library/:id/files/:file_id/probe".to_string())
            }
            _ => None,
        },
        "tv" if !matches!(
            segs[3],
            "bulk-edit" | "rss-sync" | "refresh-metadata" | "release-metrics"
        ) =>
        {
            match segs.len() {
                4 => Some("/api/v1/tv/:id".to_string()),
                5 if segs[4] == "monitor" => Some("/api/v1/tv/:id/monitor".to_string()),
                7 if segs[4] == "seasons" && segs[6] == "monitored" => {
                    Some("/api/v1/tv/:id/seasons/:season/monitored".to_string())
                }
                _ => None,
            }
        }
        "movies" => match segs.len() {
            5 if segs[3] == "collections" => Some("/api/v1/movies/collections/:id".to_string()),
            5 if segs[3] == "exclusions" => Some("/api/v1/movies/exclusions/:id".to_string()),
            4 if !matches!(
                segs[3],
                "discover" | "rss-sync" | "refresh-metadata" | "collections" | "exclusions"
            ) =>
            {
                Some("/api/v1/movies/:id".to_string())
            }
            _ => None,
        },
        "horizon" => match segs.len() {
            6 if segs[3] == "conflicts" && segs[5] == "resolve" => {
                Some("/api/v1/horizon/conflicts/:id/resolve".to_string())
            }
            6 if segs[3] == "titles" && matches!(segs[5], "track" | "state") => {
                Some(format!("/api/v1/horizon/titles/:id/{}", segs[5]))
            }
            _ => None,
        },
        "assistant"
            if segs.len() == 6
                && segs[3] == "incidents"
                && !matches!(segs[4], "dismiss" | "retry")
                && matches!(segs[5], "verification" | "merge") =>
        {
            Some(format!("/api/v1/assistant/incidents/:id/{}", segs[5]))
        }
        "livetv" => match (segs[3], segs.len()) {
            ("sources", 5) => Some("/api/v1/livetv/sources/:id".to_string()),
            ("sources", 6) if segs[5] == "sync" => {
                Some("/api/v1/livetv/sources/:id/sync".to_string())
            }
            ("stream-profiles", 5) => Some("/api/v1/livetv/stream-profiles/:id".to_string()),
            ("groups", 5) => Some("/api/v1/livetv/groups/:id".to_string()),
            ("channels", 5) if segs[4] != "page" => Some("/api/v1/livetv/channels/:id".to_string()),
            ("channels", 6) if matches!(segs[5], "streams" | "failover" | "reconnect") => {
                Some(format!("/api/v1/livetv/channels/:id/{}", segs[5]))
            }
            ("profiles", 5) => Some("/api/v1/livetv/profiles/:id".to_string()),
            ("profiles", 6) if segs[5] == "channels" => {
                Some("/api/v1/livetv/profiles/:id/channels".to_string())
            }
            ("rules", 5) if segs[4] != "apply" => Some("/api/v1/livetv/rules/:id".to_string()),
            ("epg", 6) if segs[4] == "sources" => {
                Some("/api/v1/livetv/epg/sources/:id".to_string())
            }
            ("epg", 7) if segs[4] == "sources" && segs[6] == "sync" => {
                Some("/api/v1/livetv/epg/sources/:id/sync".to_string())
            }
            ("clients", 5) => Some("/api/v1/livetv/clients/:id".to_string()),
            ("clients", 6) if matches!(segs[5], "rotate" | "revoke") => {
                Some(format!("/api/v1/livetv/clients/:id/{}", segs[5]))
            }
            ("sessions", 6) if segs[5] == "kick" => {
                Some("/api/v1/livetv/sessions/:id/kick".to_string())
            }
            _ => None,
        },
        "youtube" => match (segs[3], segs.len()) {
            ("channels", 5) if segs[4] != "bulk-select" => {
                Some("/api/v1/youtube/channels/:id".to_string())
            }
            ("channels", 6) if segs[5] == "poll" => {
                Some("/api/v1/youtube/channels/:id/poll".to_string())
            }
            ("videos", 6) if segs[5] == "action" => {
                Some("/api/v1/youtube/videos/:id/action".to_string())
            }
            ("presets", 5) => Some("/api/v1/youtube/presets/:id".to_string()),
            _ => None,
        },
        "subtitles" => match (segs[3], segs.len()) {
            ("profiles" | "providers" | "items" | "tracks", 5) => {
                Some(format!("/api/v1/subtitles/{}/:id", segs[3]))
            }
            ("providers", 6) if segs[5] == "test" => {
                Some("/api/v1/subtitles/providers/:id/test".to_string())
            }
            ("items", 6) if matches!(segs[5], "profile" | "tracks" | "search") => {
                Some(format!("/api/v1/subtitles/items/:id/{}", segs[5]))
            }
            ("files", 6) if matches!(segs[5], "search" | "download" | "upload") => {
                Some(format!("/api/v1/subtitles/files/:id/{}", segs[5]))
            }
            ("tracks", 6) if matches!(segs[5], "sync" | "blacklist") => {
                Some(format!("/api/v1/subtitles/tracks/:id/{}", segs[5]))
            }
            _ => None,
        },
        "racer" => match (segs[3], segs.len()) {
            ("filters", 5) if segs[4] != "test" => Some("/api/v1/racer/filters/:id".to_string()),
            ("filters", 6) if segs[5] == "actions" => {
                Some("/api/v1/racer/filters/:id/actions".to_string())
            }
            ("networks" | "actions", 5) => Some(format!("/api/v1/racer/{}/:id", segs[3])),
            ("networks", 6) if segs[5] == "reconnect" => {
                Some("/api/v1/racer/networks/:id/reconnect".to_string())
            }
            ("actions", 6) if segs[5] == "test" => {
                Some("/api/v1/racer/actions/:id/test".to_string())
            }
            ("announces", 6) if segs[5] == "replay" => {
                Some("/api/v1/racer/announces/:id/replay".to_string())
            }
            _ => None,
        },
        "feeds" if segs[3] == "rss" => match segs.len() {
            5 if segs[4] != "items" => Some("/api/v1/feeds/rss/:id".to_string()),
            6 if segs[4] != "items" && segs[5] == "poll" => {
                Some("/api/v1/feeds/rss/:id/poll".to_string())
            }
            7 if segs[4] == "items" && segs[6] == "action" => {
                Some("/api/v1/feeds/rss/items/:id/action".to_string())
            }
            _ => None,
        },
        "guardian" => match (segs[3], segs.len()) {
            ("rules", 5) => Some("/api/v1/guardian/rules/:kind".to_string()),
            ("rules", 6) => Some("/api/v1/guardian/rules/:kind/:id".to_string()),
            ("orphans", 6) if segs[5] == "restore" => {
                Some("/api/v1/guardian/orphans/:id/restore".to_string())
            }
            _ => None,
        },
        "collections" => match (segs[3], segs.len()) {
            ("rules", 5) => Some("/api/v1/collections/rules/:id".to_string()),
            ("overlays", 6) if segs[4] == "preview" => {
                Some("/api/v1/collections/overlays/preview/:id".to_string())
            }
            _ => None,
        },
        "retention" => match (segs[3], segs.len()) {
            ("rules", 5) => Some("/api/v1/retention/rules/:id".to_string()),
            ("items", 6) if segs[5] == "exempt" => {
                Some("/api/v1/retention/items/:id/exempt".to_string())
            }
            _ => None,
        },
        "policy" if matches!(segs[3], "configs" | "bundles") => match segs.len() {
            5 => Some(format!("/api/v1/policy/{}/:id", segs[3])),
            6 if segs[5] == "sync" => Some(format!("/api/v1/policy/{}/:id/sync", segs[3])),
            _ => None,
        },
        "bt" if segs.len() == 5 && matches!(segs[3], "categories" | "tags") => {
            Some(format!("/api/v1/bt/{}/:id", segs[3]))
        }
        "requests" if !matches!(segs[3], "quota" | "discover") => match segs.len() {
            4 => Some("/api/v1/requests/:id".to_string()),
            5 if matches!(segs[4], "approve" | "decline") => {
                Some(format!("/api/v1/requests/:id/{}", segs[4]))
            }
            _ => None,
        },
        "request" => match segs.len() {
            4 => Some("/api/v1/request/:id".to_string()),
            5 if matches!(segs[4], "approve" | "decline") => {
                Some(format!("/api/v1/request/:id/{}", segs[4]))
            }
            _ => None,
        },
        "issues" if segs.len() == 5 => Some(format!("/api/v1/issues/:id/{}", segs[4])),
        "users" if segs.len() == 4 => Some("/api/v1/users/:id".to_string()),
        "auth" => match (segs[3], segs.len()) {
            ("users" | "invites", 5) => Some(format!("/api/v1/auth/{}/:id", segs[3])),
            ("plex", 6) if segs[4] == "pin" => Some("/api/v1/auth/plex/pin/:id".to_string()),
            _ => None,
        },
        "notifications" => match (segs[3], segs.len()) {
            ("channels", 5) => Some("/api/v1/notifications/channels/:id".to_string()),
            ("channels", 6) if segs[5] == "test" => {
                Some("/api/v1/notifications/channels/:id/test".to_string())
            }
            (id, 4) if id != "test" && id != "channels" => {
                Some("/api/v1/notifications/:id".to_string())
            }
            _ => None,
        },
        "discover" if segs.len() == 5 && !matches!(segs[3], "genres" | "search") => {
            Some(format!("/api/v1/discover/{}/:id", segs[3]))
        }
        "plex" if segs.len() == 6 && segs[3] == "auth" && segs[4] == "pin" => {
            Some("/api/v1/plex/auth/pin/:id".to_string())
        }
        "import-lists" => match segs.len() {
            4 => Some("/api/v1/import-lists/:id".to_string()),
            5 if segs[4] == "sync" => Some("/api/v1/import-lists/:id/sync".to_string()),
            _ => None,
        },
        "import-exclusions" if segs.len() == 4 => Some("/api/v1/import-exclusions/:id".to_string()),
        "postprocess"
            if segs.len() == 6 && segs[3] == "jobs" && matches!(segs[5], "retry" | "cancel") =>
        {
            Some(format!("/api/v1/postprocess/jobs/:id/{}", segs[5]))
        }
        "profiles"
            if segs.len() == 5
                && matches!(segs[3], "delay" | "release" | "quality" | "custom-formats") =>
        {
            Some(format!("/api/v1/profiles/{}/:id", segs[3]))
        }
        _ => None,
    }
}

fn normalize_media_or_torznab_route(segs: &[&str]) -> Option<String> {
    match segs.first().copied()? {
        "torznab"
            if segs.len() == 3 && segs[1] != "all" && matches!(segs[2], "api" | "download") =>
        {
            Some(format!("/torznab/:id/{}", segs[2]))
        }
        "media" => match segs.get(1).copied() {
            Some("stream") if segs.len() == 3 => Some("/media/stream/:id".to_string()),
            Some("progress") if segs.len() == 3 => Some("/media/progress/:id".to_string()),
            Some("Videos") => match segs.len() {
                4 => Some(format!("/media/Videos/:id/{}", segs[3])),
                5 if segs[3] == "subtitles" => {
                    Some("/media/Videos/:id/subtitles/:index".to_string())
                }
                5 if segs[3] == "hls" => {
                    if matches!(segs[4], "start" | "master.m3u8") {
                        Some(format!("/media/Videos/:id/hls/{}", segs[4]))
                    } else {
                        Some("/media/Videos/:id/hls/:segment".to_string())
                    }
                }
                _ => None,
            },
            Some("hls") if segs.get(2).copied() == Some("sessions") => match segs.len() {
                4 => Some("/media/hls/sessions/:id".to_string()),
                5 if matches!(segs[4], "seek" | "stop") => {
                    Some(format!("/media/hls/sessions/:id/{}", segs[4]))
                }
                _ => None,
            },
            Some("Users") if segs.len() == 5 && segs[3] == "Items" && segs[4] == "Resume" => {
                Some("/media/Users/:id/Items/Resume".to_string())
            }
            Some("Sessions") => match segs.len() {
                3 => Some("/media/Sessions/:id".to_string()),
                5 if segs[3] == "Playing" && matches!(segs[4], "Seek" | "Stopped") => {
                    Some(format!("/media/Sessions/:id/Playing/{}", segs[4]))
                }
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

fn normalize_route_path(path: &str) -> String {
    if path == "/" {
        return "/".to_string();
    }
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    // Collapse Live TV token / HMAC logo / Xtream Codes credential / HDHR token segments
    // before telemetry storage or logging so secrets can never leak into route histograms.
    if let Some(&first) = segs.first() {
        match first {
            "livetv" => {
                if let Some(&second) = segs.get(1) {
                    match second {
                        "m3u" | "epg" if segs.len() >= 3 => {
                            return format!("/livetv/{second}/:token");
                        }
                        "stream" if segs.len() == 3 => {
                            return "/livetv/stream/:token".to_string();
                        }
                        "stream" if segs.len() >= 4 => {
                            return "/livetv/stream/:token/:id".to_string();
                        }
                        "logo" if segs.len() == 3 => {
                            return "/livetv/logo/:sig".to_string();
                        }
                        "logo" if segs.len() >= 4 => {
                            return "/livetv/logo/:sig/:id".to_string();
                        }
                        _ => {}
                    }
                }
            }
            "xc" => {
                if let Some(&second) = segs.get(1) {
                    if matches!(second, "live" | "movie" | "series" | "timeshift") {
                        return match segs.len() {
                            2 => format!("/xc/{second}"),
                            3 => format!("/xc/{second}/:user"),
                            4 => format!("/xc/{second}/:user/:pass"),
                            _ => format!("/xc/{second}/:user/:pass/:id"),
                        };
                    }
                    if !matches!(second, "player_api.php" | "get.php" | "xmltv.php") {
                        return match segs.len() {
                            2 => "/xc/:user".to_string(),
                            3 => "/xc/:user/:pass".to_string(),
                            _ => "/xc/:user/:pass/:id".to_string(),
                        };
                    }
                }
            }
            "hdhr" => {
                if let Some(&second) = segs.get(1) {
                    let is_unauth_file = matches!(
                        second,
                        "discover.json"
                            | "lineup.json"
                            | "lineup_status.json"
                            | "lineup.post"
                            | "device.xml"
                    );
                    if is_unauth_file {
                        return format!("/hdhr/{second}");
                    }
                    if second == "auto" {
                        return if segs.len() >= 3 {
                            "/hdhr/auto/:id".to_string()
                        } else {
                            "/hdhr/auto".to_string()
                        };
                    }
                    // Otherwise segment[1] is a scoped client token.
                    return match segs.get(2).copied() {
                        None => "/hdhr/:token".to_string(),
                        Some("auto") => {
                            if segs.len() >= 4 {
                                "/hdhr/:token/auto/:id".to_string()
                            } else {
                                "/hdhr/:token/auto".to_string()
                            }
                        }
                        Some(
                            leaf @ ("discover.json" | "lineup.json" | "lineup_status.json"
                            | "lineup.post" | "device.xml"),
                        ) => format!("/hdhr/:token/{leaf}"),
                        Some(_) => "/hdhr/:token/:rest".to_string(),
                    };
                }
            }
            _ => {}
        }
    }

    if let Some(norm) =
        normalize_api_v1_route(&segs).or_else(|| normalize_media_or_torznab_route(&segs))
    {
        return truncate_ascii(&norm, 120);
    }

    let mut parts = Vec::new();
    for seg in segs {
        let is_digits = !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit());
        let is_uuid = seg.len() == 36
            && seg.bytes().filter(|b| *b == b'-').count() == 4
            && seg.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
        let is_hex_id = seg.len() >= 16 && seg.bytes().all(|b| b.is_ascii_hexdigit());
        let is_incident_id = seg.starts_with("inc-") && seg.len() > 4;
        if is_digits || is_uuid || is_hex_id || is_incident_id {
            parts.push(":id");
        } else {
            parts.push(seg);
        }
    }
    truncate_ascii(&format!("/{}", parts.join("/")), 120)
}

fn is_streaming_or_sse_route(norm_path: &str) -> bool {
    norm_path.starts_with("/livetv/stream/")
        || norm_path.starts_with("/hdhr/")
        || norm_path.starts_with("/xc/live/")
        || norm_path.starts_with("/xc/movie/")
        || norm_path.starts_with("/xc/series/")
        || norm_path.starts_with("/xc/timeshift/")
        || norm_path == "/xc/:user/:pass/:id"
        || norm_path == "/api/v1/livetv/telemetry/stream"
}

fn slow_threshold_ms_for_path(norm_path: &str) -> u64 {
    if is_streaming_or_sse_route(norm_path) {
        u64::MAX
    } else if norm_path == "/api/v1/horizon/sync" {
        180_000
    } else if norm_path.starts_with("/api/v1/assistant/")
        || norm_path.ends_with("/sync") && norm_path.starts_with("/api/v1/livetv/")
    {
        60_000
    } else if norm_path == "/api/v1/guardian/prune" || norm_path == "/api/v1/guardian/orphans/scan"
    {
        35_000
    } else if norm_path == "/api/v1/guardian/btn-intel"
        || norm_path == "/api/v1/guardian/audit"
        || norm_path == "/api/v1/search"
        || norm_path.ends_with("/interactive-search")
        || norm_path == "/sonarr/api/v3/command"
        || norm_path == "/radarr/api/v3/command"
    {
        10_000
    } else {
        3_000
    }
}

fn should_capture_http_site_error(norm_path: &str, status: u16) -> bool {
    if matches!(status, 401 | 403 | 404) {
        return false;
    }
    if norm_path == "/api/v1/assistant/auth/submit"
        || norm_path == "/api/v1/assistant/auth/start"
        || norm_path == "/api/v1/onboarding/test-summary"
    {
        return false;
    }
    if status < 500 && norm_path.starts_with("/api/v1/assistant/") {
        return false;
    }
    true
}

fn is_request_authenticated_for_telemetry(cfg: &WebConfig, req: &axum::extract::Request) -> bool {
    if check_auth(cfg, req.headers()) {
        return true;
    }
    let peer_ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(sa)| sa.ip());
    if cfg.auth_bypass_local_lan
        && !has_proxy_forwarding_header(req.headers())
        && peer_ip.is_some_and(is_local_lan_ip)
    {
        let path = req.uri().path();
        let has_sonarr_key = cfg
            .sonarr_compat_api_key
            .as_ref()
            .is_some_and(|s| !s.expose_secret().trim().is_empty());
        let has_radarr_key = cfg
            .radarr_compat_api_key
            .as_ref()
            .is_some_and(|s| !s.expose_secret().trim().is_empty());
        let has_seerr_auth = cfg
            .seerr_compat_api_key
            .as_ref()
            .or(cfg.auth_token.as_ref())
            .is_some_and(|s| !s.expose_secret().trim().is_empty());
        if !((path.starts_with("/sonarr") && has_sonarr_key)
            || (path.starts_with("/radarr") && has_radarr_key)
            || ((path == "/seerr" || path.starts_with("/seerr/")) && has_seerr_auth))
        {
            return true;
        }
    }

    let query_str = req.uri().query().unwrap_or("");
    let path = req.uri().path();
    if path == "/seerr" || path.starts_with("/seerr/") {
        let q_apikey = url::form_urlencoded::parse(query_str.as_bytes())
            .find(|(k, _)| k == "apikey")
            .map(|(_, v)| v.into_owned());
        return seerr_compat::check_seerr_auth(cfg, req.headers(), q_apikey.as_deref());
    }
    if path.starts_with("/sonarr") || path.starts_with("/radarr") {
        let domain = if path.starts_with("/sonarr") {
            arr_compat::ArrCompatDomain::Sonarr
        } else {
            arr_compat::ArrCompatDomain::Radarr
        };
        let q_apikey = url::form_urlencoded::parse(query_str.as_bytes())
            .find(|(k, _)| k == "apikey")
            .map(|(_, v)| v.into_owned());
        return arr_compat::check_arr_auth(cfg, domain, req.headers(), q_apikey.as_deref());
    }
    if path.starts_with("/qbit") {
        return req
            .headers()
            .get(header::COOKIE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|c| c.split(';').any(|p| p.trim().starts_with("SID=qbit-")));
    }
    if path.starts_with("/ws/") || path == "/media" || path.starts_with("/media/") {
        let q_tok = url::form_urlencoded::parse(query_str.as_bytes())
            .find(|(k, _)| k == "token")
            .map(|(_, v)| v.into_owned());
        return check_ws_query_token(cfg, q_tok.as_deref());
    }
    false
}

#[cfg(target_os = "linux")]
fn parse_linux_vm_rss_bytes(raw: &str) -> Option<u64> {
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb = rest.split_whitespace().next()?.parse::<u64>().ok()?;
            return Some(kb.saturating_mul(1024));
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn read_linux_rss_bytes() -> Option<u64> {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        if let Some(bytes) = parse_linux_vm_rss_bytes(&status) {
            return Some(bytes);
        }
    }
    let raw = std::fs::read_to_string("/proc/self/statm").ok()?;
    let rss_pages = raw.split_whitespace().nth(1)?.parse::<u64>().ok()?;
    Some(rss_pages.saturating_mul(4096))
}

#[cfg(target_os = "macos")]
const MACOS_RSS_CACHE_TTL: Duration = Duration::from_secs(5);

#[cfg(target_os = "macos")]
static MACOS_RSS_CACHE: LazyLock<Mutex<Option<(Instant, u64)>>> =
    LazyLock::new(|| Mutex::new(None));

#[cfg(target_os = "macos")]
fn read_macos_ps_rss_bytes() -> Option<u64> {
    let pid = std::process::id().to_string();
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let kb = String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<u64>()
        .ok()?;
    Some(kb.saturating_mul(1024))
}

#[cfg(target_os = "macos")]
fn read_macos_rss_cached_only() -> Option<u64> {
    let guard = MACOS_RSS_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, bytes)) = *guard {
        if at.elapsed() < MACOS_RSS_CACHE_TTL {
            return Some(bytes);
        }
    }
    None
}

fn read_process_rss_bytes_cached() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        read_linux_rss_bytes()
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(cached) = read_macos_rss_cached_only() {
            return Some(cached);
        }
        let fresh = read_macos_ps_rss_bytes()?;
        let mut guard = MACOS_RSS_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some((Instant::now(), fresh));
        Some(fresh)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// Async process RSS lookup: reads `/proc` directly on Linux and runs the cached
/// safe `ps` fallback inside `spawn_blocking` on macOS so async handlers never block.
async fn read_process_rss_bytes_async() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        read_linux_rss_bytes()
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(cached) = read_macos_rss_cached_only() {
            return Some(cached);
        }
        tokio::task::spawn_blocking(read_process_rss_bytes_cached)
            .await
            .ok()
            .flatten()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

type LiveWebConfig = Option<Arc<tokio::sync::RwLock<WebConfig>>>;
type TelemetryMiddlewareState = (Arc<WebTelemetryState>, WebConfig, LiveWebConfig);

async fn web_telemetry_middleware(
    State((tel, cfg, live_web_cfg)): State<TelemetryMiddlewareState>,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    let method = req.method().as_str().to_string();
    let path = req.uri().path().to_string();
    let norm_path = normalize_route_path(&path);
    let is_internal_ui = norm_path == "/"
        || norm_path == "/favicon.ico"
        || norm_path == "/manifest.webmanifest"
        || norm_path.starts_with("/assets/");
    let live_snapshot = if let Some(ref live) = live_web_cfg {
        Some(live.read().await.clone())
    } else {
        None
    };
    let eff_cfg = live_snapshot.as_ref().unwrap_or(&cfg);
    let is_authenticated = is_request_authenticated_for_telemetry(eff_cfg, &req);
    let started = Instant::now();
    let _in_flight = InFlightGuard::enter(Arc::clone(&tel));
    let resp = next.run(req).await;
    let status = resp.status().as_u16();
    let duration_ms = started.elapsed().as_millis() as u64;
    let is_module_unavailable =
        status == 503 && resp.headers().contains_key("x-monarr-module-unavailable");
    tel.record_http(&method, &path, status, duration_ms, is_module_unavailable);
    let slow_threshold_ms = slow_threshold_ms_for_path(&norm_path).max(1_000);
    let is_slow = !is_streaming_or_sse_route(&norm_path) && duration_ms >= slow_threshold_ms;
    if !matches!(status, 401 | 403 | 404)
        && !is_module_unavailable
        && (is_authenticated || is_internal_ui)
        && (status >= 500 || is_slow)
    {
        warn!(
            method = %method,
            path = %norm_path,
            status,
            duration_ms,
            "monarr-web flagged slow or 5xx HTTP response"
        );
        if should_capture_http_site_error(&norm_path, status) {
            let sev = if status >= 500 { "error" } else { "warning" };
            let msg = if status >= 500 {
                format!("HTTP {status} on {method} {norm_path} ({duration_ms}ms)")
            } else {
                format!("Slow HTTP response {status} on {method} {norm_path} ({duration_ms}ms)")
            };
            capture_site_error(
                &tel,
                sev,
                if status >= 500 {
                    "http_5xx"
                } else {
                    "http_slow"
                },
                "monarr-web",
                &format!("{method} {norm_path}"),
                &msg,
                false,
            );
        }
    }
    resp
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
    q: Option<String>,
    availability: Option<String>,
    status: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct ExplainParams {
    title: Option<String>,
    profile: Option<String>,
    kind: Option<String>,
    item_id: Option<String>,
    size_bytes: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct CalendarParams {
    start: Option<String>,
    end: Option<String>,
    include_unmonitored: Option<bool>,
    horizon_overlay: Option<String>,
}

#[derive(Debug, Deserialize)]
struct HorizonNextParams {
    kind: Option<String>,
    milestone: Option<String>,
    in_library: Option<bool>,
    days: Option<u16>,
    q: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct HorizonConflictsParams {
    status: Option<String>,
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct HorizonAuditParams {
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct HorizonRecentParams {
    kind: Option<String>,
    premiere_kind: Option<String>,
    genre: Option<String>,
    network: Option<String>,
    in_library: Option<bool>,
    hide_in_library: Option<bool>,
    include_ignored: Option<bool>,
    q: Option<String>,
    sort: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct HorizonPremieresParams {
    month: Option<String>,
    kind: Option<String>,
    milestone: Option<String>,
    network: Option<String>,
    genre: Option<String>,
    hide_in_library: Option<bool>,
    sort: Option<String>,
    q: Option<String>,
}

#[derive(Debug, Deserialize)]
struct KindQueryParams {
    kind: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RecentEventsParams {
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct McpAuditParams {
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct WantedParams {
    kind: Option<String>,
    stage: Option<String>,
    q: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct HistoryParams {
    item_id: Option<String>,
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct BlocklistParams {
    item_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TvMonitorBody {
    monitor_type: String,
}

#[derive(Debug, Deserialize)]
struct NodeMonitorBody {
    monitored: bool,
}

#[derive(Debug, Deserialize)]
struct RenameApplyBody {
    dry_run: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct AddTransferBody {
    magnet: Option<String>,
    torrent_base64: Option<String>,
    nzb_base64: Option<String>,
    save_path: Option<String>,
    download_path: Option<String>,
    use_download_path: Option<bool>,
    category: Option<String>,
    tags: Option<Value>,
    auto_tmm: Option<bool>,
    content_layout: Option<String>,
    stop_condition: Option<String>,
    skip_hash_check: Option<bool>,
    #[serde(alias = "stopped")]
    paused: Option<bool>,
    sequential_download: Option<bool>,
    first_last_piece_prio: Option<bool>,
    ratio_limit: Option<f64>,
    seeding_time_limit_mins: Option<i64>,
    inactive_seeding_time_limit_mins: Option<i64>,
    share_limit_action: Option<String>,
    share_limits_mode: Option<String>,
    forced: Option<bool>,
    downloader: Option<String>,
    dl_limit_bps: Option<i64>,
    up_limit_bps: Option<i64>,
    rename: Option<String>,
    #[serde(alias = "addToTopOfQueue")]
    add_to_top_of_queue: Option<bool>,
    instance_id: Option<String>,
    preferred_backend: Option<monarr_core::TransferBackendKind>,
    preferred_backend_name: Option<String>,
    tracker_hint: Option<String>,
    initial_file_priorities:
        Option<std::collections::BTreeMap<usize, monarr_core::TransferFilePriority>>,
}

#[derive(Debug, Deserialize)]
struct ControlTransferBody {
    action: String,
    delete_policy: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PruneBody {
    dry_run: Option<bool>,
    #[serde(alias = "policy")]
    delete_policy: Option<String>,
    #[serde(default, alias = "hashes")]
    info_hashes: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct GuardianHistoryParams {
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct WsAuthParams {
    token: Option<String>,
    ticket: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TransfersParams {
    q: Option<String>,
    category: Option<String>,
    tag: Option<String>,
    state: Option<String>,
    instance_id: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
}

const INTERNAL_LAN_BYPASS_HEADER: &str = "x-monarr-internal-lan-bypass";
static LAN_BYPASS_NONCE: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().to_string());

/// Return the process-internal LAN-bypass header name and per-boot random nonce
/// injected by `monarr-web` for verified direct LAN connections (and stripped on ingress).
pub fn internal_lan_bypass_header() -> (&'static str, &'static str) {
    (INTERNAL_LAN_BYPASS_HEADER, LAN_BYPASS_NONCE.as_str())
}

pub(crate) fn is_local_lan_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                v4.is_loopback() || v4.is_private() || v4.is_link_local()
            } else {
                v6.is_loopback()
                    || (v6.segments()[0] & 0xfe00) == 0xfc00
                    || (v6.segments()[0] & 0xffc0) == 0xfe80
            }
        }
    }
}

pub(crate) fn has_proxy_forwarding_header(headers: &HeaderMap) -> bool {
    const PROXY_HEADERS: [&str; 4] = [
        "x-forwarded-for",
        "forwarded",
        "cf-connecting-ip",
        "x-real-ip",
    ];
    PROXY_HEADERS.iter().any(|h| headers.contains_key(*h))
}

const MAX_CACHED_SEARCH_URLS: usize = 2048;

struct SearchUrlCache {
    map: HashMap<String, String>,
    order: VecDeque<String>,
}

impl SearchUrlCache {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn insert(&mut self, key: String, real_url: String) {
        if !self.map.contains_key(&key) {
            if self.order.len() >= MAX_CACHED_SEARCH_URLS {
                if let Some(oldest) = self.order.pop_front() {
                    self.map.remove(&oldest);
                }
            }
            self.order.push_back(key.clone());
        }
        self.map.insert(key, real_url);
    }
}

static SEARCH_URL_CACHE: LazyLock<Mutex<SearchUrlCache>> =
    LazyLock::new(|| Mutex::new(SearchUrlCache::new()));

fn cache_and_redact_search_urls(val: &mut Value) {
    match val {
        Value::Object(map) => {
            if let Some(dl_val) = map.get("download_url").and_then(|v| v.as_str()) {
                let raw = dl_val.to_string();
                let redacted = redact_url_secrets(&raw);
                if redacted != raw {
                    let indexer_id = map.get("indexer_id").and_then(|v| v.as_str()).unwrap_or("");
                    let id = map.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    let mut cache = SEARCH_URL_CACHE.lock().unwrap_or_else(|e| e.into_inner());
                    if !id.is_empty() {
                        cache.insert(format!("cand:{indexer_id}:{id}"), raw.clone());
                    }
                    cache.insert(format!("redacted:{redacted}"), raw);
                    map.insert("download_url".to_string(), Value::String(redacted));
                }
            }
            for child in map.values_mut() {
                cache_and_redact_search_urls(child);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                cache_and_redact_search_urls(item);
            }
        }
        _ => {}
    }
}

fn resolve_cached_search_url(body: &mut Value) {
    let Some(cand) = body.get_mut("candidate").and_then(|v| v.as_object_mut()) else {
        return;
    };
    let current_dl = cand
        .get("download_url")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if !current_dl.contains("REDACTED") && !current_dl.is_empty() {
        return;
    }
    let indexer_id = cand
        .get("indexer_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let id = cand.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let cache = SEARCH_URL_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let resolved = (!id.is_empty())
        .then(|| cache.map.get(&format!("cand:{indexer_id}:{id}")))
        .flatten()
        .or_else(|| cache.map.get(&format!("redacted:{current_dl}")))
        .cloned();
    if let Some(real_url) = resolved {
        cand.insert("download_url".to_string(), Value::String(real_url));
    }
}

fn host_without_port(host_hdr: &str) -> String {
    let trimmed = host_hdr.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some((ip, _)) = rest.split_once(']') {
            return ip.to_ascii_lowercase();
        }
    }
    trimmed.split(':').next().unwrap_or("").to_ascii_lowercase()
}

#[derive(Debug, Clone, Copy)]
struct AuthRateEntry {
    failures: u32,
    banned_until: Option<Instant>,
    last_seen: Instant,
}

const MAX_AUTH_RATE_LIMIT_ENTRIES: usize = 4096;

struct AuthRateLimiter {
    max_failures: u32,
    ban_secs: u64,
    entries: Mutex<HashMap<IpAddr, AuthRateEntry>>,
}

impl AuthRateLimiter {
    fn new(max_failures: u32, ban_secs: u64) -> Self {
        Self {
            max_failures,
            ban_secs,
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn enabled(&self) -> bool {
        self.max_failures > 0 && self.ban_secs > 0
    }

    fn check_banned(&self, ip: IpAddr) -> Option<u64> {
        if !self.enabled() {
            return None;
        }
        let now = Instant::now();
        let mut guard = self.entries.lock().ok()?;
        let entry = guard.get(&ip).copied()?;
        match entry.banned_until {
            Some(until) if until > now => {
                let rem = until.saturating_duration_since(now).as_secs().max(1);
                Some(rem)
            }
            Some(_) => {
                guard.remove(&ip);
                None
            }
            None => None,
        }
    }

    fn record_failure(&self, ip: IpAddr) {
        if !self.enabled() {
            return;
        }
        let now = Instant::now();
        let Ok(mut guard) = self.entries.lock() else {
            return;
        };
        if guard.len() >= MAX_AUTH_RATE_LIMIT_ENTRIES && !guard.contains_key(&ip) {
            let stale_window = Duration::from_secs(self.ban_secs.max(60));
            // 1. Purge expired bans and stale non-banned failure counters; never evict active bans.
            guard.retain(|_, e| match e.banned_until {
                Some(until) => until > now,
                None => now.duration_since(e.last_seen) < stale_window,
            });
            // 2. If still at capacity, evict the single oldest non-banned entry; preserve active bans.
            if guard.len() >= MAX_AUTH_RATE_LIMIT_ENTRIES {
                if let Some(oldest_unbanned) = guard
                    .iter()
                    .filter(|(_, e)| e.banned_until.is_none_or(|u| u <= now))
                    .min_by_key(|(_, e)| e.last_seen)
                    .map(|(k, _)| *k)
                {
                    guard.remove(&oldest_unbanned);
                } else {
                    return;
                }
            }
        }
        let entry = guard.entry(ip).or_insert(AuthRateEntry {
            failures: 0,
            banned_until: None,
            last_seen: now,
        });
        if entry.banned_until.is_some_and(|u| u <= now) {
            entry.failures = 0;
            entry.banned_until = None;
        }
        entry.last_seen = now;
        entry.failures = entry.failures.saturating_add(1);
        if entry.failures >= self.max_failures {
            entry.failures = 0;
            entry.banned_until = Some(now + Duration::from_secs(self.ban_secs));
        }
    }

    fn record_success(&self, ip: IpAddr) {
        if !self.enabled() {
            return;
        }
        if let Ok(mut guard) = self.entries.lock() {
            guard.remove(&ip);
        }
    }
}

fn parse_host_and_port(host_hdr: &str, default_port: u16) -> Option<(String, u16)> {
    let trimmed = host_hdr.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|c| c.is_ascii_whitespace() || c.is_control() || matches!(c, '/' | '@' | '?'))
    {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let (inner, after) = rest.split_once(']')?;
        let v6: std::net::Ipv6Addr = inner.parse().ok()?;
        let port = if after.is_empty() {
            default_port
        } else {
            let p_str = after.strip_prefix(':')?;
            if p_str.is_empty() || !p_str.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            p_str.parse::<u16>().ok().filter(|&p| p > 0)?
        };
        return Some((format!("[{v6}]"), port));
    }
    if trimmed.contains('[') || trimmed.contains(']') {
        return None;
    }
    if let Some((host_part, port_str)) = trimmed.split_once(':') {
        if host_part.is_empty()
            || port_str.is_empty()
            || port_str.contains(':')
            || !port_str.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let port = port_str.parse::<u16>().ok().filter(|&p| p > 0)?;
        return Some((host_part.to_ascii_lowercase(), port));
    }
    Some((trimmed.to_ascii_lowercase(), default_port))
}

fn expected_origin_scheme(
    cfg: &WebConfig,
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
) -> &'static str {
    let trusted_proxy = cfg.trusted_proxy_hops > 0
        && peer_ip.is_some_and(|ip| monarr_core::net::canonicalize_ip(ip).is_loopback());
    if trusted_proxy {
        if let Some(proto) = headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(',').next())
            .map(str::trim)
        {
            if proto.eq_ignore_ascii_case("https") {
                return "https";
            }
            if proto.eq_ignore_ascii_case("http") {
                return "http";
            }
        }
    }
    if cfg.cookie_secure {
        "https"
    } else {
        "http"
    }
}

fn is_same_origin_header(origin_hdr: &str, host_hdr: &str, expected_scheme: &str) -> bool {
    if !matches!(expected_scheme, "http" | "https") {
        return false;
    }
    let Ok(parsed) = url::Url::parse(origin_hdr.trim()) else {
        return false;
    };
    if !parsed.scheme().eq_ignore_ascii_case(expected_scheme) {
        return false;
    }
    let Some(origin_host) = parsed.host_str().map(str::to_ascii_lowercase) else {
        return false;
    };
    let Some(origin_port) = parsed.port_or_known_default() else {
        return false;
    };
    let default_port = if expected_scheme == "https" { 443 } else { 80 };
    let Some((expected_host, expected_port)) = parse_host_and_port(host_hdr, default_port) else {
        return false;
    };
    origin_host == expected_host && origin_port == expected_port
}

fn request_presented_auth_credential(headers: &HeaderMap, query: Option<&str>) -> bool {
    if auth::extract_bearer_token(headers).is_some()
        || auth::extract_session_cookie(headers).is_some()
        || headers
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| !v.trim().is_empty())
    {
        return true;
    }
    query.is_some_and(|q| {
        url::form_urlencoded::parse(q.as_bytes()).any(|(k, v)| {
            matches!(k.as_ref(), "apikey" | "token" | "ticket") && !v.trim().is_empty()
        })
    })
}

fn is_allowed_host(cfg: &WebConfig, raw_host: &str) -> bool {
    let host = host_without_port(raw_host);
    if host.is_empty() {
        return false;
    }
    if host == "localhost" || host.ends_with(".localhost") || host.ends_with(".local") {
        return true;
    }
    if host
        .trim_matches(|c| c == '[' || c == ']')
        .parse::<IpAddr>()
        .is_ok()
    {
        return true;
    }
    let bind_host = host_without_port(&cfg.bind_addr);
    if !bind_host.is_empty() && bind_host != "0.0.0.0" && bind_host != "::" && host == bind_host {
        return true;
    }
    cfg.allowed_hosts.iter().any(|allowed| {
        let trimmed = allowed.trim();
        trimmed == "*" || (!trimmed.is_empty() && host_without_port(trimmed) == host)
    })
}

fn apply_security_headers(resp: &mut Response) {
    let headers = resp.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers
        .entry(header::CACHE_CONTROL)
        .or_insert_with(|| HeaderValue::from_static("no-store"));
}

/// Fail closed if configured to bind non-loopback without `auth_token` (unless explicitly opted out).
pub fn validate_web_bind_security(cfg: &WebConfig) -> Result<()> {
    let addr_trim = cfg.bind_addr.trim();
    let is_loopback = if let Ok(sa) = addr_trim.parse::<SocketAddr>() {
        sa.ip().is_loopback()
    } else {
        let host = host_without_port(addr_trim);
        matches!(host.as_str(), "127.0.0.1" | "::1" | "localhost")
    };
    let has_token = cfg.auth_token.as_ref().is_some_and(|t| !t.is_empty());
    if !is_loopback && !has_token && !cfg.allow_unauthenticated_non_loopback {
        return Err(MonarrError::Policy(format!(
            "refusing unauthenticated non-loopback web bind on '{addr_trim}': set web.auth_token (or explicitly set web.allow_unauthenticated_non_loopback = true)"
        )));
    }
    Ok(())
}

async fn local_lan_auth_middleware(
    State((st, live_web_cfg)): State<(WebAppState, LiveWebConfig)>,
    mut req: axum::extract::Request,
    next: Next,
) -> Response {
    // Always strip any client-supplied internal headers to prevent spoofing.
    req.headers_mut().remove(INTERNAL_LAN_BYPASS_HEADER);
    req.headers_mut().remove(INTERNAL_AUTH_FAILED_HEADER);
    req.headers_mut().remove(auth::INTERNAL_SESSION_AUTH_HEADER);

    let eff_cfg: Arc<WebConfig> = if let Some(ref live) = live_web_cfg {
        Arc::new(live.read().await.clone())
    } else {
        Arc::new(st.cfg.clone())
    };
    req.extensions_mut()
        .insert(EffectiveWebConfig(Arc::clone(&eff_cfg)));

    if let Some(host_val) = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
    {
        if !is_allowed_host(&eff_cfg, host_val) {
            let mut resp = json_err(
                StatusCode::FORBIDDEN,
                "request Host header not permitted (DNS-rebinding guard)",
            );
            apply_security_headers(&mut resp);
            return resp;
        }
    }

    let limiter = req.extensions().get::<Arc<AuthRateLimiter>>().cloned();
    let peer_sa = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(sa)| *sa);
    let peer_ip = peer_sa.map(|sa| sa.ip());
    let rate_limit_ip =
        auth::resolve_request_client_ip(peer_sa, req.headers(), eff_cfg.trusted_proxy_hops);

    if let Some(ref l) = limiter {
        if let Some(retry_after) = l.check_banned(rate_limit_ip) {
            let mut resp = json_err(
                StatusCode::TOO_MANY_REQUESTS,
                "too many failed authentication attempts; temporarily locked out",
            );
            if let Ok(val) = HeaderValue::from_str(&retry_after.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, val);
            }
            apply_security_headers(&mut resp);
            return resp;
        }
    }

    if eff_cfg.auth_bypass_local_lan && !has_proxy_forwarding_header(req.headers()) {
        if let Some(ip) = peer_ip {
            if is_local_lan_ip(ip) {
                if let Ok(val) = HeaderValue::from_str(&LAN_BYPASS_NONCE) {
                    req.headers_mut().insert(INTERNAL_LAN_BYPASS_HEADER, val);
                }
            }
        }
    }

    // Strict full-origin (scheme + host + port) CSRF / CSWSH Origin check on browser
    // state-mutating requests and WebSocket upgrades when an Origin header is sent.
    let is_ws_upgrade = req
        .headers()
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    if matches!(req.method().as_str(), "POST" | "PUT" | "PATCH" | "DELETE") || is_ws_upgrade {
        if let Some(origin_hdr) = req.headers().get(header::ORIGIN) {
            let exp_scheme = expected_origin_scheme(&eff_cfg, req.headers(), peer_ip);
            let origin_ok = origin_hdr.to_str().ok().is_some_and(|origin_str| {
                req.headers()
                    .get(header::HOST)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|host_str| is_same_origin_header(origin_str, host_str, exp_scheme))
            });
            if !origin_ok {
                let mut resp =
                    json_err(StatusCode::FORBIDDEN, "cross-origin request blocked (CSRF)");
                apply_security_headers(&mut resp);
                return resp;
            }
        }
    }

    let req_method = req.method().clone();
    let req_path = req.uri().path().to_string();
    let is_public_route = auth::is_public_unauth_route(&req_method, &req_path);
    let presented_cred = request_presented_auth_credential(req.headers(), req.uri().query());

    let mut resp = next.run(req).await;
    // Check & strip handler-emitted x-monarr-auth-failed: 1 (e.g., Xtream Codes HTTP 200 auth:0)
    // BEFORE checking resp.status().is_success() so AuthRateLimiter still locks out brute force.
    let handler_flagged_auth_failed = resp
        .headers_mut()
        .remove(INTERNAL_AUTH_FAILED_HEADER)
        .and_then(|v| v.to_str().ok().map(|s| s.trim() == "1"))
        .unwrap_or(false);
    let login_succeeded = req_method == axum::http::Method::POST
        && req_path == "/api/v1/auth/login"
        && resp.status().is_success()
        && resp.headers().contains_key(header::SET_COOKIE);
    let authenticated_success = resp.status().is_success()
        && !handler_flagged_auth_failed
        && (login_succeeded || (!is_public_route && presented_cred));
    if let Some(ref l) = limiter {
        if handler_flagged_auth_failed || resp.status() == StatusCode::UNAUTHORIZED {
            l.record_failure(rate_limit_ip);
        } else if authenticated_success {
            l.record_success(rate_limit_ip);
        }
    }
    apply_security_headers(&mut resp);
    resp
}

pub(crate) fn check_auth(cfg: &WebConfig, headers: &HeaderMap) -> bool {
    let Some(ref expected) = cfg.auth_token else {
        return true;
    };
    if expected.is_empty() {
        return true;
    }
    if cfg.auth_bypass_local_lan
        && headers
            .get(INTERNAL_LAN_BYPASS_HEADER)
            .and_then(|v| v.to_str().ok())
            == Some(LAN_BYPASS_NONCE.as_str())
    {
        return true;
    }
    if headers
        .get(auth::INTERNAL_SESSION_AUTH_HEADER)
        .and_then(|v| v.to_str().ok())
        == Some(auth::SESSION_AUTH_NONCE.as_str())
    {
        return true;
    }
    let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    auth.strip_prefix("Bearer ")
        .map(|tok| SecretString::new(tok.to_string()) == *expected)
        .unwrap_or(false)
}

pub(crate) fn check_ws_query_token(cfg: &WebConfig, token: Option<&str>) -> bool {
    let Some(ref expected) = cfg.auth_token else {
        return true;
    };
    if expected.is_empty() {
        return true;
    }
    token
        .map(|tok| SecretString::new(tok.to_string()) == *expected)
        .unwrap_or(false)
}

pub(crate) fn err_status(e: &MonarrError) -> StatusCode {
    match e {
        MonarrError::Policy(_) => StatusCode::FORBIDDEN,
        MonarrError::NotFound(_) => StatusCode::NOT_FOUND,
        MonarrError::ModuleDisabled(_)
        | MonarrError::ModuleNotCompiled(_)
        | MonarrError::ModuleUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
        MonarrError::Network(_) | MonarrError::Indexer { .. } | MonarrError::Transfer { .. } => {
            StatusCode::BAD_GATEWAY
        }
        MonarrError::Database(_)
        | MonarrError::Storage(_)
        | MonarrError::Internal(_)
        | MonarrError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
        MonarrError::RateLimited { .. } => StatusCode::TOO_MANY_REQUESTS,
        MonarrError::Parse(_) | MonarrError::Config(_) => StatusCode::BAD_REQUEST,
    }
}

pub(crate) fn monarr_err_response(e: &MonarrError) -> Response {
    if let Some((module_opt, reason)) = e.module_unavailable_info() {
        let state = reason.as_str();
        let code = reason.error_code();
        let module_str = module_opt
            .map(|m| m.as_str().to_string())
            .or_else(|| match e {
                MonarrError::ModuleUnavailable(raw) => Some(raw.clone()),
                _ => None,
            });
        let body = json!({
            "error": e.to_string(),
            "code": code,
            "module": module_str,
            "state": state,
        });
        let mut resp = (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response();
        resp.headers_mut().insert(
            header::HeaderName::from_static("x-monarr-module-unavailable"),
            HeaderValue::from_static("1"),
        );
        resp.headers_mut().insert(
            header::HeaderName::from_static("x-monarr-module-state"),
            HeaderValue::from_static(state),
        );
        return resp;
    }
    json_err(err_status(e), e.to_string())
}

pub(crate) fn torznab_xml_unavailable_response(e: &MonarrError) -> Response {
    let reason = e
        .module_unavailable_info()
        .map(|(_, r)| r)
        .unwrap_or(monarr_core::ModuleUnavailableReason::Disabled);
    let state = reason.as_str();
    let safe_msg = monarr_core::redact_url_secrets(&e.to_string())
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;");
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<error code=\"203\" description=\"{safe_msg}\"/>"
    );
    let mut resp = (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
        body,
    )
        .into_response();
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-monarr-module-unavailable"),
        HeaderValue::from_static("1"),
    );
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-monarr-module-state"),
        HeaderValue::from_static(state),
    );
    resp
}

fn mcp_unavailable_response(e: &MonarrError, raw_body: &[u8]) -> Response {
    let (module_opt, reason) = e.module_unavailable_info().unwrap_or((
        Some(ModuleId::Mcp),
        monarr_core::ModuleUnavailableReason::Disabled,
    ));
    let rpc_code: i64 = match reason {
        monarr_core::ModuleUnavailableReason::Disabled => -32010,
        monarr_core::ModuleUnavailableReason::NotCompiled => -32011,
    };
    let module_str = module_opt
        .map(|m| m.as_str().to_string())
        .unwrap_or_else(|| ModuleId::Mcp.as_str().to_string());
    let req_id = serde_json::from_slice::<Value>(raw_body)
        .ok()
        .and_then(|v| v.get("id").cloned())
        .unwrap_or(Value::Null);
    let state = reason.as_str();
    let body = json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "error": {
            "code": rpc_code,
            "message": e.to_string(),
            "data": {
                "code": reason.error_code(),
                "module": module_str,
                "state": state,
            }
        }
    });
    let mut resp = (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response();
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-monarr-module-unavailable"),
        HeaderValue::from_static("1"),
    );
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-monarr-module-state"),
        HeaderValue::from_static(state),
    );
    resp
}

async fn require_module_middleware(
    State((control, module_id)): State<(Arc<dyn ControlPlane>, ModuleId)>,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    if let Err(e) = control.require_module_enabled(module_id).await {
        return monarr_err_response(&e);
    }
    next.run(req).await
}

async fn prowlarr_gate_middleware(
    State(gate): State<CompatRouterGateState>,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    let live_cfg = gate.resolve_web_config().await;
    let q_apikey = req.uri().query().and_then(|q| {
        url::form_urlencoded::parse(q.as_bytes())
            .find(|(k, _)| k == "apikey")
            .map(|(_, v)| v.into_owned())
    });
    let authorized = if check_auth(&live_cfg, req.headers()) {
        true
    } else if let Some(expected) = non_empty_secret(&live_cfg.auth_token) {
        let expected_sec = SecretString::new(expected.to_string());
        let hdr_ok = req
            .headers()
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| SecretString::new(v.trim().to_string()) == expected_sec);
        let q_ok = q_apikey
            .as_deref()
            .is_some_and(|v| SecretString::new(v.trim().to_string()) == expected_sec);
        hdr_ok || q_ok
    } else {
        true
    };
    if !authorized {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "message": "Unauthorized" })),
        )
            .into_response();
    }
    if let Err(e) = gate
        .control
        .require_module_enabled(ModuleId::Indexers)
        .await
    {
        return monarr_err_response(&e);
    }
    next.run(req).await
}

fn transfer_state_str(s: TransferState) -> &'static str {
    match s {
        TransferState::Queued => "queued",
        TransferState::FetchingMetadata => "fetching_metadata",
        TransferState::Checking => "checking",
        TransferState::Downloading => "downloading",
        TransferState::Seeding => "seeding",
        TransferState::Paused => "paused",
        TransferState::Completed => "completed",
        TransferState::Error => "error",
    }
}

const CONTENT_SECURITY_POLICY_VALUE: &str = "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob: https:; connect-src 'self'; font-src 'self' data:; manifest-src 'self'; object-src 'none'; base-uri 'self'; frame-ancestors 'none'";

fn parse_validated_csp_host(raw: &str) -> Option<String> {
    if raw.is_empty()
        || raw.chars().any(|c| {
            c.is_ascii_whitespace()
                || c.is_control()
                || matches!(c, ';' | ',' | '/' | '\\' | '?' | '#' | '@' | '%')
        })
    {
        return None;
    }
    if raw.starts_with('[') {
        let (bracketed_host, rest) = raw.split_once(']')?;
        let host_with_brackets = format!("{bracketed_host}]");
        let url::Host::Ipv6(v6) = url::Host::parse(&host_with_brackets).ok()? else {
            return None;
        };
        if rest.is_empty() {
            return Some(format!("[{v6}]"));
        }
        let port_str = rest.strip_prefix(':')?;
        if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let port = port_str.parse::<u16>().ok().filter(|&p| p > 0)?;
        return Some(format!("[{v6}]:{port}"));
    }
    if raw.contains('[') || raw.contains(']') {
        return None;
    }
    if let Some((host_part, port_str)) = raw.split_once(':') {
        if host_part.is_empty()
            || port_str.is_empty()
            || host_part.contains(':')
            || port_str.contains(':')
            || !port_str.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let port = port_str.parse::<u16>().ok().filter(|&p| p > 0)?;
        let parsed = url::Host::parse(host_part).ok()?;
        if matches!(parsed, url::Host::Ipv6(_)) {
            return None;
        }
        return Some(format!("{parsed}:{port}"));
    }
    let parsed = url::Host::parse(raw).ok()?;
    if matches!(parsed, url::Host::Ipv6(_)) {
        return None;
    }
    Some(parsed.to_string())
}

fn build_csp_header_value(raw_host: Option<&str>, status: StatusCode) -> HeaderValue {
    if status != StatusCode::FORBIDDEN {
        if let Some(host) = raw_host.and_then(parse_validated_csp_host) {
            let csp = format!(
                "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob: https:; connect-src 'self' ws://{host} wss://{host}; font-src 'self' data:; manifest-src 'self'; object-src 'none'; base-uri 'self'; frame-ancestors 'none'"
            );
            if let Ok(hv) = HeaderValue::from_str(&csp) {
                return hv;
            }
        }
    }
    HeaderValue::from_static(CONTENT_SECURITY_POLICY_VALUE)
}

async fn security_headers_middleware(req: axum::extract::Request, next: Next) -> Response {
    let raw_host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let mut resp = next.run(req).await;
    if resp.status() == StatusCode::SWITCHING_PROTOCOLS {
        return resp;
    }
    let csp_val = build_csp_header_value(raw_host.as_deref(), resp.status());
    let headers = resp.headers_mut();
    headers
        .entry(header::X_CONTENT_TYPE_OPTIONS)
        .or_insert_with(|| HeaderValue::from_static("nosniff"));
    headers
        .entry(header::X_FRAME_OPTIONS)
        .or_insert_with(|| HeaderValue::from_static("DENY"));
    headers
        .entry(header::REFERRER_POLICY)
        .or_insert_with(|| HeaderValue::from_static("no-referrer"));
    headers
        .entry(header::HeaderName::from_static(
            "cross-origin-opener-policy",
        ))
        .or_insert_with(|| HeaderValue::from_static("same-origin"));
    headers
        .entry(header::HeaderName::from_static(
            "cross-origin-resource-policy",
        ))
        .or_insert_with(|| HeaderValue::from_static("same-origin"));
    headers
        .entry(header::CONTENT_SECURITY_POLICY)
        .or_insert(csp_val);
    resp
}

#[derive(Clone)]
struct CompatRouterGateState {
    boot_cfg: WebConfig,
    control: Arc<dyn ControlPlane>,
    live_web_cfg: Option<Arc<tokio::sync::RwLock<WebConfig>>>,
}

impl CompatRouterGateState {
    async fn resolve_web_config(&self) -> WebConfig {
        if let Some(ref live) = self.live_web_cfg {
            return live.read().await.clone();
        }
        let mut cfg = self.boot_cfg.clone();
        if let Ok(status) = self.control.status_json().await {
            if let Some(shims) = status.get("compat_shims").and_then(Value::as_object) {
                if let Some(v) = shims.get("enable_sonarr_compat").and_then(Value::as_bool) {
                    cfg.enable_sonarr_compat = v;
                }
                if let Some(v) = shims.get("enable_radarr_compat").and_then(Value::as_bool) {
                    cfg.enable_radarr_compat = v;
                }
                if let Some(v) = shims.get("enable_torznab_proxy").and_then(Value::as_bool) {
                    cfg.enable_torznab_proxy = v;
                }
                if let Some(v) = shims
                    .get("seerr")
                    .or_else(|| shims.get("enable_seerr_compat"))
                    .and_then(Value::as_bool)
                {
                    cfg.enable_seerr_compat = v;
                }
            }
        }
        cfg
    }
}

fn non_empty_secret(sec: &Option<SecretString>) -> Option<&str> {
    sec.as_ref()
        .map(|s| s.expose_secret().trim())
        .filter(|s| !s.is_empty())
}

#[derive(Clone, Copy)]
pub(crate) struct TorznabGateVerified;

async fn control_has_db_users(control: &Arc<dyn ControlPlane>) -> bool {
    match control.seerr_auth_check().await {
        Ok(v) => {
            v.get("users_total")
                .and_then(Value::as_u64)
                .is_some_and(|n| n > 0)
                || v.get("setup_required").and_then(Value::as_bool) == Some(false)
        }
        Err(e) if e.is_module_unavailable() => false,
        Err(_) => true,
    }
}

/// Unified fail-closed Torznab API key check shared by `torznab_gate_middleware`
/// and `prowlarr_routes`.
///
/// When neither `torznab_api_key` nor `auth_token` is configured, fails closed unless
/// `cfg.allow_unauthenticated_non_loopback` is true or the request arrives on a direct
/// non-proxied loopback connection with zero DB users.
pub(crate) async fn validate_torznab_api_key(
    cfg: &WebConfig,
    control: &Arc<dyn ControlPlane>,
    headers: &HeaderMap,
    query_apikey: Option<&str>,
    connect_info: Option<SocketAddr>,
) -> bool {
    let expected =
        non_empty_secret(&cfg.torznab_api_key).or_else(|| non_empty_secret(&cfg.auth_token));
    if let Some(expected) = expected {
        let expected_sec = SecretString::new(expected.to_string());
        if let Some(hdr) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
            if SecretString::new(hdr.trim().to_string()) == expected_sec {
                return true;
            }
        }
        if let Some(qk) = query_apikey {
            if SecretString::new(qk.trim().to_string()) == expected_sec {
                return true;
            }
        }
        return false;
    }
    if cfg.allow_unauthenticated_non_loopback {
        return true;
    }
    let peer_ip = connect_info.map(|sa| monarr_core::net::canonicalize_ip(sa.ip()));
    let direct_loopback =
        peer_ip.is_some_and(|ip| ip.is_loopback()) && !has_proxy_forwarding_header(headers);
    if !direct_loopback {
        return false;
    }
    !control_has_db_users(control).await
}

async fn torznab_gate_middleware(
    State(gate): State<CompatRouterGateState>,
    mut req: axum::extract::Request,
    next: Next,
) -> Response {
    req.extensions_mut().remove::<TorznabGateVerified>();
    let live_cfg = gate.resolve_web_config().await;
    if !live_cfg.enable_torznab_proxy {
        return StatusCode::NOT_FOUND.into_response();
    }
    let q_apikey = req.uri().query().and_then(|q| {
        url::form_urlencoded::parse(q.as_bytes())
            .find(|(k, _)| k == "apikey")
            .map(|(_, v)| v.into_owned())
    });
    let connect_info = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(sa)| *sa);
    if !validate_torznab_api_key(
        &live_cfg,
        &gate.control,
        req.headers(),
        q_apikey.as_deref(),
        connect_info,
    )
    .await
    {
        return prowlarr_routes::torznab_unauth_xml();
    }
    if let Err(e) = gate
        .control
        .require_module_enabled(ModuleId::Indexers)
        .await
    {
        return torznab_xml_unavailable_response(&e);
    }
    req.extensions_mut().insert(TorznabGateVerified);
    next.run(req).await
}

async fn arr_compat_gate_middleware(
    State((gate, domain)): State<(CompatRouterGateState, arr_compat::ArrCompatDomain)>,
    mut req: axum::extract::Request,
    next: Next,
) -> Response {
    let live_cfg = gate.resolve_web_config().await;
    let enabled = match domain {
        arr_compat::ArrCompatDomain::Sonarr => live_cfg.enable_sonarr_compat,
        arr_compat::ArrCompatDomain::Radarr => live_cfg.enable_radarr_compat,
    };
    if !enabled {
        return StatusCode::NOT_FOUND.into_response();
    }
    let q_apikey = req.uri().query().and_then(|q| {
        url::form_urlencoded::parse(q.as_bytes())
            .find(|(k, _)| k == "apikey")
            .map(|(_, v)| v.into_owned())
    });
    if !arr_compat::check_arr_auth(&live_cfg, domain, req.headers(), q_apikey.as_deref()) {
        return arr_compat::unauth_response();
    }
    if !arr_compat::check_arr_auth(&gate.boot_cfg, domain, req.headers(), q_apikey.as_deref()) {
        let boot_compat = match domain {
            arr_compat::ArrCompatDomain::Sonarr => {
                non_empty_secret(&gate.boot_cfg.sonarr_compat_api_key)
            }
            arr_compat::ArrCompatDomain::Radarr => {
                non_empty_secret(&gate.boot_cfg.radarr_compat_api_key)
            }
        };
        if let Some(k) = boot_compat {
            if let Ok(hv) = HeaderValue::from_str(k) {
                req.headers_mut().insert("x-api-key", hv);
            }
        } else if let Some(tok) = non_empty_secret(&gate.boot_cfg.auth_token) {
            if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {tok}")) {
                req.headers_mut().insert(header::AUTHORIZATION, hv);
            }
        }
    }
    next.run(req).await
}

async fn seerr_compat_gate_middleware(
    State(gate): State<CompatRouterGateState>,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    let live_cfg = gate.resolve_web_config().await;
    if !live_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let q_apikey = req.uri().query().and_then(|q| {
        url::form_urlencoded::parse(q.as_bytes())
            .find(|(k, _)| k == "apikey")
            .map(|(_, v)| v.into_owned())
    });
    if !seerr_compat::check_seerr_auth(&live_cfg, req.headers(), q_apikey.as_deref()) {
        return seerr_compat::unauth_response();
    }
    next.run(req).await
}

pub fn build_router(state: WebAppState, extra_media_router: Option<Router>) -> Router {
    build_router_with_livetv(state, extra_media_router, None)
}

pub fn build_router_with_livetv(
    state: WebAppState,
    extra_media_router: Option<Router>,
    extra_livetv_router: Option<Router>,
) -> Router {
    let web_tel = Arc::new(WebTelemetryState::with_runtime(
        state.events.clone(),
        resolved_assistant_url(&state.cfg),
    ));
    build_router_with_telemetry_live_config_and_livetv(
        state,
        extra_media_router,
        extra_livetv_router,
        web_tel,
        None,
        None,
    )
}

pub fn build_router_with_live_config(
    state: WebAppState,
    extra_media_router: Option<Router>,
    live_web_cfg: Arc<tokio::sync::RwLock<WebConfig>>,
) -> Router {
    let web_tel = Arc::new(WebTelemetryState::with_runtime(
        state.events.clone(),
        resolved_assistant_url(&state.cfg),
    ));
    build_router_with_telemetry_live_config_and_livetv(
        state,
        extra_media_router,
        None,
        web_tel,
        Some(live_web_cfg),
        None,
    )
}

#[cfg(test)]
fn build_router_with_telemetry(
    state: WebAppState,
    extra_media_router: Option<Router>,
    web_tel: Arc<WebTelemetryState>,
) -> Router {
    build_router_with_telemetry_live_config_and_livetv(
        state,
        extra_media_router,
        None,
        web_tel,
        None,
        None,
    )
}

fn build_router_with_telemetry_live_config_and_livetv(
    state: WebAppState,
    extra_media_router: Option<Router>,
    extra_livetv_router: Option<Router>,
    web_tel: Arc<WebTelemetryState>,
    live_web_cfg: Option<Arc<tokio::sync::RwLock<WebConfig>>>,
    reaper_cancel: Option<CancellationToken>,
) -> Router {
    let mut app = Router::new()
        .route("/healthz", get(healthz))
        .route("/favicon.ico", get(favicon_svg))
        .route("/manifest.webmanifest", get(manifest_webmanifest))
        .route("/api/v1/health", get(healthz))
        .route("/", get(index_html))
        .route("/overview", get(index_html))
        .route("/library", get(index_html))
        .route("/library/{*rest}", get(index_html))
        .route("/schedule", get(index_html))
        .route("/schedule/{*rest}", get(index_html))
        .route("/requests", get(index_html))
        .route("/requests/{*rest}", get(index_html))
        .route("/pipeline", get(index_html))
        .route("/pipeline/{*rest}", get(index_html))
        .route("/globe", get(index_html))
        .route("/ops", get(index_html))
        .route("/ops/{*rest}", get(index_html))
        .route("/settings", get(index_html))
        .route("/settings/{*rest}", get(index_html))
        .route("/assets/monarr-ui.css", get(asset_monarr_ui_css))
        .route("/assets/monarr-ui.js", get(asset_monarr_ui_js))
        .route("/assets/monarr-ui.wasm", get(asset_monarr_ui_wasm))
        .route("/assets/monarr-boot.js", get(asset_monarr_boot_js))
        .route("/api/v1/status", get(api_status))
        .route(
            "/api/v1/system/cutover-readiness",
            get(api_cutover_readiness),
        )
        .route("/api/v1/modules", get(api_modules_list))
        .route("/api/v1/modules/{id}/toggle", post(api_module_toggle))
        .route("/api/v1/config", get(api_config_get))
        .route("/api/v1/config", patch(api_config_patch))
        .route(
            "/api/v1/indexers",
            get(api_indexers_list).post(api_indexers_upsert),
        )
        .route("/api/v1/indexers/presets", get(api_indexers_presets))
        .route("/api/v1/indexers/sync", post(api_indexers_sync))
        .route(
            "/api/v1/indexers/{id}",
            patch(prowlarr_routes::api_indexers_patch).delete(api_indexers_delete),
        )
        .route("/api/v1/indexers/{id}/test", post(api_indexer_test))
        .route("/api/v1/search", get(api_search))
        .route("/api/v1/transfers", get(api_transfers_list))
        .route("/api/v1/transfers", post(api_transfer_add))
        .route(
            "/api/v1/transfers/limits",
            get(api_transfer_limits_get)
                .put(api_transfer_limits_set)
                .post(api_transfer_limits_set),
        )
        .route("/api/v1/transfers/routing", get(api_transfer_routing_get))
        .route("/api/v1/transfers/routing", post(api_transfer_routing_set))
        .route("/api/v1/transfers/migrate", post(api_transfer_migrate))
        .route("/api/v1/transfers/ban-peers", post(api_transfer_ban_peers))
        .route("/api/v1/transfers/{hash}", get(api_transfer_inspect))
        .route(
            "/api/v1/transfers/{hash}/diagnose",
            get(api_transfer_diagnose),
        )
        .route("/api/v1/metrics", get(api_metrics))
        .route(
            "/api/v1/transfers/{hash}/control",
            post(api_transfer_control),
        )
        .route("/api/v1/transfers/{hash}/tune", patch(api_transfer_tune))
        .route(
            "/api/v1/transfers/{hash}/location",
            post(api_transfer_location),
        )
        .route(
            "/api/v1/transfers/{hash}/file-priority",
            post(api_transfer_file_priority),
        )
        .route(
            "/api/v1/transfers/{hash}/bindings",
            put(api_transfer_bindings),
        )
        .route(
            "/api/v1/transfers/{hash}/trackers",
            post(api_transfer_trackers),
        )
        .route("/api/v1/library", get(api_library_list))
        .route("/api/v1/library", post(api_library_add))
        .route("/api/v1/library/discover", post(api_library_discover))
        .route("/api/v1/storage/stats", get(api_storage_stats))
        .route("/api/v1/storage/scan", post(api_storage_scan))
        .route(
            "/api/v1/library/{id}/provenance",
            get(api_library_provenance),
        )
        .route("/api/v1/library/{id}/search", post(api_library_search))
        .route("/api/v1/library/{id}/grab", post(api_library_grab))
        .route("/api/v1/library/{id}/nodes", get(api_library_nodes))
        .route("/api/v1/library/{id}/nodes", post(api_library_node_add))
        .route(
            "/api/v1/library/{id}/nodes/{node_id}/priority",
            post(api_library_node_priority),
        )
        .route(
            "/api/v1/library/{id}/external-ids",
            post(api_library_external_id_add),
        )
        .route(
            "/api/v1/transfers/{hash}/blocklist",
            post(api_transfer_blocklist),
        )
        .route("/api/v1/ecosystem", get(api_ecosystem))
        .route("/api/v1/hunt/run", post(api_hunt_run))
        .route("/api/v1/hygiene/evaluate", post(api_hygiene_evaluate))
        .route("/api/v1/subtitles/scan", post(api_subtitles_scan))
        .route("/api/v1/transcode/plan", post(api_transcode_plan))
        .route("/api/v1/transcode/execute", post(api_transcode_execute))
        .route("/api/v1/integrity/scan", post(api_integrity_scan))
        .route("/api/v1/collections", get(api_collections))
        .route(
            "/api/v1/collections/sync-plex",
            post(api_collections_sync_plex),
        )
        .route("/api/v1/policy/bundles", get(api_policy_bundles))
        .route("/api/v1/policy/sync", post(api_policy_sync))
        .route("/api/v1/requests", get(api_requests_list))
        .route("/api/v1/requests", post(api_requests_submit))
        .route("/api/v1/requests/{id}", delete(api_request_delete))
        .route("/api/v1/requests/{id}/approve", post(api_request_approve))
        .route("/api/v1/requests/{id}/decline", post(api_request_decline))
        .route("/api/v1/retention/evaluate", post(api_retention_evaluate))
        .route(
            "/api/v1/retention/rules",
            get(api_retention_rules_list).post(api_retention_rule_upsert),
        )
        .route(
            "/api/v1/retention/rules/{id}",
            delete(api_retention_rule_delete),
        )
        .route("/api/v1/retention/queue", get(api_retention_queue_list))
        .route(
            "/api/v1/retention/queue/execute",
            post(api_retention_queue_execute),
        )
        .route(
            "/api/v1/retention/execute",
            post(api_retention_queue_execute),
        )
        .route("/api/v1/telemetry", get(api_telemetry_summary))
        .route("/api/v1/telemetry/events", post(api_telemetry_record))
        .route(
            "/api/v1/notifications",
            get(api_notifications_list).post(auth::api_notif_channel_upsert),
        )
        .route("/api/v1/notifications/test", post(api_notifications_test))
        .route("/api/v1/invites", get(api_invites_list))
        .route("/api/v1/invites", post(api_invites_create))
        .route("/api/v1/invites/redeem", post(api_invites_redeem))
        .route("/api/v1/livetv/channels", get(api_livetv_channels))
        .route("/api/v1/livetv/channels", post(api_livetv_channel_upsert))
        .route("/api/v1/livetv/import-m3u", post(api_livetv_import_m3u))
        .route("/api/v1/livetv/playlist.m3u", get(api_livetv_m3u))
        .route("/api/v1/livetv/epg.xml", get(api_livetv_xmltv))
        .route("/api/v1/arr/discover", get(api_arr_discover))
        .route("/api/v1/arr/port", post(api_arr_port))
        .route("/api/v1/transition/status", get(api_transition_status))
        .route("/api/v1/transition/discover", post(api_transition_discover))
        .route("/api/v1/transition/secrets", post(api_transition_secrets))
        .route("/api/v1/transition/shadow", post(api_transition_shadow))
        .route("/api/v1/transition/parity", post(api_transition_parity))
        .route("/api/v1/transition/cutover", post(api_transition_cutover))
        .route("/api/v1/transition/rollback", post(api_transition_rollback))
        .route(
            "/api/v1/transition/artifacts",
            get(api_transition_artifacts),
        )
        .route("/api/v1/calendar", get(api_calendar))
        .route("/api/v1/scoring/explain", get(api_scoring_explain))
        .route(
            "/api/v1/tv/{id}",
            get(api_tv_detail)
                .patch(parity_routes::api_tv_update)
                .delete(parity_routes::api_library_delete),
        )
        .route("/api/v1/tv/{id}/monitor", post(api_tv_monitor))
        .route(
            "/api/v1/library/{id}/nodes/{node_id}",
            patch(api_library_node_monitor),
        )
        .route("/api/v1/movies/rss-sync", post(api_movies_rss_sync))
        .route(
            "/api/v1/movies/refresh-metadata",
            post(api_movies_refresh_metadata),
        )
        .route("/api/v1/movies/collections", get(api_movies_collections))
        .route(
            "/api/v1/movies/collections/{id}",
            get(parity_routes::api_movies_collection_detail)
                .patch(api_movies_collection_update)
                .delete(api_movies_collection_delete),
        )
        .route(
            "/api/v1/movies/exclusions",
            get(api_movies_exclusions_list).post(api_movies_exclusion_add),
        )
        .route(
            "/api/v1/movies/exclusions/{id}",
            delete(api_movies_exclusion_delete),
        )
        .route(
            "/api/v1/movies/{id}",
            get(api_movie_detail)
                .patch(api_movie_update)
                .delete(parity_routes::api_library_delete),
        )
        .route(
            "/api/v1/library/{id}/interactive-search",
            post(api_library_interactive_search),
        )
        .route(
            "/api/v1/manual-import",
            get(api_manual_import_preview).post(api_manual_import_execute),
        )
        .route("/api/v1/wanted/missing", get(api_wanted_missing))
        .route("/api/v1/wanted/unreleased", get(api_wanted_unreleased))
        .route("/api/v1/wanted/cutoff", get(api_wanted_cutoff))
        .route("/api/v1/activity/queue", get(api_activity_queue))
        .route("/api/v1/activity/history", get(api_activity_history))
        .route("/api/v1/activity/blocklist", get(api_activity_blocklist))
        .route(
            "/api/v1/activity/blocklist/{id}",
            delete(api_activity_blocklist_delete),
        )
        .route(
            "/api/v1/library/{id}/rename-preview",
            get(api_library_rename_preview),
        )
        .route(
            "/api/v1/library/{id}/rename-apply",
            post(api_library_rename_apply),
        )
        .route(
            "/api/v1/profiles/quality",
            get(api_profiles_quality_list).post(api_profiles_quality_upsert),
        )
        .route(
            "/api/v1/profiles/quality-definitions",
            get(api_profiles_quality_definitions_list).put(api_profiles_quality_definitions_upsert),
        )
        .route(
            "/api/v1/profiles/custom-formats",
            get(api_profiles_cf_list).post(api_profiles_cf_upsert),
        )
        .route(
            "/api/v1/profiles/delay",
            get(api_profiles_delay_list).post(parity_routes::api_delay_profile_upsert),
        )
        .route(
            "/api/v1/profiles/release",
            get(api_profiles_release_list).post(parity_routes::api_release_profile_upsert),
        )
        .route(
            "/api/v1/naming/{kind}",
            get(api_naming_get)
                .put(api_naming_set)
                .patch(api_naming_set),
        )
        .route("/api/v1/guardian/audit", get(api_guardian_audit))
        .route("/api/v1/guardian/prune", post(api_guardian_prune))
        .route("/api/v1/guardian/history", get(api_guardian_history))
        .route(
            "/api/v1/guardian/btn-account",
            get(api_guardian_btn_account),
        )
        .route("/api/v1/guardian/btn-sync", post(api_guardian_btn_sync))
        .route("/api/v1/guardian/btn-intel", get(api_guardian_btn_intel))
        .route(
            "/api/v1/crossseed/btn-hashes",
            post(api_crossseed_btn_hashes),
        )
        .route("/api/v1/secrets", get(api_secrets_list))
        .route(
            "/api/v1/secrets/visibility",
            post(api_secrets_visibility_set),
        )
        .route(
            "/api/v1/secrets/extract-passkey",
            post(api_secrets_extract_passkey)
                .layer(axum::extract::DefaultBodyLimit::max(12 * 1024 * 1024)),
        )
        .route(
            "/api/v1/secrets/{key}",
            post(api_secrets_set).delete(api_secrets_delete),
        )
        .route("/api/v1/secrets/{key}/test", post(api_secrets_test))
        .route("/api/v1/mediaserver/status", get(api_mediaserver_status))
        .route("/api/v1/plex/status", get(api_plex_status))
        .route("/api/v1/plex/sessions", get(api_plex_sessions))
        .route("/api/v1/plex/drift", get(api_plex_drift))
        .route("/api/v1/plex/sync", post(api_plex_sync))
        .route("/api/v1/plex/scan", post(api_plex_scan))
        .route("/api/v1/plex/test", post(api_plex_test))
        .route("/api/v1/plex/auth/pin", post(api_plex_auth_pin_create))
        .route("/api/v1/plex/auth/pin/{id}", get(api_plex_auth_pin_check))
        .route("/api/v1/artwork/{item_id}", get(api_plex_artwork_signed))
        .route("/api/v1/metadata/status", get(api_metadata_status))
        .route("/api/v1/metadata/lookup", get(api_metadata_lookup))
        .route("/api/v1/metadata/refresh", post(api_metadata_refresh))
        .route(
            "/api/v1/library/{id}/artwork/candidates",
            get(api_artwork_candidates),
        )
        .route("/api/v1/library/{id}/artwork/pin", post(api_artwork_pin))
        .route("/api/v1/horizon/status", get(api_horizon_status))
        .route("/api/v1/horizon/recent", get(api_horizon_recent))
        .route("/api/v1/horizon/premieres", get(api_horizon_premieres))
        .route("/api/v1/horizon/next", get(api_horizon_next))
        .route("/api/v1/horizon/conflicts", get(api_horizon_conflicts))
        .route("/api/v1/horizon/audit", get(api_horizon_audit))
        .route("/api/v1/horizon/sync", post(api_horizon_sync))
        .route("/api/v1/horizon/curate", post(api_horizon_curate))
        .route(
            "/api/v1/horizon/conflicts/{id}/resolve",
            post(api_horizon_resolve_conflict),
        )
        .route(
            "/api/v1/horizon/titles/{id}/track",
            post(api_horizon_track_title),
        )
        .route(
            "/api/v1/horizon/titles/{id}/state",
            post(api_horizon_set_title_state),
        )
        .route("/api/v1/events/recent", get(api_events_recent))
        .route("/api/v1/assistant/status", get(api_assistant_status))
        .route(
            "/api/v1/assistant/config",
            get(api_assistant_config_get).post(api_assistant_config_set),
        )
        .route("/api/v1/assistant/install", post(api_assistant_install))
        .route(
            "/api/v1/assistant/install/status",
            get(api_assistant_install_status),
        )
        .route(
            "/api/v1/assistant/auth/start",
            post(api_assistant_auth_start),
        )
        .route(
            "/api/v1/assistant/auth/submit",
            post(api_assistant_auth_submit),
        )
        .route(
            "/api/v1/assistant/auth/status",
            get(api_assistant_auth_status),
        )
        .route(
            "/api/v1/assistant/ollama/pull",
            post(api_assistant_ollama_pull),
        )
        .route("/api/v1/assistant/diagnose", post(api_assistant_diagnose))
        .route("/api/v1/assistant/repair", post(api_assistant_repair))
        .route("/api/v1/assistant/incidents", get(api_assistant_incidents))
        .route(
            "/api/v1/assistant/auto-remediate",
            post(api_assistant_auto_remediate),
        )
        .route(
            "/api/v1/assistant/incidents/dismiss",
            post(api_assistant_incidents_dismiss),
        )
        .route(
            "/api/v1/assistant/incidents/retry",
            post(api_assistant_incidents_retry),
        )
        .route(
            "/api/v1/assistant/incidents/{id}/verification",
            post(api_assistant_incidents_verification),
        )
        .route(
            "/api/v1/assistant/incidents/{id}/merge",
            post(api_assistant_incidents_merge),
        )
        .route(
            "/api/v1/tv-alerts",
            get(api_tv_alerts_list).post(api_tv_alerts_create),
        )
        .route("/api/v1/tv-alerts/clear-all", post(api_tv_alerts_clear_all))
        .route("/api/v1/tv-alerts/{id}/clear", post(api_tv_alerts_clear))
        .route("/api/v1/tv/rss-sync", post(api_tv_rss_sync))
        .route("/api/v1/tv/refresh-metadata", post(api_tv_refresh_metadata))
        .route("/api/v1/tv/release-metrics", get(api_tv_release_metrics))
        .route("/api/v1/racer/status", get(api_racer_status))
        .route(
            "/api/v1/racer/filters",
            get(api_racer_filters_list).post(api_racer_filter_upsert),
        )
        .route(
            "/api/v1/racer/filters/{id}",
            delete(api_racer_filter_delete),
        )
        .route("/api/v1/email/status", get(api_email_status))
        .route("/api/v1/email/config", put(api_email_config))
        .route("/api/v1/email/provision", post(api_email_provision))
        .route("/api/v1/email/test", post(api_email_test))
        .route("/api/v1/email/send", post(api_email_send))
        .route("/api/v1/onboarding/status", get(api_onboarding_status))
        .route(
            "/api/v1/onboarding/irc-bridge",
            put(api_onboarding_irc_bridge),
        )
        .route(
            "/api/v1/onboarding/irc-bridge/provision",
            post(api_onboarding_provision_irc_bridge),
        )
        .route(
            "/api/v1/onboarding/test-summary",
            post(api_onboarding_test_summary),
        )
        .route("/api/v1/youtube/status", get(api_youtube_status))
        .route(
            "/api/v1/youtube/oauth/config",
            post(api_youtube_oauth_config),
        )
        .route(
            "/api/v1/youtube/oauth/device/start",
            post(api_youtube_oauth_device_start),
        )
        .route(
            "/api/v1/youtube/oauth/device/poll",
            post(api_youtube_oauth_device_poll),
        )
        .route(
            "/api/v1/youtube/oauth/start",
            post(api_youtube_oauth_web_start),
        )
        .route(
            "/api/v1/youtube/oauth/callback",
            get(api_youtube_oauth_web_callback),
        )
        .route(
            "/api/v1/youtube/oauth/disconnect",
            post(api_youtube_oauth_disconnect),
        )
        .route(
            "/api/v1/youtube/subscriptions/sync",
            post(api_youtube_sync_subscriptions),
        )
        .route(
            "/api/v1/youtube/channels",
            get(api_youtube_channels_list).post(api_youtube_channel_add),
        )
        .route(
            "/api/v1/youtube/channels/bulk-select",
            post(api_youtube_channels_bulk_select),
        )
        .route(
            "/api/v1/youtube/channels/{id}",
            patch(api_youtube_channel_update).delete(api_youtube_channel_delete),
        )
        .route(
            "/api/v1/youtube/channels/{id}/poll",
            post(api_youtube_channel_poll_one),
        )
        .route("/api/v1/youtube/poll", post(api_youtube_poll_all))
        .route("/api/v1/youtube/videos", get(api_youtube_videos_list))
        .route("/api/v1/youtube/grab", post(api_youtube_grab))
        .route(
            "/api/v1/youtube/search-wanted",
            post(api_youtube_search_wanted),
        )
        .route("/api/v1/youtube/grab-wanted", post(api_youtube_grab_wanted))
        .route(
            "/api/v1/youtube/videos/{id}/action",
            post(api_youtube_video_action),
        )
        .route("/api/v1/youtube/queue/run", post(api_youtube_queue_run))
        .route("/assets/world-land.bin", get(globe::asset_world_land))
        .route("/assets/world-borders.bin", get(globe::asset_world_borders))
        .route("/assets/world-fiber.bin", get(globe::asset_world_fiber))
        .route("/assets/globe.js", get(globe::asset_globe_js))
        .route("/api/v1/globe/status", get(globe::api_globe_status))
        .route("/api/v1/globe/snapshot", get(globe::api_globe_snapshot))
        .route("/api/v1/globe/history", get(globe::api_globe_history))
        .route("/api/v1/globe/ban-peer", post(globe::api_globe_ban_peer))
        .route("/api/v1/globe/home", post(globe::api_globe_set_home))
        .route("/api/v1/globe/geocode", get(globe::api_globe_geocode))
        .route(
            "/api/v1/globe/atlas/download",
            post(globe::api_globe_download_atlas),
        )
        .route("/ws/globe", get(globe::ws_globe))
        .route("/ws/events", get(ws_events))
        .route("/api/v1/web/telemetry", get(api_web_telemetry))
        .route(
            "/api/v1/web/telemetry/client-error",
            post(api_web_telemetry_client_error),
        )
        .route("/api/v1/web/errors", get(api_web_errors_list))
        .route("/api/v1/web/errors/config", post(api_web_errors_config))
        .route(
            "/api/v1/web/errors/{fingerprint}/remediate",
            post(api_web_errors_remediate),
        )
        .route(
            "/api/v1/web/errors/{fingerprint}/dismiss",
            post(api_web_errors_dismiss),
        )
        .route("/api/v1/mcp/audit", get(api_mcp_audit_list))
        .route(
            "/mcp",
            post(mcp_http_handler).layer(axum::extract::DefaultBodyLimit::max(
                state
                    .mcp
                    .as_ref()
                    .map(|m| m.max_message_bytes())
                    .unwrap_or(24 * 1024 * 1024),
            )),
        )
        .with_state(state.clone());

    let compat_gate = CompatRouterGateState {
        boot_cfg: state.cfg.clone(),
        control: Arc::clone(&state.control),
        live_web_cfg: live_web_cfg.clone(),
    };
    app = app
        .merge(auth::router().with_state(state.clone()))
        .merge(transfer_ops::router().with_state(state.clone()))
        .merge(prowlarr_routes::indexer_parity_router().with_state(state.clone()))
        .merge(
            prowlarr_routes::prowlarr_router()
                .with_state(state.clone())
                .layer(middleware::from_fn_with_state(
                    compat_gate.clone(),
                    prowlarr_gate_middleware,
                )),
        )
        .merge(parity_routes::router().with_state(state.clone()))
        .merge(livetv_routes::router().with_state(state.clone()))
        .merge(
            prowlarr_routes::torznab_router()
                .with_state(state.clone())
                .layer(middleware::from_fn_with_state(
                    compat_gate.clone(),
                    torznab_gate_middleware,
                )),
        )
        .nest(
            "/sonarr",
            sonarr_compat::router()
                .with_state(state.clone())
                .layer(middleware::from_fn_with_state(
                    (Arc::clone(&state.control), ModuleId::MediaTv),
                    require_module_middleware,
                ))
                .layer(middleware::from_fn_with_state(
                    (compat_gate.clone(), arr_compat::ArrCompatDomain::Sonarr),
                    arr_compat_gate_middleware,
                )),
        )
        .nest(
            "/radarr",
            radarr_compat::router()
                .with_state(state.clone())
                .layer(middleware::from_fn_with_state(
                    (Arc::clone(&state.control), ModuleId::MediaMovies),
                    require_module_middleware,
                ))
                .layer(middleware::from_fn_with_state(
                    (compat_gate.clone(), arr_compat::ArrCompatDomain::Radarr),
                    arr_compat_gate_middleware,
                )),
        )
        .nest(
            "/seerr",
            seerr_compat::router()
                .with_state(state.clone())
                .layer(middleware::from_fn_with_state(
                    (Arc::clone(&state.control), ModuleId::Requests),
                    require_module_middleware,
                ))
                .layer(middleware::from_fn_with_state(
                    compat_gate,
                    seerr_compat_gate_middleware,
                )),
        );

    let layer_state = state;

    if let Some(media_router) = extra_media_router {
        app = app.nest(
            "/media",
            media_router
                .fallback(|| async { StatusCode::NOT_FOUND })
                .layer(middleware::from_fn_with_state(
                    (Arc::clone(&layer_state.control), ModuleId::MediaServer),
                    require_module_middleware,
                )),
        );
    } else {
        let uncompiled_media = Router::new()
            .fallback(|State(st): State<WebAppState>| async move {
                match st
                    .control
                    .require_module_enabled(ModuleId::MediaServer)
                    .await
                {
                    Err(e) => monarr_err_response(&e),
                    Ok(()) => {
                        monarr_err_response(&MonarrError::ModuleNotCompiled(ModuleId::MediaServer))
                    }
                }
            })
            .with_state(layer_state.clone());
        app = app.nest("/media", uncompiled_media);
    }
    if let Some(livetv_router) = extra_livetv_router {
        app = app.merge(livetv_router.layer(middleware::from_fn_with_state(
            (Arc::clone(&layer_state.control), ModuleId::LiveTv),
            require_module_middleware,
        )));
    }

    let read_cache = Arc::new(WebReadCache::new());
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let reaper_cache = Arc::clone(&read_cache);
        handle.spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(5));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            if let Some(tok) = reaper_cancel {
                loop {
                    tokio::select! {
                        _ = tok.cancelled() => break,
                        _ = interval.tick() => {
                            reaper_cache.prune_expired().await;
                        }
                    }
                }
            } else {
                loop {
                    interval.tick().await;
                    reaper_cache.prune_expired().await;
                }
            }
        });
    }
    let auth_limiter = Arc::new(AuthRateLimiter::new(
        layer_state.cfg.auth_max_failures,
        layer_state.cfg.auth_ban_secs,
    ));
    let auth_ip_limiter = Arc::new(auth::AuthIpLimiter::new());
    let ws_tickets = Arc::new(auth::WsTicketStore::new());
    let tel_state = (
        Arc::clone(&web_tel),
        layer_state.cfg.clone(),
        live_web_cfg.clone(),
    );
    app.layer(Extension(read_cache))
        .layer(Extension(Arc::clone(&web_tel)))
        .layer(middleware::from_fn_with_state(
            layer_state.clone(),
            auth::session_rbac_middleware,
        ))
        .layer(Extension(ws_tickets))
        .layer(middleware::from_fn_with_state(
            (layer_state, live_web_cfg),
            local_lan_auth_middleware,
        ))
        .layer(Extension(auth_limiter))
        .layer(Extension(auth_ip_limiter))
        .layer(middleware::from_fn_with_state(
            tel_state,
            web_telemetry_middleware,
        ))
        .layer(middleware::from_fn(security_headers_middleware))
}

async fn api_web_telemetry(
    State(st): State<WebAppState>,
    Extension(tel): Extension<Arc<WebTelemetryState>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let rss_bytes = read_process_rss_bytes_async().await;
    Json(tel.snapshot_with_rss(rss_bytes)).into_response()
}

async fn api_web_telemetry_client_error(
    State(st): State<WebAppState>,
    Extension(tel): Extension<Arc<WebTelemetryState>>,
    headers: HeaderMap,
    Json(body): Json<ClientErrorBody>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if body.message.trim().is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "message is required");
    }
    let lower = body.message.to_ascii_lowercase();
    if lower.contains("503")
        && (lower.contains("disabled or unavailable")
            || lower.contains("is disabled")
            || lower.contains("not compiled")
            || lower.contains("module unavailable"))
    {
        return Json(json!({ "ok": true, "ignored": "module_unavailable" })).into_response();
    }
    tel.record_client_error(&body);
    let sev = body.severity.as_deref().unwrap_or("error");
    let kind = body.kind.as_deref().unwrap_or("client_error");
    let src = body.source.as_deref().unwrap_or("browser");
    let tab = body.tab.as_deref().unwrap_or("unknown");
    let fp = capture_site_error(&tel, sev, kind, src, tab, &body.message, false);
    Json(json!({ "ok": true, "fingerprint": fp })).into_response()
}

async fn api_web_errors_list(
    State(st): State<WebAppState>,
    Extension(tel): Extension<Arc<WebTelemetryState>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    Json(tel.errors_snapshot()).into_response()
}

async fn api_web_errors_config(
    State(st): State<WebAppState>,
    Extension(tel): Extension<Arc<WebTelemetryState>>,
    headers: HeaderMap,
    Json(body): Json<ErrorConfigBody>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    tel.auto_remediate_enabled
        .store(body.auto_remediate_enabled, Ordering::Relaxed);
    let url = format!("{}/v1/config", resolved_assistant_url(&st.cfg));
    let enabled = body.auto_remediate_enabled;
    tokio::spawn(async move {
        let _ = assistant_json_post(url, json!({ "auto_triage_enabled": enabled }), 5).await;
    });
    Json(tel.errors_snapshot()).into_response()
}

async fn api_web_errors_remediate(
    State(st): State<WebAppState>,
    Extension(tel): Extension<Arc<WebTelemetryState>>,
    headers: HeaderMap,
    AxumPath(fingerprint): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let entry = {
        let guard = tel.buffers.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .active_errors
            .iter()
            .find(|it| it.fingerprint == fingerprint)
            .cloned()
    };
    let Some(entry) = entry else {
        return json_err(StatusCode::NOT_FOUND, "error fingerprint not found");
    };
    spawn_auto_remediate(Arc::clone(&tel), entry, true);
    Json(json!({ "ok": true, "started": true, "fingerprint": fingerprint })).into_response()
}

async fn api_web_errors_dismiss(
    State(st): State<WebAppState>,
    Extension(tel): Extension<Arc<WebTelemetryState>>,
    headers: HeaderMap,
    AxumPath(fingerprint): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if !tel.dismiss_error(&fingerprint) {
        return json_err(StatusCode::NOT_FOUND, "error fingerprint not found");
    }
    Json(tel.errors_snapshot()).into_response()
}

async fn healthz(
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

async fn favicon_svg() -> Response {
    const SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32"><rect width="32" height="32" rx="7" fill="#0ea5e9"/><path d="M7 23V9h4l5 8 5-8h4v14h-3.8v-8.2L17.3 21h-2.6L10.8 14.8V23H7z" fill="#fff"/></svg>"##;
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/svg+xml; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        SVG,
    )
        .into_response()
}

async fn manifest_webmanifest() -> Response {
    const MANIFEST_JSON: &str = r##"{"name":"Monarr","short_name":"Monarr","start_url":"/requests","scope":"/","display":"standalone","theme_color":"#0f141e","background_color":"#0f141e","icons":[{"src":"/favicon.ico","sizes":"any","type":"image/svg+xml"}]}"##;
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

async fn index_html(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !eff_cfg.enable_ui {
        return (StatusCode::NOT_FOUND, Html("UI disabled".to_string())).into_response();
    }
    assets::serve_precompressed_asset(
        &headers,
        assets::DASHBOARD_HTML_GZ,
        "text/html; charset=utf-8",
        assets::DASHBOARD_HTML_ETAG,
        "no-cache",
    )
}

async fn asset_monarr_ui_css(headers: HeaderMap) -> Response {
    assets::serve_precompressed_asset(
        &headers,
        assets::MONARR_UI_CSS_GZ,
        "text/css; charset=utf-8",
        assets::MONARR_UI_CSS_ETAG,
        "public, max-age=31536000, immutable",
    )
}

async fn asset_monarr_ui_js(headers: HeaderMap) -> Response {
    assets::serve_precompressed_asset(
        &headers,
        assets::MONARR_UI_JS_GZ,
        "application/javascript; charset=utf-8",
        assets::MONARR_UI_JS_ETAG,
        "public, max-age=31536000, immutable",
    )
}

async fn asset_monarr_ui_wasm(headers: HeaderMap) -> Response {
    assets::serve_precompressed_asset(
        &headers,
        assets::MONARR_UI_WASM_GZ,
        "application/wasm",
        assets::MONARR_UI_WASM_ETAG,
        "public, max-age=31536000, immutable",
    )
}

async fn asset_monarr_boot_js(headers: HeaderMap) -> Response {
    assets::serve_precompressed_asset(
        &headers,
        assets::MONARR_BOOT_JS_GZ,
        "application/javascript; charset=utf-8",
        assets::MONARR_BOOT_JS_ETAG,
        "public, max-age=31536000, immutable",
    )
}

pub(crate) fn json_err(status: StatusCode, msg: impl Into<String>) -> Response {
    let msg = msg.into();
    let lower = msg.to_ascii_lowercase();
    let is_module_disabled = status == StatusCode::SERVICE_UNAVAILABLE
        && (lower.contains("disabled or unavailable")
            || lower.contains("is disabled")
            || lower.contains("not compiled")
            || lower.contains("module unavailable"));
    let mut resp = (status, Json(json!({ "error": msg }))).into_response();
    if is_module_disabled {
        resp.headers_mut().insert(
            header::HeaderName::from_static("x-monarr-module-unavailable"),
            HeaderValue::from_static("1"),
        );
        let state = if lower.contains("not compiled") {
            "not_compiled"
        } else {
            "disabled"
        };
        resp.headers_mut().insert(
            header::HeaderName::from_static("x-monarr-module-state"),
            HeaderValue::from_static(state),
        );
    }
    resp
}

async fn api_status(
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

async fn api_cutover_readiness(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.cutover_readiness().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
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
    Extension(cache): Extension<Arc<WebReadCache>>,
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
        Ok(desc) => {
            cache.invalidate_all().await;
            Json(desc).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_config_get(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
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

fn validate_config_patch_urls(patch: &Value) -> std::result::Result<(), String> {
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

async fn api_config_patch(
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

async fn api_indexers_list(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.list_indexers().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_indexers_presets(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.indexer_presets().await)
}

async fn api_indexers_upsert(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return json_err(StatusCode::BAD_REQUEST, format!("invalid json body: {e}")),
    };
    json_control_result(st.control.upsert_native_indexer(payload).await)
}

async fn api_indexers_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.delete_native_indexer(&id).await)
}

async fn api_indexers_sync(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.sync_indexers().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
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
        Err(e)
            if matches!(e, MonarrError::NotFound(_) | MonarrError::Policy(_))
                || e.is_module_unavailable() =>
        {
            monarr_err_response(&e)
        }
        Err(e) => Json(json!({ "ok": false, "error": e.to_string() })).into_response(),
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
        Ok(mut v) => {
            cache_and_redact_search_urls(&mut v);
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfers_list(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(p): Query<TransfersParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let q_needle =
        p.q.as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
    let cat_needle = p
        .category
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let tag_needle = p
        .tag
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let state_needle = p
        .state
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let instance_needle = p
        .instance_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let has_filters = q_needle.is_some()
        || cat_needle.is_some()
        || tag_needle.is_some()
        || state_needle.is_some()
        || instance_needle.is_some();
    let has_paging = p.offset.is_some() || p.limit.is_some();

    if !has_filters && !has_paging {
        return match cache.get_transfers_full_json(&st).await {
            Ok(bytes) => bytes_json_response((*bytes).clone()),
            Err(e) => monarr_err_response(&e),
        };
    }

    let list = match cache.get_transfers(&st).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };

    let matched: Vec<&TransferInfo> = list
        .iter()
        .filter(|t| {
            if let Some(ref q) = q_needle {
                let name_match = t.name.to_ascii_lowercase().contains(q);
                let hash_match = t.info_hash.to_ascii_lowercase().contains(q);
                let tracker_match = t
                    .tracker_domain
                    .as_deref()
                    .is_some_and(|d| d.to_ascii_lowercase().contains(q));
                if !(name_match || hash_match || tracker_match) {
                    return false;
                }
            }
            if let Some(ref cat) = cat_needle {
                if t.category
                    .as_deref()
                    .is_none_or(|c| c.to_ascii_lowercase() != *cat)
                {
                    return false;
                }
            }
            if let Some(ref tag) = tag_needle {
                if !t.tags.iter().any(|tg| tg.to_ascii_lowercase() == *tag) {
                    return false;
                }
            }
            if let Some(ref st_f) = state_needle {
                if transfer_state_str(t.state) != st_f {
                    return false;
                }
            }
            if let Some(ref inst_f) = instance_needle {
                if t.instance_id.to_ascii_lowercase() != *inst_f {
                    return false;
                }
            }
            true
        })
        .collect();

    let total = matched.len();
    let clamped_limit = p.limit.map(|lim| lim.clamp(1, 500));
    #[derive(Serialize)]
    struct TransfersSlicePayload<'a> {
        transfers: Vec<&'a TransferInfo>,
        total: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        offset: Option<usize>,
        #[serde(skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    }

    if has_paging {
        let offset = p.offset.unwrap_or(0);
        let iter = matched.into_iter().skip(offset);
        let paged: Vec<&TransferInfo> = match clamped_limit {
            Some(lim) => iter.take(lim).collect(),
            None => iter.collect(),
        };
        Json(TransfersSlicePayload {
            transfers: paged,
            total,
            offset: Some(offset),
            limit: clamped_limit,
        })
        .into_response()
    } else {
        Json(TransfersSlicePayload {
            transfers: matched,
            total,
            offset: None,
            limit: None,
        })
        .into_response()
    }
}

async fn api_transfer_add(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<AddTransferBody>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let source = if let Some(b64) = body.torrent_base64 {
        match base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64.trim()) {
            Ok(bytes) => TransferSource::TorrentBytes(bytes),
            Err(e) => {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    format!("invalid 'torrent_base64': {e}"),
                );
            }
        }
    } else if let Some(b64) = body.nzb_base64 {
        match base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64.trim()) {
            Ok(bytes) => TransferSource::NzbBytes(bytes),
            Err(e) => {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    format!("invalid 'nzb_base64': {e}"),
                );
            }
        }
    } else if let Some(magnet) = body.magnet {
        TransferSource::Magnet(magnet)
    } else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing 'magnet', 'torrent_base64', or 'nzb_base64'",
        );
    };

    let parse_opt_path = |raw: Option<String>,
                          field: &str|
     -> std::result::Result<Option<std::path::PathBuf>, Response> {
        let Some(val) = raw else { return Ok(None) };
        if val.contains('\0') {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                format!("'{field}' contains forbidden NUL byte"),
            ));
        }
        let trimmed = val.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        if trimmed.chars().any(|c| c.is_control()) {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                format!("'{field}' contains forbidden control characters"),
            ));
        }
        if std::path::Path::new(trimmed)
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                format!("'{field}' cannot contain '..' traversal segments"),
            ));
        }
        Ok(Some(std::path::PathBuf::from(trimmed)))
    };

    let save_path = match parse_opt_path(body.save_path, "save_path") {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let download_path = match parse_opt_path(body.download_path, "download_path") {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let content_layout = match body.content_layout.as_deref().map(str::trim) {
        Some(raw) if !raw.is_empty() => match monarr_core::TransferContentLayout::parse(raw) {
            Some(cl) => Some(cl),
            None => {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    format!(
                        "invalid 'content_layout' '{raw}'; expected Original, Subfolder, or NoSubfolder"
                    ),
                );
            }
        },
        _ => None,
    };
    let tags = match body.tags {
        Some(Value::Array(arr)) => arr
            .into_iter()
            .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
            .filter(|s| !s.is_empty())
            .collect(),
        Some(Value::String(s)) => s
            .split(',')
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect(),
        Some(Value::Null) | None => vec!["web".into()],
        Some(_) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "'tags' must be an array of strings or comma-separated string",
            );
        }
    };
    let clean_opt =
        |opt: Option<String>| opt.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let share_limits_mode = match clean_opt(body.share_limits_mode) {
        Some(m) if monarr_core::is_valid_share_limits_mode(&m) => Some(m),
        Some(m) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!(
                    "invalid 'share_limits_mode' '{m}'; expected Default, MatchAny, or MatchAll"
                ),
            );
        }
        None => None,
    };
    let share_limit_action = match clean_opt(body.share_limit_action) {
        Some(a) if monarr_core::is_valid_share_limit_action(&a) => Some(a),
        Some(a) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!(
                    "invalid 'share_limit_action' '{a}'; expected Default, Stop, Remove, RemoveWithContent, or EnableSuperSeeding"
                ),
            );
        }
        None => None,
    };
    let add_opts = monarr_core::QbitAddOptions {
        share_limits_mode,
        forced: body.forced,
        downloader: clean_opt(body.downloader),
    };
    let req = AddTransferRequest {
        source,
        save_path,
        category: clean_opt(body.category),
        tags,
        paused: body.paused.unwrap_or(false),
        skip_hash_check: body.skip_hash_check.unwrap_or(false),
        preferred_backend: body.preferred_backend,
        tracker_hint: clean_opt(body.tracker_hint),
        auto_tmm: body.auto_tmm,
        content_layout,
        preferred_backend_name: clean_opt(body.preferred_backend_name),
        initial_file_priorities: body.initial_file_priorities,
        ratio_limit: body.ratio_limit,
        seeding_time_limit_mins: body.seeding_time_limit_mins,
        download_path,
        use_download_path: body.use_download_path,
        stop_condition: clean_opt(body.stop_condition),
        sequential_download: body.sequential_download,
        first_last_piece_prio: body.first_last_piece_prio,
        inactive_seeding_time_limit_mins: body.inactive_seeding_time_limit_mins,
        share_limit_action,
        dl_limit_bps: body.dl_limit_bps,
        up_limit_bps: body.up_limit_bps,
        rename: clean_opt(body.rename),
        add_to_top_of_queue: body.add_to_top_of_queue,
        instance_id: clean_opt(body.instance_id),
    };
    let add_res = if add_opts != monarr_core::QbitAddOptions::default() {
        st.control.add_transfer_with_options(req, add_opts).await
    } else {
        st.control.add_transfer(req).await
    };
    match add_res {
        Ok(info) => {
            cache.invalidate_transfers().await;
            (StatusCode::CREATED, Json(info)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfer_control(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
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
        Ok(()) => {
            cache.invalidate_transfers().await;
            Json(json!({ "ok": true })).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfer_inspect(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(hash): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if hash.starts_with("bt-") {
        return transfer_ops::native_bt_gone_response();
    }
    match st.control.inspect_transfer(&hash).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfer_tune(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(hash): AxumPath<String>,
    Json(patch): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.tune_transfer(&hash, patch).await {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfer_location(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(hash): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(path) = body
        .get("location")
        .or_else(|| body.get("path"))
        .and_then(|v| v.as_str())
    else {
        return json_err(StatusCode::BAD_REQUEST, "missing 'location'");
    };
    match st.control.set_transfer_location(&hash, path).await {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfer_file_priority(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(hash): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let file_ids: Vec<usize> = body
        .get("file_ids")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let Some(prio) = body
        .get("priority")
        .and_then(|v| v.as_u64())
        .and_then(|n| u8::try_from(n).ok())
    else {
        return json_err(StatusCode::BAD_REQUEST, "missing or invalid 'priority'");
    };
    match st
        .control
        .set_transfer_file_priority(&hash, file_ids, prio)
        .await
    {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfer_bindings(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(hash): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.bind_transfer_files(&hash, body).await {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_library_node_priority(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath((id, node_id)): AxumPath<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(prio) = body
        .get("priority")
        .and_then(monarr_core::TransferFilePriority::from_json_value)
    else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing or invalid 'priority' (expected 0/1/6/7 or skip/normal/high/maximal)",
        );
    };
    match st
        .control
        .set_library_node_priority(&id, &node_id, prio.as_u8())
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfer_trackers(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(hash): AxumPath<String>,
    Json(mut body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(obj) = body.as_object_mut() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "tracker edit payload must be a JSON object",
        );
    };
    let validate_tier = |val: &Value, field: &str| -> std::result::Result<Option<i32>, Response> {
        if val.is_null() {
            return Ok(None);
        }
        let Some(raw) = val.as_i64() else {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                format!("'{field}' must be a non-negative integer"),
            ));
        };
        if raw < 0 || raw > i64::from(i32::MAX) {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                format!("'{field}' must be between 0 and {}", i32::MAX),
            ));
        }
        Ok(Some(raw as i32))
    };
    let top_tier = match obj.get("tier") {
        Some(v) => match validate_tier(v, "tier") {
            Ok(t) => t,
            Err(resp) => return resp,
        },
        None => None,
    };
    if let Some(replace_obj) = obj.get_mut("replace").and_then(Value::as_object_mut) {
        if let Some(v) = replace_obj.get("tier") {
            if let Err(resp) = validate_tier(v, "replace.tier") {
                return resp;
            }
        } else if let Some(t) = top_tier {
            replace_obj.insert("tier".to_string(), json!(t));
        }
    }
    match st.control.edit_transfer_trackers(&hash, body).await {
        Ok(mut v) => {
            cache.invalidate_transfers().await;
            monarr_core::secret::redact_json_secrets(&mut v);
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfer_ban_peers(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let peers: Vec<String> = body
        .get("peers")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    match st.control.ban_transfer_peers(peers).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

fn is_router_no_limits_backend_err(e: &MonarrError) -> bool {
    matches!(
        e,
        MonarrError::Transfer { backend, message }
            if backend == "router"
                && message.contains("no transfer backend supports global speed limits")
    )
}

async fn api_transfer_limits_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<transfer_ops::InstanceQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let instance_id = q
        .instance_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match st
        .control
        .transfer_global_limits_for_instance(instance_id, None)
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) if instance_id.is_none() && is_router_no_limits_backend_err(&e) => {
            // Only degrade cleanly to 200 {supported: false} when no limits-capable
            // backend (qBittorrent) is registered (e.g. fresh zero-client install or
            // Usenet-only setup). Preserve 502 when a configured qBit backend is down.
            let no_limits_backend_configured = st
                .control
                .transfer_routing_status()
                .await
                .ok()
                .and_then(|v| {
                    v.get("registered_backends")
                        .and_then(Value::as_array)
                        .cloned()
                })
                .is_some_and(|backends| {
                    !backends.iter().any(|b| {
                        b.as_str()
                            .is_some_and(|s| s.eq_ignore_ascii_case("qbittorrent"))
                    })
                });
            if no_limits_backend_configured {
                Json(json!({
                    "supported": false,
                    "instance_id": "",
                    "download_limit_bps": 0,
                    "upload_limit_bps": 0,
                    "alt_speed_enabled": false,
                    "current_dl_rate_bps": 0,
                    "current_ul_rate_bps": 0,
                }))
                .into_response()
            } else {
                monarr_err_response(&e)
            }
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfer_limits_set(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<transfer_ops::InstanceQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let instance_id = q
        .instance_id
        .as_deref()
        .or_else(|| body.get("instance_id").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    match st
        .control
        .transfer_global_limits_for_instance(instance_id.as_deref(), Some(body))
        .await
    {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfer_routing_get(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.transfer_routing_status().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfer_diagnose(
    State(st): State<WebAppState>,
    AxumPath(hash): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.diagnose_transfer(&hash).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_metrics(
    State(st): State<WebAppState>,
    Extension(read_cache): Extension<Arc<WebReadCache>>,
    Extension(web_tel): Extension<Arc<WebTelemetryState>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let transfers = read_cache.get_transfers(&st).await.ok();
    let body = render_openmetrics(transfers.as_deref().map(|v| v.as_slice()), &web_tel);
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
        )],
        body,
    )
        .into_response()
}

fn render_openmetrics(transfers: Option<&[TransferInfo]>, web_tel: &WebTelemetryState) -> String {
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

    let mut state_counts = [0u64; 8];
    let mut dl_rate_sum = 0u64;
    let mut ul_rate_sum = 0u64;
    if let Some(list) = transfers {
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

    let _ = writeln!(out, "# EOF");
    out
}

async fn api_transfer_routing_set(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.update_transfer_route(body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfer_migrate(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.migrate_transfers(body).await {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

fn parse_optional_json_body(body: &axum::body::Bytes) -> std::result::Result<Value, Response> {
    if body.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice::<Value>(body)
        .map_err(|e| json_err(StatusCode::BAD_REQUEST, format!("invalid JSON body: {e}")))
}

/// Canonical 6-state availability classification for UI badges & filtering,
/// delegated to `monarr_core::classify_movie_availability_state`.
fn classify_movie_availability(
    item: &CatalogItem,
    now: chrono::DateTime<chrono::Utc>,
) -> (&'static str, Option<String>) {
    monarr_core::classify_movie_availability_state(item, now)
}

async fn api_library_list(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(p): Query<LibraryParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let kind = match parse_optional_media_kind(p.kind.as_deref()) {
        Ok(k) => k,
        Err(resp) => return resp,
    };
    if let Some(k) = kind {
        let required = match k {
            MediaKind::Movie => ModuleId::MediaMovies,
            MediaKind::Subtitle => ModuleId::MediaSubtitles,
            MediaKind::ChannelFeed => ModuleId::MediaFeeds,
            MediaKind::LiveChannel => ModuleId::LiveTv,
            _ => ModuleId::MediaTv,
        };
        if let Err(e) = st.control.require_module_enabled(required).await {
            return monarr_err_response(&e);
        }
    }
    let q_needle =
        p.q.as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
    let avail_filter = p
        .availability
        .as_deref()
        .or(p.status.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let has_paging = p.offset.is_some() || p.limit.is_some();

    if kind.is_none() && q_needle.is_none() && avail_filter.is_none() && !has_paging {
        return match cache.get_library_full_json(&st).await {
            Ok(bytes) => bytes_json_response((*bytes).clone()),
            Err(e) => monarr_err_response(&e),
        };
    }

    let items = match cache.get_library_all(&st).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let now = chrono::Utc::now();
    let matched: Vec<&CatalogItem> = items
        .iter()
        .filter(|item| kind.is_none_or(|k| item.kind == k))
        .filter(|item| {
            let Some(ref q) = q_needle else {
                return true;
            };
            let title_match = item.title.to_ascii_lowercase().contains(q);
            let ext_match = item
                .external_id
                .as_deref()
                .is_some_and(|e| e.to_ascii_lowercase().contains(q));
            let path_match = item
                .root_path
                .to_string_lossy()
                .to_ascii_lowercase()
                .contains(q);
            title_match || ext_match || path_match
        })
        .filter(|item| {
            let Some(ref af) = avail_filter else {
                return true;
            };
            let (avail_state, _) = classify_movie_availability(item, now);
            match af.as_str() {
                "on_disk" | "available" => avail_state == "on_disk",
                "missing_released" | "wanted" => avail_state == "missing_released",
                "unreleased" => matches!(avail_state, "in_cinemas" | "upcoming" | "tba"),
                "in_cinemas" => avail_state == "in_cinemas",
                "upcoming" => avail_state == "upcoming",
                "tba" => avail_state == "tba",
                "unmonitored" => avail_state == "unmonitored",
                other => item.status.eq_ignore_ascii_case(other),
            }
        })
        .collect();

    let total = matched.len();
    let art_enrich = st
        .control
        .library_artwork_enrichment()
        .await
        .unwrap_or_else(|_| json!({ "artwork_mode": "off", "items": {} }));
    let clamped_limit = p.limit.map(|lim| lim.clamp(1, 500));
    if has_paging {
        let offset = p.offset.unwrap_or(0);
        let iter = matched.into_iter().skip(offset);
        let paged_items: Vec<&CatalogItem> = match clamped_limit {
            Some(lim) => iter.take(lim).collect(),
            None => iter.collect(),
        };
        let enriched: Vec<Value> = paged_items
            .into_iter()
            .map(|item| {
                let mut val = enrich_library_item_value(item, now);
                apply_plex_enrichment_to_value(&mut val, &item.id, &art_enrich);
                val
            })
            .collect();
        let mut payload = json!({
            "items": enriched,
            "total": total,
            "offset": offset,
        });
        if let Some(lim) = clamped_limit {
            payload["limit"] = json!(lim);
        }
        Json(payload).into_response()
    } else {
        let enriched: Vec<Value> = matched
            .into_iter()
            .map(|item| {
                let mut val = enrich_library_item_value(item, now);
                apply_plex_enrichment_to_value(&mut val, &item.id, &art_enrich);
                val
            })
            .collect();
        Json(json!({
            "items": enriched,
            "total": total,
        }))
        .into_response()
    }
}

async fn api_library_add(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.add_library_item(body).await {
        Ok(item) => {
            cache.invalidate_library_and_wanted().await;
            let mut val = serde_json::to_value(&item).unwrap_or(Value::Null);
            sanitize_unsigned_artwork_urls(&mut val);
            (StatusCode::CREATED, Json(val)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_library_discover(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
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
    match st.control.discover_library(payload).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_arr_discover(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.discover_local_arr().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_arr_port(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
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
    match st.control.port_local_arr(payload).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transition_status(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.transition_status().await)
}

async fn api_transition_discover(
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
    json_control_result(st.control.transition_discover(payload).await)
}

async fn api_transition_secrets(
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
    json_control_result(st.control.transition_submit_secrets(payload).await)
}

async fn api_transition_shadow(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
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
    match st.control.transition_shadow_sync(payload).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transition_parity(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.transition_parity().await)
}

async fn api_transition_cutover(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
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
    match st.control.transition_cutover(payload).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transition_rollback(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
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
    match st.control.transition_rollback(payload).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transition_artifacts(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.transition_artifacts().await)
}

fn json_control_result(res: Result<Value>) -> Response {
    match res {
        Ok(mut v) => {
            sanitize_unsigned_artwork_urls(&mut v);
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

fn parse_optional_media_kind(
    kind: Option<&str>,
) -> std::result::Result<Option<MediaKind>, Response> {
    match kind.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => MediaKind::parse(s)
            .map(Some)
            .ok_or_else(|| json_err(StatusCode::BAD_REQUEST, format!("unknown media kind '{s}'"))),
        None => Ok(None),
    }
}

async fn api_calendar(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<CalendarParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match cache
        .get_calendar_json(
            &st,
            q.start.as_deref(),
            q.end.as_deref(),
            q.include_unmonitored.unwrap_or(false),
            q.horizon_overlay.as_deref(),
        )
        .await
    {
        Ok(bytes) => bytes_json_response((*bytes).clone()),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_scoring_explain(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    q_res: std::result::Result<Query<ExplainParams>, axum::extract::rejection::QueryRejection>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Query(p) = match q_res {
        Ok(q) => q,
        Err(_) => return json_err(StatusCode::BAD_REQUEST, "invalid query parameters"),
    };
    let Some(title) = p.title.as_deref() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing required query parameter 'title'",
        );
    };
    let ep_parsed = parse_episode_title(title);
    let mv_parsed = parse_movie_title(title);
    if let Ok(mut v) = st
        .control
        .interactive_search(
            p.item_id.as_deref().unwrap_or("__explain__"),
            json!({
                "__explain_only": true,
                "title": title,
                "profile": p.profile,
                "kind": p.kind,
                "size_bytes": p.size_bytes.unwrap_or(0),
            }),
        )
        .await
    {
        if v.get("total_score").is_some()
            || v.get("explanation").is_some()
            || v.get("decision").is_some()
            || v.get("canonical").and_then(Value::as_bool) == Some(true)
        {
            if let Some(obj) = v.as_object_mut() {
                obj.entry("sonarr_parse".to_string())
                    .or_insert_with(|| serde_json::to_value(&ep_parsed).unwrap_or_default());
                obj.entry("radarr_parse".to_string())
                    .or_insert_with(|| serde_json::to_value(&mv_parsed).unwrap_or_default());
            }
            return Json(v).into_response();
        }
    }

    let kind = p.kind.as_deref().and_then(MediaKind::parse).unwrap_or({
        if !ep_parsed.season_numbers.is_empty()
            || !ep_parsed.episode_numbers.is_empty()
            || !ep_parsed.absolute_episode_numbers.is_empty()
        {
            MediaKind::Tv
        } else {
            MediaKind::Movie
        }
    });
    let profile_ident = p.profile.as_deref().unwrap_or("default");
    let (qps_res, cfs_res, qds_res, rps_res, dps_res) = tokio::join!(
        st.control.quality_profiles_list(Some(kind)),
        st.control.custom_formats_list(Some(kind)),
        st.control.quality_definitions_list(Some(kind)),
        st.control.release_profiles_list(Some(kind)),
        st.control.delay_profiles_list(Some(kind)),
    );

    let mut profile = qps_res
        .ok()
        .and_then(|v| v.as_array().cloned())
        .and_then(|arr| {
            let needle = profile_ident.trim().to_ascii_lowercase();
            let chosen = arr
                .iter()
                .find(|row| {
                    let rid = row.get("id").and_then(Value::as_str).unwrap_or("");
                    let rname = row.get("name").and_then(Value::as_str).unwrap_or("");
                    rid.eq_ignore_ascii_case(&needle) || rname.eq_ignore_ascii_case(&needle)
                })
                .or_else(|| arr.first())?;
            let raw_id = chosen
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or(profile_ident);
            let name = chosen
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(profile_ident);
            let inner = chosen.get("profile_json").unwrap_or(chosen);
            monarr_scoring::ArrQualityProfile::from_canonical_or_legacy_json(
                inner, raw_id, name, kind,
            )
            .ok()
        })
        .unwrap_or_else(|| monarr_scoring::ArrQualityProfile::preset(profile_ident, kind));

    let q_defs: Vec<monarr_scoring::QualityDefinition> = qds_res
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|row| serde_json::from_value(row).ok())
        .collect();
    if !q_defs.is_empty() {
        profile.apply_quality_definitions(&q_defs);
    }

    let custom_formats: Vec<monarr_scoring::CustomFormat> = cfs_res
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|row| {
            monarr_scoring::CustomFormat::from_canonical_or_arr_json(row, kind)
                .ok()
                .map(|ccf| ccf.format)
        })
        .collect();

    let release_profiles: Vec<monarr_scoring::ReleaseProfile> = rps_res
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|row| {
            let inner = row.get("profile_json").cloned().unwrap_or(row);
            serde_json::from_value(inner).ok()
        })
        .collect();

    let delay_profile: monarr_scoring::DelayProfile = dps_res
        .ok()
        .and_then(|v| v.as_array().and_then(|a| a.first()).cloned())
        .and_then(|row| {
            let inner = row.get("profile_json").cloned().unwrap_or(row);
            serde_json::from_value(inner).ok()
        })
        .unwrap_or_default();

    let domain = if kind == MediaKind::Movie {
        monarr_scoring::DomainDecisionContext::Movie {
            parsed: &mv_parsed,
            runtime_mins: 120,
            movie_is_available: true,
            availability_label: "released",
            allow_hardcoded_subs: false,
            whitelisted_hardcoded_subs: Vec::new(),
            original_language: None,
        }
    } else {
        monarr_scoring::DomainDecisionContext::Tv {
            parsed: &ep_parsed,
            is_anime: false,
            episode_runtimes_mins: vec![45],
            episode_air_dates: Vec::new(),
            allow_multi_season: true,
            allow_split_episode: true,
            season_pack_only: false,
            original_language: None,
        }
    };

    let eval_input = monarr_scoring::DecisionEvaluationInput {
        release_title: title.to_string(),
        protocol: "torrent".to_string(),
        size_bytes: p.size_bytes.unwrap_or(0),
        seeders: Some(10),
        peers: Some(10),
        min_seeders: 1,
        age_minutes: 0.0,
        indexer_id: "explain".to_string(),
        indexer_priority: 25,
        indexer_flags: monarr_scoring::IndexerFlags::default(),
        blocklisted: false,
        user_invoked_search: true,
        proper_preference: monarr_scoring::ProperDownloadTypes::PreferAndUpgrade,
        profile: &profile,
        custom_formats: &custom_formats,
        delay_profile: &delay_profile,
        release_profiles: &release_profiles,
        item_tags: &[],
        existing_disk: Vec::new(),
        existing_queue: Vec::new(),
        domain,
    };
    let decision = monarr_scoring::evaluate_download_decision(&eval_input);
    let explanation =
        monarr_scoring::score_explanation_from_decision_with_profile(&decision, &profile, title);
    let mut base = serde_json::to_value(&explanation).unwrap_or_default();
    if let Some(obj) = base.as_object_mut() {
        obj.insert(
            "sonarr_parse".into(),
            serde_json::to_value(&ep_parsed).unwrap_or_default(),
        );
        obj.insert(
            "radarr_parse".into(),
            serde_json::to_value(&mv_parsed).unwrap_or_default(),
        );
        obj.insert(
            "decision".into(),
            serde_json::to_value(&decision).unwrap_or_default(),
        );
        obj.insert("canonical".into(), json!(true));
    }
    Json(base).into_response()
}

async fn api_tv_detail(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.tv_series_detail(&id).await)
}

async fn api_tv_monitor(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<TvMonitorBody>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st
        .control
        .tv_apply_monitoring(&id, &body.monitor_type)
        .await;
    if res.is_ok() {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

async fn api_library_node_monitor(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath((id, node_id)): AxumPath<(String, String)>,
    Json(body): Json<NodeMonitorBody>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st
        .control
        .library_node_monitor(&id, &node_id, body.monitored)
        .await;
    if res.is_ok() {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

async fn api_movie_detail(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.movie_detail(&id).await)
}

async fn api_movie_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(obj) = body.as_object() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "movie update body must be a JSON object",
        );
    };
    let mut patch = serde_json::Map::new();
    let monitored = obj.get("monitored").and_then(Value::as_bool);
    if let Some(m) = monitored {
        patch.insert("monitored".to_string(), json!(m));
    }
    if let Some(qp_str) = obj
        .get("quality_profile")
        .or_else(|| obj.get("qualityProfile"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        patch.insert("quality_profile".to_string(), json!(qp_str));
    }
    let qp_id_val = obj
        .get("quality_profile_id")
        .or_else(|| obj.get("qualityProfileId"))
        .filter(|v| !v.is_null())
        .cloned();
    let qp_i64 = qp_id_val.as_ref().and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
    });
    if let Some(qp_val) = qp_id_val {
        patch.insert("quality_profile_id".to_string(), qp_val);
    }
    for (snake, camel, alt) in [
        ("minimum_availability", "minimumAvailability", None),
        ("availability_delay_days", "availabilityDelayDays", None),
        ("root_path", "rootPath", Some("path")),
        ("move_files", "moveFiles", None),
        ("allow_hardcoded_subs", "allowHardcodedSubs", None),
        (
            "whitelisted_hardcoded_subs",
            "whitelistedHardcodedSubs",
            None,
        ),
        ("edition", "edition", None),
        ("release_group", "releaseGroup", None),
        ("certification", "certification", None),
        ("runtime_mins", "runtimeMins", None),
        ("in_cinemas", "inCinemas", None),
        ("digital_release", "digitalRelease", None),
        ("physical_release", "physicalRelease", None),
        ("collection_tmdb_id", "collectionTmdbId", None),
    ] {
        if let Some(v) = obj
            .get(snake)
            .or_else(|| obj.get(camel))
            .or_else(|| alt.and_then(|k| obj.get(k)))
            .filter(|v| !v.is_null())
        {
            patch.insert(snake.to_string(), v.clone());
        }
    }
    if let Some(tags_arr) = obj.get("tags").and_then(Value::as_array) {
        let tags: Vec<String> = tags_arr
            .iter()
            .filter_map(|v| {
                v.as_str()
                    .map(ToOwned::to_owned)
                    .or_else(|| v.as_u64().map(|n| n.to_string()))
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
            .collect();
        patch.insert("tags".to_string(), json!(tags));
    }
    if patch.is_empty() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "at least one movie update field is required",
        );
    }
    let res = match st
        .control
        .movie_update_patch(&id, Value::Object(patch))
        .await
    {
        Err(e) if e.is_module_unavailable() => {
            st.control.movie_update(&id, monitored, qp_i64).await
        }
        other => other,
    };
    if res.is_ok() {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

async fn api_movies_collections(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.movie_collections_list().await)
}

async fn api_movies_rss_sync(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<TvRssSyncQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st.control.movie_rss_sync(q.dry_run).await;
    if res.is_ok() && q.dry_run != Some(true) {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

async fn api_movies_refresh_metadata(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<TvRefreshQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st
        .control
        .movie_refresh_metadata(q.item_id.as_deref())
        .await;
    if res.is_ok() {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

async fn api_movies_collection_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let monitored = body
        .get("monitored")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let res = match st.control.update_movie_collection(&id, body).await {
        Err(e) if e.is_module_unavailable() => {
            st.control.movie_collection_update(&id, monitored).await
        }
        other => other,
    };
    if res.is_ok() {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

async fn api_movies_collection_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st.control.movie_collection_delete(&id).await;
    if res.is_ok() {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

async fn api_movies_exclusions_list(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.movie_exclusions_list().await)
}

async fn api_movies_exclusion_add(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.movie_exclusion_add(body).await)
}

async fn api_movies_exclusion_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.movie_exclusion_delete(&id).await)
}

#[derive(Debug, Default, Deserialize)]
struct NativeManualImportQuery {
    folder: Option<String>,
    kind: Option<String>,
}

async fn api_manual_import_preview(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    q_res: std::result::Result<
        Query<NativeManualImportQuery>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Query(q) = match q_res {
        Ok(q) => q,
        Err(_) => return json_err(StatusCode::BAD_REQUEST, "invalid query parameters"),
    };
    let Some(folder) = q.folder.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing required query parameter 'folder'",
        );
    };
    let kind = match parse_optional_media_kind(q.kind.as_deref()) {
        Ok(k) => k,
        Err(resp) => return resp,
    };
    json_control_result(st.control.manual_import_preview(folder, kind).await)
}

async fn api_manual_import_execute(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st.control.manual_import_execute(body).await;
    if res.is_ok() {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

async fn api_library_interactive_search(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let req = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    json_control_result(st.control.interactive_search(&id, req).await)
}

async fn serve_wanted_cached<FCached, FutCached, FDirect, FutDirect>(
    cache: &WebReadCache,
    full_key: &str,
    cacheable: bool,
    params: &WantedParams,
    fetch_cached: FCached,
    fetch_direct: FDirect,
) -> Response
where
    FCached: FnOnce() -> FutCached,
    FutCached: std::future::Future<Output = Result<Arc<Value>>>,
    FDirect: FnOnce() -> FutDirect,
    FutDirect: std::future::Future<Output = Result<Value>>,
{
    let q_str = params
        .q
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let has_paging = params.offset.is_some() || params.limit.is_some() || q_str.is_some();
    if !has_paging {
        return match cache
            .get_wanted_full_json(full_key, cacheable, fetch_direct)
            .await
        {
            Ok(bytes) => bytes_json_response((*bytes).clone()),
            Err(e) => monarr_err_response(&e),
        };
    }
    match fetch_cached().await {
        Ok(val) => paginate_wanted_value(&val, params, q_str.as_deref()),
        Err(e) => monarr_err_response(&e),
    }
}

fn paginate_wanted_value(val: &Value, params: &WantedParams, q_str: Option<&str>) -> Response {
    let Some(items) = val.get("items").and_then(Value::as_array) else {
        return Json(val).into_response();
    };
    let filtered: Vec<&Value> = items
        .iter()
        .filter(|item| {
            let Some(q) = q_str else {
                return true;
            };
            [
                "title",
                "series_title",
                "episode_title",
                "quality_profile",
                "current_quality",
                "availability_state",
                "availability_label",
            ]
            .iter()
            .any(|field| {
                item.get(*field)
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.to_ascii_lowercase().contains(q))
            })
        })
        .collect();
    let total = filtered.len();
    let offset = params.offset.unwrap_or(0).min(total);
    let limit = params.limit.unwrap_or(50).clamp(1, 500);
    let page: Vec<Value> = filtered
        .into_iter()
        .skip(offset)
        .take(limit)
        .cloned()
        .collect();
    let mut out = json!({
        "total": total,
        "count": page.len(),
        "offset": offset,
        "limit": limit,
        "items": page,
    });
    if let Some(sc) = val.get("stage_counts") {
        if let Some(obj) = out.as_object_mut() {
            obj.insert("stage_counts".into(), sc.clone());
        }
    }
    Json(out).into_response()
}

async fn api_wanted_missing(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<WantedParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let kind = match parse_optional_media_kind(q.kind.as_deref()) {
        Ok(k) => k,
        Err(resp) => return resp,
    };
    let full_key = format!("missing:{}", media_kind_cache_key(kind));
    serve_wanted_cached(
        &cache,
        &full_key,
        true,
        &q,
        || cache.get_wanted_missing(&st, kind),
        || st.control.wanted_missing(kind),
    )
    .await
}

async fn api_wanted_unreleased(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<WantedParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let kind = match parse_optional_media_kind(q.kind.as_deref()) {
        Ok(k) => k,
        Err(resp) => return resp,
    };
    let cacheable = is_cacheable_unreleased_stage(q.stage.as_deref());
    let full_key = format!(
        "unreleased:{}:{}",
        media_kind_cache_key(kind),
        q.stage.as_deref().unwrap_or("").trim()
    );
    serve_wanted_cached(
        &cache,
        &full_key,
        cacheable,
        &q,
        || cache.get_wanted_unreleased(&st, kind, q.stage.as_deref()),
        || st.control.wanted_unreleased(kind, q.stage.as_deref()),
    )
    .await
}

async fn api_wanted_cutoff(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<WantedParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let kind = match parse_optional_media_kind(q.kind.as_deref()) {
        Ok(k) => k,
        Err(resp) => return resp,
    };
    let full_key = format!("cutoff:{}", media_kind_cache_key(kind));
    serve_wanted_cached(
        &cache,
        &full_key,
        true,
        &q,
        || cache.get_wanted_cutoff(&st, kind),
        || st.control.wanted_cutoff(kind),
    )
    .await
}

async fn api_activity_queue(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match cache.get_activity_queue_json(&st).await {
        Ok(bytes) => bytes_json_response((*bytes).clone()),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_activity_history(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<HistoryParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    json_control_result(
        st.control
            .activity_history(q.item_id.as_deref(), limit)
            .await,
    )
}

async fn api_activity_blocklist(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<BlocklistParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.blocklist_list(q.item_id.as_deref()).await)
}

async fn api_activity_blocklist_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.blocklist_remove(&id).await)
}

async fn api_library_rename_preview(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.rename_preview(&id).await)
}

async fn api_library_rename_apply(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let dry_run = if body.is_empty() {
        true
    } else {
        match serde_json::from_slice::<RenameApplyBody>(&body) {
            Ok(b) => b.dry_run.unwrap_or(true),
            Err(e) => return json_err(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")),
        }
    };
    let res = st.control.rename_apply(&id, dry_run).await;
    if res.is_ok() && !dry_run {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

#[derive(Debug, Default, Deserialize)]
struct TvRssSyncQuery {
    dry_run: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
struct TvRefreshQuery {
    item_id: Option<String>,
}

async fn api_tv_rss_sync(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<TvRssSyncQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st.control.tv_rss_sync(q.dry_run).await;
    if res.is_ok() && q.dry_run != Some(true) {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

async fn api_tv_refresh_metadata(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<TvRefreshQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st.control.tv_refresh_metadata(q.item_id.as_deref()).await;
    if res.is_ok() {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

async fn api_profiles_quality_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<KindQueryParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let kind = match parse_optional_media_kind(q.kind.as_deref()) {
        Ok(k) => k,
        Err(resp) => return resp,
    };
    json_control_result(st.control.quality_profiles_list(kind).await)
}

async fn api_profiles_quality_upsert(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.quality_profile_upsert(body).await)
}

async fn api_profiles_quality_definitions_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<KindQueryParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let kind = match parse_optional_media_kind(q.kind.as_deref()) {
        Ok(k) => k,
        Err(resp) => return resp,
    };
    json_control_result(st.control.quality_definitions_list(kind).await)
}

async fn api_profiles_quality_definitions_upsert(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.quality_definition_upsert(body).await)
}

async fn api_profiles_cf_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<KindQueryParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let kind = match parse_optional_media_kind(q.kind.as_deref()) {
        Ok(k) => k,
        Err(resp) => return resp,
    };
    json_control_result(st.control.custom_formats_list(kind).await)
}

async fn api_profiles_cf_upsert(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.custom_format_upsert(body).await)
}

async fn api_profiles_delay_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<KindQueryParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let kind = match parse_optional_media_kind(q.kind.as_deref()) {
        Ok(k) => k,
        Err(resp) => return resp,
    };
    json_control_result(st.control.delay_profiles_list(kind).await)
}

async fn api_profiles_release_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<KindQueryParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let kind = match parse_optional_media_kind(q.kind.as_deref()) {
        Ok(k) => k,
        Err(resp) => return resp,
    };
    json_control_result(st.control.release_profiles_list(kind).await)
}

async fn api_naming_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(kind_str): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(kind) = MediaKind::parse(&kind_str) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("unknown media kind '{kind_str}'"),
        );
    };
    json_control_result(st.control.naming_config_get(kind).await)
}

async fn api_naming_set(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(kind_str): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(kind) = MediaKind::parse(&kind_str) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("unknown media kind '{kind_str}'"),
        );
    };
    json_control_result(st.control.naming_config_set(kind, body).await)
}

async fn api_guardian_audit(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match cache.get_guardian_audit_json(&st).await {
        Ok(bytes) => bytes_json_response((*bytes).clone()),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_guardian_prune(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<PruneBody>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if let Some(ref hashes) = body.info_hashes {
        if hashes.is_empty() || hashes.iter().all(|h| h.trim().is_empty()) {
            return json_err(
                StatusCode::BAD_REQUEST,
                "info_hashes must contain at least one non-empty hash when specified",
            );
        }
    }
    let policy = body.delete_policy.as_deref().map(|s| match s {
        "torrent_only" => DeletePolicy::TorrentOnly,
        "force_delete" => DeletePolicy::ForceDelete,
        _ => DeletePolicy::SafeHardlink,
    });
    let dry_run = body.dry_run.unwrap_or(true);
    match st
        .control
        .guardian_prune_selected(Some(dry_run), policy, body.info_hashes)
        .await
    {
        Ok(v) => {
            if !dry_run {
                cache.invalidate_guardian_and_transfers().await;
            }
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_guardian_history(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<GuardianHistoryParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    json_control_result(st.control.guardian_history(limit).await)
}

async fn api_guardian_btn_account(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.guardian_btn_account().await)
}

async fn api_guardian_btn_sync(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.guardian_btn_sync().await)
}

async fn api_guardian_btn_intel(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.guardian_btn_intel().await)
}

async fn api_crossseed_btn_hashes(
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
    json_control_result(st.control.crossseed_btn_hashes(payload).await)
}

async fn api_secrets_list(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.secrets_list().await)
}

async fn api_secrets_set(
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

async fn api_secrets_delete(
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

async fn api_secrets_test(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(key): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.secrets_test(&key).await)
}

async fn api_secrets_visibility_set(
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

async fn api_secrets_extract_passkey(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.secrets_extract_passkey(payload).await)
}

async fn api_mediaserver_status(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.mediaserver_status().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

#[derive(Debug, Deserialize)]
struct PlexPinCheckQuery {
    apply: Option<bool>,
    server_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ArtworkQuery {
    kind: Option<String>,
    season: Option<i32>,
    source: Option<String>,
    exp: Option<i64>,
    sig: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MetadataLookupQuery {
    kind: Option<String>,
    q: Option<String>,
    year: Option<i32>,
}

#[derive(Debug, Deserialize)]
struct ArtworkCandidatesQuery {
    kind: Option<String>,
}

async fn api_plex_status(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.plex_status().await)
}

async fn api_plex_sessions(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.plex_sessions().await)
}

async fn api_plex_drift(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match cache.get_plex_drift_json(&st).await {
        Ok(bytes) => bytes_json_response((*bytes).clone()),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_plex_sync(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st.control.plex_sync().await;
    if res.is_ok() {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

async fn api_plex_scan(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = body.map(|Json(v)| v).unwrap_or_else(|| json!({}));
    let res = st.control.plex_scan(payload).await;
    if res.is_ok() {
        cache.invalidate_plex_drift().await;
    }
    json_control_result(res)
}

async fn api_plex_test(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.plex_test(body).await)
}

async fn api_plex_auth_pin_create(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.plex_auth_pin_create().await)
}

async fn api_plex_auth_pin_check(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<PlexPinCheckQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(
        st.control
            .plex_auth_pin_check(id, q.apply.unwrap_or(false), q.server_url)
            .await,
    )
}

async fn api_plex_artwork_signed(
    State(st): State<WebAppState>,
    AxumPath(item_id): AxumPath<String>,
    q_res: std::result::Result<Query<ArtworkQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let Query(q) = match q_res {
        Ok(q) => q,
        Err(_) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "missing or invalid 'exp' and 'sig' query parameters",
            )
        }
    };
    let (Some(exp), Some(sig)) = (
        q.exp,
        q.sig.as_deref().map(str::trim).filter(|s| !s.is_empty()),
    ) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing required 'exp' and 'sig' query parameters",
        );
    };
    let kind = q.kind.as_deref().unwrap_or("poster");
    let season = q.season.unwrap_or(-1);
    match st
        .control
        .artwork_signed(&item_id, kind, season, q.source.as_deref(), exp, sig)
        .await
    {
        Ok((bytes, ct)) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, ct),
                (
                    header::HeaderName::from_static("x-content-type-options"),
                    "nosniff".to_string(),
                ),
                (header::CACHE_CONTROL, "private, max-age=86400".to_string()),
            ],
            bytes,
        )
            .into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_metadata_status(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.metadata_status().await)
}

async fn api_metadata_lookup(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    q_res: std::result::Result<
        Query<MetadataLookupQuery>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Query(q) = match q_res {
        Ok(q) => q,
        Err(_) => return json_err(StatusCode::BAD_REQUEST, "invalid query parameters"),
    };
    let Some(query) = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing required query parameter 'q'",
        );
    };
    let kind = q.kind.as_deref().unwrap_or("tv");
    json_control_result(st.control.metadata_lookup(kind, query, q.year).await)
}

async fn api_metadata_refresh(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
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
    let res = st.control.metadata_refresh(payload).await;
    if res.is_ok() {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

async fn api_artwork_candidates(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<ArtworkCandidatesQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let kind = q.kind.as_deref().unwrap_or("poster");
    json_control_result(st.control.artwork_candidates(&id, kind).await)
}

async fn api_artwork_pin(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st.control.artwork_pin(&id, body).await;
    if res.is_ok() {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

async fn api_ecosystem(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.ecosystem_overview().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_library_provenance(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.library_item_provenance(&id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_library_search(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let profile = payload.get("profile").and_then(|v| v.as_str());
    match st.control.library_item_search(&id, profile).await {
        Ok(mut v) => {
            cache_and_redact_search_urls(&mut v);
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_library_grab(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(mut body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    resolve_cached_search_url(&mut body);
    match st.control.library_item_grab(&id, body).await {
        Ok(v) => {
            cache.invalidate_transfers().await;
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_library_nodes(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.library_item_nodes(&id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_library_node_add(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.add_library_node(&id, body).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            (StatusCode::CREATED, Json(v)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_library_external_id_add(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.add_external_id(&id, body).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            (StatusCode::CREATED, Json(v)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfer_blocklist(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(hash): AxumPath<String>,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let reason = payload
        .get("reason")
        .and_then(|v| v.as_str())
        .unwrap_or("operator blocklisted");
    match st.control.blocklist_transfer(&hash, reason).await {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_hunt_run(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    _body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let mut resp_headers = HeaderMap::new();
    resp_headers.insert(
        header::HeaderName::from_static("deprecation"),
        header::HeaderValue::from_static("true"),
    );
    (
        StatusCode::GONE,
        resp_headers,
        Json(json!({
            "error": "The legacy backlog hunter module has been retired; use /api/v1/tv/rss-sync or /api/v1/movies/rss-sync instead.",
            "code": "endpoint_gone",
            "deprecated": true,
            "replacement": ["/api/v1/tv/rss-sync", "/api/v1/movies/rss-sync"]
        })),
    )
        .into_response()
}

async fn api_hygiene_evaluate(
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
    let dry_run = payload
        .get("dry_run")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    match st.control.evaluate_queue_hygiene(dry_run).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_subtitles_scan(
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
    let dry_run = payload
        .get("dry_run")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    match st.control.scan_subtitles(dry_run).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transcode_plan(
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
    let dry_run = payload.get("dry_run").and_then(|v| v.as_bool());
    match st.control.plan_transcode(dry_run).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transcode_execute(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.execute_transcode_job(body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_integrity_scan(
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
    let limit = payload
        .get("limit")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize);
    let time_budget_ms = payload.get("time_budget_ms").and_then(|v| v.as_u64());
    let detailed = payload
        .get("detailed")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let res = if detailed {
        let use_ffprobe = payload
            .get("use_ffprobe")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let include_sha256 = payload
            .get("include_sha256")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        st.control
            .run_integrity_check_detailed(limit, time_budget_ms, use_ffprobe, include_sha256)
            .await
    } else {
        st.control
            .run_integrity_check_with_options(limit, time_budget_ms)
            .await
    };
    match res {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_collections(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.evaluate_collections().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_collections_sync_plex(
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
    let res = match st.control.kometa_sync_plex(payload.clone()).await {
        Err(e) if e.is_module_unavailable() => st.control.sync_collections_to_plex(payload).await,
        other => other,
    };
    json_control_result(res)
}

async fn api_policy_bundles(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.list_policy_bundles().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_policy_sync(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(bundle_id) = body.get("bundle_id").and_then(|v| v.as_str()) else {
        return json_err(StatusCode::BAD_REQUEST, "missing 'bundle_id'");
    };
    let dry_run = body.get("dry_run").and_then(|v| v.as_bool());
    match st.control.sync_policy_bundle(bundle_id, dry_run).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_requests_list(
    State(st): State<WebAppState>,
    maybe_principal: Option<Extension<Option<auth::AuthPrincipal>>>,
    headers: HeaderMap,
) -> Response {
    let principal = maybe_principal.and_then(|Extension(p)| p);
    if let Err(r) = auth::require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    match st.control.list_requests().await {
        Ok(mut v) => {
            auth::redact_requests_feed_for_principal(&mut v, principal.as_ref());
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_requests_submit(
    State(st): State<WebAppState>,
    maybe_principal: Option<Extension<Option<auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let principal = maybe_principal.and_then(|Extension(p)| p);
    if let Err(r) = auth::require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    auth::submit_request_normalized(&st, principal.as_ref(), body).await
}

async fn api_request_approve(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<auth::AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: axum::body::Bytes,
) -> Response {
    if let Err(r) = auth::require_admin_or_manager(&st, &headers, principal.as_ref()) {
        return r;
    }
    let opts = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    auth::approve_request_normalized(&st, &id, opts).await
}

async fn api_request_decline(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<auth::AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: axum::body::Bytes,
) -> Response {
    if let Err(r) = auth::require_admin_or_manager(&st, &headers, principal.as_ref()) {
        return r;
    }
    auth::decline_request_normalized(&st, &id, body).await
}

async fn api_request_delete(
    State(st): State<WebAppState>,
    maybe_principal: Option<Extension<Option<auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let principal = maybe_principal.and_then(|Extension(p)| p);
    if let Err(r) = auth::require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    auth::delete_request_normalized(&st, principal.as_ref(), &id).await
}

async fn api_retention_evaluate(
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
    let min_days = payload
        .get("min_unwatched_days")
        .and_then(|v| v.as_u64())
        .and_then(|v| u32::try_from(v).ok());
    let dry_run = payload.get("dry_run").and_then(|v| v.as_bool());
    match st.control.evaluate_retention(min_days, dry_run).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

#[derive(Debug, Default, Deserialize)]
struct RetentionQueueQuery {
    status: Option<String>,
}

async fn api_retention_rules_list(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.retention_rules_list().await)
}

async fn api_retention_rule_upsert(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.retention_rule_upsert(body).await)
}

async fn api_retention_rule_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.retention_rule_delete(&id).await)
}

async fn api_retention_queue_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<RetentionQueueQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.retention_queue_list(q.status.as_deref()).await)
}

async fn api_retention_queue_execute(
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
    let dry_run = payload.get("dry_run").and_then(Value::as_bool);
    json_control_result(st.control.retention_queue_execute(dry_run).await)
}

async fn api_telemetry_summary(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.telemetry_summary().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_telemetry_record(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.record_watch_event(body).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_notifications_list(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = match st.control.notification_list_channels().await {
        Err(e) if e.is_module_unavailable() => st.control.notification_history().await,
        other => other,
    };
    json_control_result(res)
}

async fn api_notifications_test(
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

async fn api_invites_list(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.list_invites().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_invites_create(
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

async fn api_invites_redeem(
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

async fn api_livetv_import_m3u(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(m3u) = body.get("m3u").and_then(|v| v.as_str()) else {
        return json_err(StatusCode::BAD_REQUEST, "missing 'm3u'");
    };
    match st.control.livetv_import_m3u(m3u).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_livetv_channels(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.list_live_channels().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_livetv_channel_upsert(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.upsert_live_channel(body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_storage_stats(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.storage_stats().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_storage_scan(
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

async fn api_livetv_m3u(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.livetv_m3u().await {
        Ok(body) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "audio/x-mpegurl; charset=utf-8")],
            body,
        )
            .into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_livetv_xmltv(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.livetv_xmltv().await {
        Ok(body) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
            body,
        )
            .into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_horizon_status(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.horizon_status().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_horizon_recent(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<HorizonRecentParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let query = json!({
        "kind": q.kind,
        "premiere_kind": q.premiere_kind,
        "genre": q.genre,
        "network": q.network,
        "in_library": q.in_library.unwrap_or(false),
        "hide_in_library": q.hide_in_library.unwrap_or(false),
        "include_ignored": q.include_ignored.unwrap_or(false),
        "q": q.q,
        "sort": q.sort,
        "limit": q.limit.unwrap_or(48),
        "offset": q.offset.unwrap_or(0),
    });
    json_control_result(st.control.horizon_recent(query).await)
}

async fn api_horizon_premieres(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<HorizonPremieresParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let query = json!({
        "month": q.month,
        "kind": q.kind,
        "milestone": q.milestone,
        "network": q.network,
        "genre": q.genre,
        "hide_in_library": q.hide_in_library.unwrap_or(false),
        "sort": q.sort,
        "q": q.q,
    });
    json_control_result(st.control.horizon_premieres(query).await)
}

async fn api_horizon_track_title(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.horizon_track_title(&id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_horizon_set_title_state(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let state = body
        .get("curation_state")
        .and_then(Value::as_str)
        .unwrap_or("ignored");
    match st.control.horizon_set_title_state(&id, state).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_horizon_next(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<HorizonNextParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let query = json!({
        "kind": q.kind,
        "milestone": q.milestone,
        "in_library": q.in_library.unwrap_or(false),
        "days": q.days,
        "q": q.q,
        "limit": q.limit.unwrap_or(100),
        "offset": q.offset.unwrap_or(0),
    });
    match st.control.horizon_next(query).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_horizon_conflicts(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<HorizonConflictsParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    match st
        .control
        .horizon_conflicts(q.status.as_deref(), limit)
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_horizon_audit(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<HorizonAuditParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    match st.control.horizon_audit(limit).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_horizon_sync(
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
    let sources = payload.get("sources").and_then(Value::as_array).map(|arr| {
        arr.iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect::<Vec<_>>()
    });
    match st.control.horizon_sync(sources).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_horizon_curate(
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
    let dry_run = payload
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let limit = payload
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let backend = payload
        .get("backend")
        .and_then(Value::as_str)
        .map(str::to_string);
    match st.control.horizon_curate(dry_run, limit, backend).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_horizon_resolve_conflict(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.horizon_resolve_conflict(&id, body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_email_status(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.email_status().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_racer_status(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.racer_status().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_racer_filters_list(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.list_racer_filters().await)
}

async fn api_racer_filter_upsert(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.upsert_racer_filter(body).await)
}

async fn api_racer_filter_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.delete_racer_filter(&id).await)
}

async fn api_tv_release_metrics(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.tv_release_metrics().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_email_config(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.email_configure(body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_email_provision(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.email_provision_muddlemail(body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_email_test(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.email_test().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_email_send(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.email_send(body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_onboarding_status(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match cache.get_onboarding_status_json(&st).await {
        Ok(bytes) => bytes_json_response((*bytes).clone()),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_onboarding_irc_bridge(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.onboarding_configure_irc_bridge(body).await {
        Ok(v) => {
            cache.invalidate_status().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_onboarding_provision_irc_bridge(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.onboarding_provision_irc_bridge(body).await {
        Ok(v) => {
            cache.invalidate_status().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_onboarding_test_summary(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.onboarding_test_summary().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

#[derive(Debug, Deserialize)]
struct YouTubeChannelsParams {
    q: Option<String>,
    download_enabled: Option<bool>,
    source: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct YouTubeVideosParams {
    channel_id: Option<String>,
    status: Option<String>,
    q: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct YouTubeOAuthCallbackParams {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct YouTubePollBody {
    backfill_limit: Option<usize>,
}

fn html_escape_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

async fn api_youtube_status(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.youtube_status().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_youtube_oauth_config(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.youtube_oauth_config_save(body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_youtube_oauth_device_start(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.youtube_oauth_device_start().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_youtube_oauth_device_poll(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let device_code = body
        .get("device_code")
        .and_then(Value::as_str)
        .unwrap_or("");
    match st.control.youtube_oauth_device_poll(device_code).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

fn parse_valid_host_header(
    headers: &HeaderMap,
) -> std::result::Result<Option<String>, &'static str> {
    let Some(raw_val) = headers.get(header::HOST) else {
        return Ok(None);
    };
    let raw = raw_val.to_str().map_err(|_| "invalid Host header")?;
    if raw.is_empty()
        || raw.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\' | '@' | '?' | '#')
        })
    {
        return Err("invalid Host header");
    }
    let parsed = url::Url::parse(&format!("http://{raw}")).map_err(|_| "invalid Host header")?;
    if parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.path() != "/"
    {
        return Err("invalid Host header");
    }
    Ok(Some(raw.to_string()))
}

fn derive_request_proto(headers: &HeaderMap) -> &'static str {
    if let Some(proto) = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(str::trim)
    {
        if proto.eq_ignore_ascii_case("https") {
            return "https";
        }
    }
    "http"
}

fn is_loopback_url(parsed: &url::Url) -> bool {
    match parsed.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

fn validate_youtube_redirect_uri(
    raw: &str,
    derived_scheme: &str,
    valid_host: Option<&str>,
) -> std::result::Result<String, &'static str> {
    let parsed = url::Url::parse(raw).map_err(|_| "invalid redirect_uri")?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("redirect_uri must use http or https");
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err("redirect_uri must not contain credentials, query, or fragment");
    }
    let path = parsed.path();
    if path.contains("..") || !path.ends_with("/api/v1/youtube/oauth/callback") {
        return Err("redirect_uri must end with /api/v1/youtube/oauth/callback");
    }
    if is_loopback_url(&parsed) {
        return Ok(parsed.to_string());
    }
    let Some(host_hdr) = valid_host else {
        return Err("redirect_uri must be loopback or same-origin");
    };
    let origin_ref = url::Url::parse(&format!("{derived_scheme}://{host_hdr}"))
        .map_err(|_| "invalid Host header")?;
    let same_scheme = parsed.scheme().eq_ignore_ascii_case(origin_ref.scheme());
    let same_host = parsed
        .host_str()
        .zip(origin_ref.host_str())
        .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b));
    let same_port = parsed.port_or_known_default() == origin_ref.port_or_known_default();
    if same_scheme && same_host && same_port {
        Ok(parsed.to_string())
    } else {
        Err("redirect_uri must be same-origin or loopback")
    }
}

async fn api_youtube_oauth_web_start(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let valid_host = match parse_valid_host_header(&headers) {
        Ok(h) => h,
        Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
    };
    let scheme = derive_request_proto(&headers);
    let explicit_redirect = body
        .as_ref()
        .and_then(|b| b.0.get("redirect_uri"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let derived_redirect = if let Some(raw_uri) = explicit_redirect {
        match validate_youtube_redirect_uri(raw_uri, scheme, valid_host.as_deref()) {
            Ok(validated) => Some(validated),
            Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
        }
    } else {
        valid_host.map(|h| format!("{scheme}://{h}/api/v1/youtube/oauth/callback"))
    };
    match st
        .control
        .youtube_oauth_web_start(derived_redirect.as_deref())
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_youtube_oauth_web_callback(
    State(st): State<WebAppState>,
    Query(q): Query<YouTubeOAuthCallbackParams>,
) -> Response {
    let html_page = |title: &str, msg: &str, ok: bool, label: Option<&str>| -> Response {
        let color = if ok { "#27ae60" } else { "#e74c3c" };
        let payload_json = serde_json::json!({
            "type": "monarr-youtube-oauth",
            "ok": ok,
            "label": label,
            "error": if ok { None } else { Some(msg) },
            "ts": chrono::Utc::now().timestamp_millis(),
        })
        .to_string()
        .replace('<', "\\u003c");
        let auto_close = if ok {
            "setTimeout(function(){try{window.close();}catch(_){}},1400);"
        } else {
            ""
        };
        let body = format!(
            "<!doctype html><html><head><meta charset='utf-8'><title>{}</title>\
            <style>body{{font-family:system-ui,sans-serif;background:#181b20;color:#e6edf3;display:flex;align-items:center;justify-content:center;min-height:100vh;margin:0;}}\
            .card{{background:#22262e;border:1px solid #30363d;border-radius:10px;padding:28px;max-width:460px;text-align:center;}}\
            h2{{margin:0 0 10px;color:{color};}}p{{color:#9ba3b0;line-height:1.5;}}\
            a.btn{{display:inline-block;margin-top:16px;padding:9px 18px;background:#3a9efd;color:#fff;text-decoration:none;border-radius:6px;font-weight:600;}}</style></head>\
            <body><div class='card'><h2>{}</h2><p>{}</p><a class='btn' href='/'>Return to Monarr</a></div>\
            <script>(function(){{var payload={payload_json};\
            try{{if(typeof BroadcastChannel!=='undefined'){{var ch=new BroadcastChannel('monarr-youtube-oauth');ch.postMessage(payload);ch.close();}}}}catch(_){{}}\
            try{{localStorage.setItem('monarr_yt_oauth_result',JSON.stringify(payload));}}catch(_){{}}\
            if(window.opener){{try{{window.opener.postMessage(payload,window.location.origin);}}catch(_){{}}}}\
            {auto_close}}})();</script></body></html>",
            html_escape_text(title),
            html_escape_text(title),
            html_escape_text(msg),
        );
        (StatusCode::OK, Html(body)).into_response()
    };

    if let Some(err) = q.error {
        let detail = q.error_description.unwrap_or(err);
        return html_page("YouTube OAuth Cancelled", &detail, false, None);
    }
    let code = q.code.as_deref().unwrap_or("");
    let state = q.state.as_deref().unwrap_or("");
    match st.control.youtube_oauth_web_callback(code, state).await {
        Ok(v) => {
            let label = v
                .get("account")
                .and_then(|a| a.get("account_label"))
                .and_then(Value::as_str)
                .unwrap_or("YouTube Account");
            html_page(
                "YouTube Connected",
                &format!("Linked {label}. Returning to Monarr and syncing your subscriptions..."),
                true,
                Some(label),
            )
        }
        Err(e) => html_page("YouTube OAuth Failed", &e.to_string(), false, None),
    }
}

async fn api_youtube_oauth_disconnect(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let account_id = body
        .as_ref()
        .and_then(|b| b.0.get("account_id"))
        .and_then(Value::as_str);
    match st.control.youtube_oauth_disconnect(account_id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_youtube_sync_subscriptions(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.youtube_sync_subscriptions().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_youtube_channels_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<YouTubeChannelsParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let query = json!({
        "q": q.q,
        "download_enabled": q.download_enabled,
        "source": q.source,
        "limit": q.limit.unwrap_or(200).clamp(1, 500),
        "offset": q.offset.unwrap_or(0),
    });
    match st.control.youtube_channels_list(query).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_youtube_channel_add(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.youtube_channel_add(body).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_youtube_channels_bulk_select(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.youtube_channels_bulk_select(body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_youtube_channel_update(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.youtube_channel_update(&id, body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_youtube_channel_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.youtube_channel_delete(&id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_youtube_channel_poll_one(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: Option<Json<YouTubePollBody>>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let backfill = body.and_then(|b| b.0.backfill_limit);
    match st.control.youtube_channel_poll(Some(&id), backfill).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_youtube_poll_all(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.youtube_channel_poll(None, None).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_youtube_videos_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<YouTubeVideosParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let query = json!({
        "channel_id": q.channel_id,
        "status": q.status,
        "q": q.q,
        "limit": q.limit.unwrap_or(100).clamp(1, 500),
        "offset": q.offset.unwrap_or(0),
    });
    match st.control.youtube_videos_list(query).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_youtube_grab(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.youtube_video_grab(body).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_youtube_search_wanted(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.youtube_search_wanted(body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_youtube_grab_wanted(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.youtube_grab_wanted(body).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_youtube_video_action(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let action = body.get("action").and_then(Value::as_str).unwrap_or("");
    match st.control.youtube_video_action(&id, action).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_youtube_queue_run(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let max_items = body
        .as_ref()
        .and_then(|b| b.0.get("max_items"))
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    match st.control.youtube_process_queue(max_items).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn mcp_http_handler(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<auth::AuthPrincipal>>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !eff_cfg.enable_mcp_http {
        return json_err(StatusCode::NOT_FOUND, "MCP over HTTP is disabled");
    }
    let principal = maybe_principal.and_then(|Extension(p)| p);
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let api_key = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let supplied_tok = bearer.or(api_key);
    let has_dedicated_mcp_tok = st.mcp.as_ref().and_then(|m| m.auth_token()).is_some();
    let static_matched = if let Some(mcp_tok) = st.mcp.as_ref().and_then(|m| m.auth_token()) {
        supplied_tok.is_some_and(|tok| SecretString::new(tok.to_string()) == *mcp_tok)
    } else if supplied_tok.is_some_and(|tok| tok.starts_with("cap1.")) {
        false
    } else if let Some(ref p) = principal {
        if !p.is_admin {
            return json_err(
                StatusCode::FORBIDDEN,
                "forbidden: admin role required for MCP",
            );
        }
        true
    } else {
        eff_cfg.auth_token.as_ref().is_some_and(|t| !t.is_empty()) && check_auth(eff_cfg, &headers)
    };
    let auth_ctx: Option<McpHttpAuthContext> = if static_matched {
        None
    } else if let (Some(ref mcp), Some(tok)) = (&st.mcp, supplied_tok) {
        match mcp.authorize_http_token(tok).await {
            Ok(Some(ctx)) => Some(ctx),
            Ok(None) => return json_err(StatusCode::UNAUTHORIZED, "unauthorized"),
            Err(McpHttpAuthError::ScopeDenied(msg)) => {
                return json_err(StatusCode::FORBIDDEN, msg);
            }
            Err(McpHttpAuthError::Unauthorized(msg)) => {
                return json_err(StatusCode::UNAUTHORIZED, msg);
            }
        }
    } else if !has_dedicated_mcp_tok && principal.is_some() {
        return json_err(
            StatusCode::FORBIDDEN,
            "forbidden: admin role required for MCP",
        );
    } else {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    if let Err(e) = st.control.require_module_enabled(ModuleId::Mcp).await {
        return mcp_unavailable_response(&e, &body);
    }
    let Some(ref mcp) = st.mcp else {
        return mcp_unavailable_response(&MonarrError::ModuleNotCompiled(ModuleId::Mcp), &body);
    };
    let is_json_ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .map(str::trim)
        .is_some_and(|ct| ct.eq_ignore_ascii_case("application/json"));
    if !is_json_ct {
        return json_err(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Content-Type must be application/json",
        );
    }
    let max_bytes = mcp.max_message_bytes();
    if body.len() > max_bytes {
        return json_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("MCP JSON-RPC payload exceeds {max_bytes} byte limit"),
        );
    }
    match mcp.handle_jsonrpc_bytes_with_auth(&body, auth_ctx).await {
        Some(resp) => Json(resp).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

async fn api_mcp_audit_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(params): Query<McpAuditParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let limit = params.limit.unwrap_or(50).clamp(1, 200);
    json_control_result(st.control.mcp_audit_list(limit).await)
}

async fn api_events_recent(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(params): Query<RecentEventsParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let limit = params.limit.unwrap_or(40).clamp(1, 64);
    Json(json!({ "events": st.events.recent(limit) })).into_response()
}

const MAX_SIDECAR_JSON_BYTES: usize = 8 * 1024 * 1024;

fn resolved_assistant_url(cfg: &WebConfig) -> String {
    cfg.assistant_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("http://127.0.0.1:8788")
        .trim_end_matches('/')
        .to_string()
}

fn resolved_tv_gateway_url(cfg: &WebConfig) -> String {
    cfg.tv_gateway_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("http://127.0.0.1:8765")
        .trim_end_matches('/')
        .to_string()
}

fn assistant_auth_token() -> Option<String> {
    std::env::var("ASSISTANT_AUTH_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

async fn proxy_json_get(url: String, timeout_secs: u64) -> Value {
    proxy_json_get_with_auth(url, timeout_secs, None).await
}

async fn assistant_json_get(url: String, timeout_secs: u64) -> Value {
    let tok = assistant_auth_token();
    proxy_json_get_with_auth(url, timeout_secs, tok.as_deref()).await
}

async fn proxy_json_get_with_auth(
    url: String,
    timeout_secs: u64,
    bearer_token: Option<&str>,
) -> Value {
    let parsed =
        match validate_http_url_with_policy(&url, IpScopePolicy::AllowPrivateButBlockMetadata) {
            Ok(u) => u,
            Err(e) => return json!({ "ok": false, "error": format!("blocked outbound url: {e}") }),
        };
    let mut req = HttpClientPool::shared()
        .no_redirect_lan_safe()
        .get(parsed)
        .timeout(Duration::from_secs(timeout_secs));
    if let Some(tok) = bearer_token {
        req = req.bearer_auth(tok);
    }
    match req.send().await {
        Ok(resp) => {
            let status = resp.status();
            if status.is_redirection() {
                return json!({
                    "ok": false,
                    "error": format!("upstream redirect blocked (HTTP {})", status.as_u16()),
                });
            }
            match read_bounded_json::<Value>(resp, MAX_SIDECAR_JSON_BYTES).await {
                Ok(mut v) => {
                    if !status.is_success() {
                        if let Some(obj) = v.as_object_mut() {
                            obj.entry("ok").or_insert(Value::Bool(false));
                            if !obj.contains_key("error") {
                                obj.insert(
                                    "error".to_string(),
                                    json!(format!("HTTP {}", status.as_u16())),
                                );
                            }
                        } else {
                            return json!({
                                "ok": false,
                                "error": format!("upstream HTTP {}", status.as_u16()),
                            });
                        }
                    }
                    v
                }
                Err(e) => {
                    json!({ "ok": false, "error": format!("invalid JSON from upstream: {e}") })
                }
            }
        }
        Err(e) => json!({ "ok": false, "error": format!("unreachable: {e}") }),
    }
}

async fn proxy_json_post(url: String, payload: Value, timeout_secs: u64) -> (StatusCode, Value) {
    proxy_json_post_with_auth(url, payload, timeout_secs, None).await
}

async fn assistant_json_post(
    url: String,
    payload: Value,
    timeout_secs: u64,
) -> (StatusCode, Value) {
    let tok = assistant_auth_token();
    proxy_json_post_with_auth(url, payload, timeout_secs, tok.as_deref()).await
}

async fn proxy_json_post_with_auth(
    url: String,
    payload: Value,
    timeout_secs: u64,
    bearer_token: Option<&str>,
) -> (StatusCode, Value) {
    let parsed =
        match validate_http_url_with_policy(&url, IpScopePolicy::AllowPrivateButBlockMetadata) {
            Ok(u) => u,
            Err(e) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    json!({ "ok": false, "error": format!("blocked outbound url: {e}") }),
                );
            }
        };
    let mut req = HttpClientPool::shared()
        .no_redirect_lan_safe()
        .post(parsed)
        .timeout(Duration::from_secs(timeout_secs))
        .json(&payload);
    if let Some(tok) = bearer_token {
        req = req.bearer_auth(tok);
    }
    match req.send().await {
        Ok(resp) => {
            let raw_status = resp.status();
            if raw_status.is_redirection() {
                return (
                    StatusCode::BAD_GATEWAY,
                    json!({
                        "ok": false,
                        "error": format!("upstream redirect blocked (HTTP {})", raw_status.as_u16()),
                    }),
                );
            }
            let status =
                StatusCode::from_u16(raw_status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let body = match read_bounded_json::<Value>(resp, MAX_SIDECAR_JSON_BYTES).await {
                Ok(v) => v,
                Err(e) => {
                    json!({ "ok": false, "error": format!("invalid JSON from upstream: {e}") })
                }
            };
            (status, body)
        }
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            json!({ "ok": false, "error": format!("upstream unreachable: {e}") }),
        ),
    }
}

fn sidecar_payload_ok(payload: &Value) -> bool {
    if let Some(ok) = payload.get("ok").and_then(Value::as_bool) {
        return ok;
    }
    payload.is_object() && payload.get("error").is_none_or(|err| err.is_null())
}

/// Probe `monarr-assistant` (`/health`) and the optional living-room `tv_gateway` (`/v1/alerts/active`).
/// Top-level `ok` reflects `assistant_ok` (false when the primary assistant sidecar is unreachable or
/// unhealthy; true when healthy even if the optional `tv_alerts` gateway is absent), while additive
/// `assistant_ok`, `tv_alerts_ok`, `all_ok`, and `degraded` expose full per-sidecar state.
async fn api_assistant_status(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let a_url = format!("{}/health", resolved_assistant_url(&st.cfg));
    let tv_url = format!("{}/v1/alerts/active", resolved_tv_gateway_url(&st.cfg));
    let (assistant, tv_alerts) =
        tokio::join!(assistant_json_get(a_url, 5), proxy_json_get(tv_url, 5));
    let assistant_ok = sidecar_payload_ok(&assistant);
    let tv_alerts_ok = sidecar_payload_ok(&tv_alerts);
    let degraded = !assistant_ok || !tv_alerts_ok;
    Json(json!({
        "ok": assistant_ok,
        "degraded": degraded,
        "all_ok": assistant_ok && tv_alerts_ok,
        "assistant_ok": assistant_ok,
        "tv_alerts_ok": tv_alerts_ok,
        "assistant": assistant,
        "tv_alerts": tv_alerts,
    }))
    .into_response()
}

async fn api_assistant_diagnose(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if let Some(obj) = body.as_object_mut() {
        obj.insert("recent_events".to_string(), json!(st.events.recent(15)));
    }
    monarr_core::secret::redact_json_secrets(&mut body);
    let url = format!("{}/v1/diagnose", resolved_assistant_url(&st.cfg));
    let (status, payload) = assistant_json_post(url, body, 110).await;
    (status, Json(payload)).into_response()
}

async fn api_assistant_repair(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if let Some(obj) = body.as_object_mut() {
        obj.insert("recent_events".to_string(), json!(st.events.recent(15)));
    }
    monarr_core::secret::redact_json_secrets(&mut body);
    let url = format!("{}/v1/repair", resolved_assistant_url(&st.cfg));
    let (status, payload) = assistant_json_post(url, body, 330).await;
    (status, Json(payload)).into_response()
}

async fn assistant_proxy_get(
    st: &WebAppState,
    headers: &HeaderMap,
    path: &str,
    timeout_secs: u64,
) -> Response {
    if !check_auth(&st.cfg, headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let url = format!("{}{}", resolved_assistant_url(&st.cfg), path);
    Json(assistant_json_get(url, timeout_secs).await).into_response()
}

async fn assistant_proxy_post(
    st: &WebAppState,
    headers: &HeaderMap,
    path: &str,
    body: Value,
    timeout_secs: u64,
) -> Response {
    if !check_auth(&st.cfg, headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let url = format!("{}{}", resolved_assistant_url(&st.cfg), path);
    let (status, payload) = assistant_json_post(url, body, timeout_secs).await;
    (status, Json(payload)).into_response()
}

async fn api_assistant_config_get(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    assistant_proxy_get(&st, &headers, "/v1/config", 8).await
}

async fn api_assistant_config_set(
    State(st): State<WebAppState>,
    Extension(tel): Extension<Arc<WebTelemetryState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if let Err(msg) = validate_config_patch_urls(&body) {
        return json_err(StatusCode::BAD_REQUEST, msg);
    }
    if let Some(enabled) = body.get("auto_triage_enabled").and_then(Value::as_bool) {
        tel.auto_remediate_enabled.store(enabled, Ordering::Relaxed);
    }
    assistant_proxy_post(&st, &headers, "/v1/config", body, 15).await
}

async fn api_assistant_install(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    assistant_proxy_post(&st, &headers, "/v1/backends/install", body, 15).await
}

async fn api_assistant_install_status(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    assistant_proxy_get(&st, &headers, "/v1/backends/install/status", 8).await
}

async fn api_assistant_auth_start(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    assistant_proxy_post(&st, &headers, "/v1/auth/start", json!({}), 25).await
}

async fn api_assistant_auth_submit(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    assistant_proxy_post(&st, &headers, "/v1/auth/submit", body, 35).await
}

async fn api_assistant_auth_status(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    assistant_proxy_get(&st, &headers, "/v1/auth/status", 8).await
}

async fn api_assistant_ollama_pull(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    assistant_proxy_post(&st, &headers, "/v1/ollama/pull", body, 15).await
}

#[derive(Debug, Deserialize)]
struct IncidentsQueryParams {
    include_dismissed: Option<bool>,
}

fn valid_incident_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 96
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

async fn api_assistant_incidents(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<IncidentsQueryParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let path = if q.include_dismissed.unwrap_or(false) {
        "/v1/incidents?include_dismissed=1"
    } else {
        "/v1/incidents"
    };
    let url = format!("{}{}", resolved_assistant_url(&st.cfg), path);
    let mut payload = assistant_json_get(url, 8).await;
    if let Some(obj) = payload.as_object_mut() {
        obj.insert(
            "allow_ui_merge".to_string(),
            json!(st.cfg.assistant_allow_ui_merge),
        );
    }
    Json(payload).into_response()
}

async fn api_assistant_auto_remediate(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if let Some(obj) = body.as_object_mut() {
        obj.entry("recent_events".to_string())
            .or_insert_with(|| json!(st.events.recent(15)));
        obj.entry("async_mode".to_string())
            .or_insert_with(|| json!(true));
    }
    monarr_core::secret::redact_json_secrets(&mut body);
    let url = format!("{}/v1/auto-remediate", resolved_assistant_url(&st.cfg));
    let (status, payload) = assistant_json_post(url, body, 15).await;
    (status, Json(payload)).into_response()
}

async fn api_assistant_incidents_dismiss(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    assistant_proxy_post(&st, &headers, "/v1/incidents/dismiss", body, 15).await
}

async fn api_assistant_incidents_retry(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    assistant_proxy_post(&st, &headers, "/v1/incidents/retry", body, 15).await
}

async fn api_assistant_incidents_verification(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if !valid_incident_id(&id) {
        return json_err(StatusCode::BAD_REQUEST, "invalid incident id");
    }
    let path = format!("/v1/incidents/{id}/verification");
    assistant_proxy_post(&st, &headers, &path, body, 90).await
}

async fn api_assistant_incidents_merge(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if !st.cfg.assistant_allow_ui_merge {
        return json_err(
            StatusCode::FORBIDDEN,
            "UI PR merge is disabled (set web.assistant_allow_ui_merge = true to enable)",
        );
    }
    if !valid_incident_id(&id) {
        return json_err(StatusCode::BAD_REQUEST, "invalid incident id");
    }
    let path = format!("/v1/incidents/{id}/merge");
    assistant_proxy_post(&st, &headers, &path, body, 90).await
}

async fn api_tv_alerts_list(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let url = format!("{}/v1/alerts/active", resolved_tv_gateway_url(&st.cfg));
    Json(proxy_json_get(url, 5).await).into_response()
}

async fn api_tv_alerts_create(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let url = format!("{}/v1/alerts", resolved_tv_gateway_url(&st.cfg));
    let (status, payload) = proxy_json_post(url, body, 6).await;
    (status, Json(payload)).into_response()
}

async fn api_tv_alerts_clear(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let clean_id: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(80)
        .collect();
    if clean_id.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "invalid alert id");
    }
    let url = format!(
        "{}/v1/alerts/{clean_id}/clear",
        resolved_tv_gateway_url(&st.cfg)
    );
    let (status, payload) = proxy_json_post(url, json!({}), 6).await;
    (status, Json(payload)).into_response()
}

async fn api_tv_alerts_clear_all(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let url = format!("{}/v1/alerts/clear-all", resolved_tv_gateway_url(&st.cfg));
    let (status, payload) = proxy_json_post(url, json!({}), 6).await;
    (status, Json(payload)).into_response()
}

pub(crate) fn serialize_ws_event(ev: &MonarrEvent) -> Option<String> {
    serde_json::to_string(ev).ok()
}

async fn ws_events(
    ws: std::result::Result<
        WebSocketUpgrade,
        axum::extract::ws::rejection::WebSocketUpgradeRejection,
    >,
    State(st): State<WebAppState>,
    Extension(tel): Extension<Arc<WebTelemetryState>>,
    Extension(ws_tickets): Extension<Arc<auth::WsTicketStore>>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(params): Query<WsAuthParams>,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    let mut authorized = check_auth(eff_cfg, &headers)
        || check_ws_query_token(eff_cfg, params.token.as_deref())
        || params
            .ticket
            .as_deref()
            .is_some_and(|t| ws_tickets.consume(t, auth::WsTicketScope::Events));
    if !authorized {
        let cookie_tok = auth::extract_session_cookie(&headers);
        if let Some(tok) = cookie_tok.as_deref().or(params.token.as_deref()) {
            if let Ok(val) = st.control.seerr_validate_session(tok).await {
                if val.get("valid").and_then(Value::as_bool).unwrap_or(false)
                    && val
                        .get("user")
                        .and_then(|u| u.get("role"))
                        .and_then(Value::as_str)
                        .is_some_and(|r| r.eq_ignore_ascii_case("admin"))
                {
                    authorized = true;
                }
            }
        }
    }
    if !authorized {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let ws = match ws {
        Ok(ws) => ws,
        Err(rejection) => {
            tel.record_ws_error();
            return rejection.into_response();
        }
    };
    let Some(permit) = tel.try_acquire_ws_permit() else {
        tel.record_ws_error();
        return json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "too many active websocket connections",
        );
    };
    ws.on_upgrade(move |socket| handle_ws(socket, st.events, tel, permit))
}

async fn handle_ws(
    socket: WebSocket,
    events: EventBus,
    tel: Arc<WebTelemetryState>,
    permit: tokio::sync::OwnedSemaphorePermit,
) {
    handle_ws_with_keepalive(
        socket,
        events,
        tel,
        permit,
        WS_PING_INTERVAL,
        WS_IDLE_TIMEOUT,
    )
    .await;
}

async fn handle_ws_with_keepalive(
    mut socket: WebSocket,
    events: EventBus,
    tel: Arc<WebTelemetryState>,
    permit: tokio::sync::OwnedSemaphorePermit,
    ping_every: Duration,
    idle_timeout: Duration,
) {
    let _ws_guard = WsActiveGuard::new(Arc::clone(&tel), WsKind::Events, permit);
    let mut rx = events.subscribe();
    let mut last_activity = tokio::time::Instant::now();
    let mut ping_interval =
        tokio::time::interval_at(tokio::time::Instant::now() + ping_every, ping_every);
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = ping_interval.tick() => {
                if last_activity.elapsed() >= idle_timeout {
                    break;
                }
                if !send_ws_with_timeout(&mut socket, Message::Ping(Bytes::new())).await {
                    break;
                }
            }
            ev_res = rx.recv() => match ev_res {
                Ok(ev) => {
                    if let Some(txt) = serialize_ws_event(&ev) {
                        if !send_ws_with_timeout(&mut socket, Message::Text(txt.into())).await {
                            break;
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    tel.record_ws_error();
                    let notice = json!({
                        "type": "stream_lagged",
                        "skipped": skipped,
                        "at": chrono::Utc::now(),
                    });
                    if !send_ws_with_timeout(&mut socket, Message::Text(notice.to_string().into()))
                        .await
                    {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            },
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Close(_))) => {
                    // Advance socket once so tokio-tungstenite flushes its queued Close reply frame.
                    let _ = tokio::time::timeout(Duration::from_millis(200), socket.recv()).await;
                    break;
                }
                None | Some(Err(_)) => break,
                Some(Ok(Message::Ping(payload))) => {
                    last_activity = tokio::time::Instant::now();
                    if !send_ws_with_timeout(&mut socket, Message::Pong(payload)).await {
                        break;
                    }
                }
                Some(Ok(Message::Pong(_))) | Some(Ok(Message::Text(_))) | Some(Ok(Message::Binary(_))) => {
                    last_activity = tokio::time::Instant::now();
                }
            }
        }
    }
}

pub struct WebServerModule {
    state: WebAppState,
    media_router: Option<Router>,
    live_web_cfg: Option<Arc<tokio::sync::RwLock<WebConfig>>>,
    livetv_router: Option<Router>,
}

impl WebServerModule {
    pub fn new(state: WebAppState, media_router: Option<Router>) -> Self {
        Self {
            state,
            media_router,
            live_web_cfg: None,
            livetv_router: None,
        }
    }

    pub fn with_live_config(
        state: WebAppState,
        media_router: Option<Router>,
        live_web_cfg: Arc<tokio::sync::RwLock<WebConfig>>,
    ) -> Self {
        Self {
            state,
            media_router,
            live_web_cfg: Some(live_web_cfg),
            livetv_router: None,
        }
    }

    pub fn with_livetv_router(mut self, router: Option<Router>) -> Self {
        self.livetv_router = router;
        self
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
        validate_web_bind_security(&self.state.cfg)?;
        let addr = self.state.cfg.bind_addr.clone();
        let web_tel = Arc::new(WebTelemetryState::with_runtime(
            self.state.events.clone(),
            resolved_assistant_url(&self.state.cfg),
        ));
        let tel_listener = Arc::clone(&web_tel);
        let mut rx = self.state.events.subscribe();
        let cancel_ev = cancel.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel_ev.cancelled() => break,
                    res = rx.recv() => {
                        match res {
                            // Keep active_errors synchronized with EventBus triage outcomes without
                            // duplicating ModuleStateChanged / IndexerHealthChanged dispatch (handled
                            // canonically by bin/monarr/src/auto_triage.rs).
                            Ok(MonarrEvent::AutoRemediationUpdated {
                                fingerprint,
                                stage,
                                summary,
                                plan_excerpt,
                                branch,
                                pr_url,
                                ..
                            }) => {
                                let mut guard = tel_listener
                                    .buffers
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                if let Some(cur) = guard
                                    .active_errors
                                    .iter_mut()
                                    .find(|it| it.fingerprint == fingerprint)
                                {
                                    cur.remediation_stage = stage;
                                    cur.summary = Some(summary);
                                    if plan_excerpt.is_some() {
                                        cur.plan = plan_excerpt;
                                    }
                                    if branch.is_some() {
                                        cur.branch = branch;
                                    }
                                    if pr_url.is_some() {
                                        cur.pr_url = pr_url;
                                    }
                                }
                            }
                            Ok(_) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
        });
        let app = build_router_with_telemetry_live_config_and_livetv(
            self.state.clone(),
            self.media_router.clone(),
            self.livetv_router.clone(),
            web_tel,
            self.live_web_cfg.clone(),
            Some(cancel.child_token()),
        );
        let listener = tokio::net::TcpListener::bind(&addr).await?;
        info!(bind = %addr, "monarr web server listening");
        if let Err(e) = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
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
    use monarr_core::{ModuleDescriptor, ModuleState, MonarrConfig, SecretString, TransferInfo};
    use monarr_mcp::McpServer;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::RwLock;
    use tower::ServiceExt;

    struct TestControl {
        cfg: RwLock<MonarrConfig>,
        transfers: RwLock<Vec<TransferInfo>>,
        library: RwLock<Vec<monarr_core::CatalogItem>>,
        vault_hints: RwLock<HashMap<String, String>>,
        hidden_slots: RwLock<Vec<String>>,
        shown_slots: RwLock<Vec<String>>,
        native_indexers: RwLock<Vec<Value>>,
        arr_commands: RwLock<Vec<Value>>,
        arr_cmd_seq: AtomicU64,
    }

    impl TestControl {
        fn with_cfg(cfg: MonarrConfig) -> Self {
            Self {
                cfg: RwLock::new(cfg),
                transfers: RwLock::new(Vec::new()),
                library: RwLock::new(Vec::new()),
                vault_hints: RwLock::new(HashMap::new()),
                hidden_slots: RwLock::new(Vec::new()),
                shown_slots: RwLock::new(Vec::new()),
                native_indexers: RwLock::new(Vec::new()),
                arr_commands: RwLock::new(Vec::new()),
                arr_cmd_seq: AtomicU64::new(1),
            }
        }
    }

    #[async_trait]
    impl ControlPlane for TestControl {
        async fn require_module_enabled(&self, id: ModuleId) -> Result<()> {
            if self.cfg.read().await.modules.is_enabled(id) {
                Ok(())
            } else {
                Err(MonarrError::ModuleDisabled(id))
            }
        }
        async fn require_any_module_enabled(&self, ids: &[ModuleId]) -> Result<()> {
            if ids.is_empty() {
                return Ok(());
            }
            let cfg = self.cfg.read().await;
            if ids.iter().any(|&id| cfg.modules.is_enabled(id)) {
                Ok(())
            } else {
                Err(MonarrError::ModuleDisabled(ids[0]))
            }
        }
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
            if self.cfg.read().await.general.lock_runtime_mutations {
                return Err(MonarrError::Policy("runtime mutations locked".into()));
            }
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
            if self.cfg.read().await.general.lock_runtime_mutations {
                return Err(MonarrError::Policy("runtime mutations locked".into()));
            }
            let mut g = self.cfg.write().await;
            g.apply_json_patch(&patch)?;
            g.to_redacted_json()
        }
        async fn list_indexers(&self) -> Result<Value> {
            let list = self.native_indexers.read().await.clone();
            Ok(json!({ "indexers": list, "total": list.len() }))
        }
        async fn indexer_presets(&self) -> Result<Value> {
            Ok(json!({
                "groups": [
                    { "id": "private_trackers", "label": "Private Tracker APIs" },
                    { "id": "usenet_feeds", "label": "Usenet & Feeds" }
                ],
                "presets": [
                    {
                        "id": "ptp",
                        "name": "PassThePopcorn (PTP)",
                        "group": "private_trackers",
                        "kind": "ptp",
                        "privacy": "private",
                        "default_url": "https://passthepopcorn.me",
                        "default_priority": 10,
                        "default_rpm": 12,
                        "default_categories": [2000],
                        "hint": "Movie private tracker — requires ApiUser + ApiKey",
                        "fields": [
                            { "key": "api_user", "label": "ApiUser", "secret": true, "required": true },
                            { "key": "api_key", "label": "ApiKey", "secret": true, "required": true }
                        ]
                    },
                    {
                        "id": "btn",
                        "name": "BroadcasTheNet (BTN)",
                        "group": "private_trackers",
                        "kind": "btn",
                        "privacy": "private",
                        "default_url": "https://api.broadcasthe.net",
                        "default_priority": 10,
                        "default_rpm": 2,
                        "default_categories": [5000],
                        "hint": "TV private tracker JSON-RPC v1 (150/hr quota)",
                        "fields": [
                            { "key": "api_key", "label": "JSON-RPC API Key", "secret": true, "required": true }
                        ]
                    },
                    {
                        "id": "newznab",
                        "name": "Generic Newznab",
                        "group": "usenet_feeds",
                        "kind": "newznab",
                        "privacy": "private",
                        "default_url": "https://indexer.example.org",
                        "default_priority": 25,
                        "default_rpm": 30,
                        "default_categories": [2000, 5000],
                        "hint": "Standard Newznab API endpoint + API key",
                        "fields": [
                            { "key": "api_key", "label": "API Key", "secret": true, "required": true }
                        ]
                    }
                ]
            }))
        }
        async fn upsert_native_indexer(&self, req: Value) -> Result<Value> {
            if self.cfg.read().await.general.lock_runtime_mutations {
                return Err(MonarrError::Policy("runtime mutations locked".into()));
            }
            let name = req
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| MonarrError::Parse("missing indexer name".into()))?
                .to_string();
            let kind = req
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("torznab")
                .trim()
                .to_string();
            let preset_id = req
                .get("preset_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let url = req
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| MonarrError::Parse("missing indexer url".into()))?
                .to_string();
            let id = req
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| {
                    let slug = preset_id.as_deref().unwrap_or(&kind);
                    format!("{slug}-native")
                });
            if let Some(creds) = req.get("credentials").and_then(Value::as_object) {
                let mut hints = self.vault_hints.write().await;
                for (ck, cv) in creds {
                    if let Some(raw) = cv.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        let slot = format!("{}.{}", preset_id.as_deref().unwrap_or(&id), ck.trim());
                        hints.insert(slot, monarr_core::mask_secret_hint(raw));
                    }
                }
            }
            let entry = json!({
                "id": id,
                "name": name,
                "preset_id": preset_id,
                "kind": kind,
                "source_app": "native",
                "privacy": req.get("privacy").and_then(Value::as_str).unwrap_or("private"),
                "priority": req.get("priority").and_then(Value::as_i64).unwrap_or(25),
                "requests_per_minute": req.get("requests_per_minute").and_then(Value::as_u64).unwrap_or(10),
                "categories": req.get("categories").cloned().unwrap_or_else(|| json!([])),
                "enabled": req.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                "hunt_enabled": req.get("hunt_enabled").and_then(Value::as_bool).unwrap_or(true),
                "redacted_url": redact_url_secrets(&url),
                "stats": { "queries": 0, "grabs": 0, "failedQueries": 0 },
            });
            let mut list = self.native_indexers.write().await;
            if let Some(pos) = list
                .iter()
                .position(|x| x.get("id").and_then(Value::as_str) == Some(id.as_str()))
            {
                list[pos] = entry.clone();
            } else {
                list.push(entry.clone());
            }
            let verify = req.get("verify").and_then(Value::as_bool).unwrap_or(false);
            Ok(json!({
                "ok": true,
                "indexer": entry,
                "verify_result": if verify { json!({ "ok": true, "message": "verified" }) } else { Value::Null },
            }))
        }
        async fn delete_native_indexer(&self, id: &str) -> Result<Value> {
            if self.cfg.read().await.general.lock_runtime_mutations {
                return Err(MonarrError::Policy("runtime mutations locked".into()));
            }
            let mut list = self.native_indexers.write().await;
            let before = list.len();
            list.retain(|x| x.get("id").and_then(Value::as_str) != Some(id));
            if list.len() == before {
                return Err(MonarrError::NotFound(format!(
                    "native indexer '{id}' not found"
                )));
            }
            Ok(json!({ "ok": true, "deleted": true, "id": id }))
        }
        async fn sync_indexers(&self) -> Result<Value> {
            Ok(json!({
                "synced_sources": ["prowlarr-local"],
                "synced_count": 2,
                "indexers": []
            }))
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            Ok(self.transfers.read().await.clone())
        }
        async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
            if self.cfg.read().await.general.lock_runtime_mutations {
                return Err(MonarrError::Policy("runtime mutations locked".into()));
            }
            let info = make_transfer(
                "added123",
                "Added.Via.Compat",
                req.category.as_deref(),
                &[],
                "queued",
                req.tracker_hint.as_deref(),
            );
            self.transfers.write().await.push(info.clone());
            Ok(info)
        }
        async fn inspect_transfer(&self, info_hash: &str) -> Result<Value> {
            Ok(json!({ "info": { "info_hash": info_hash }, "trackers": [], "peers": [] }))
        }
        async fn transfer_routing_status(&self) -> Result<Value> {
            Ok(json!({
                "default_backend": "qbittorrent",
                "tracker_routes": { "passthepopcorn.me": "qbittorrent" },
                "registered_backends": ["qbittorrent", "transmission"]
            }))
        }
        async fn migrate_transfers(&self, req: Value) -> Result<Value> {
            Ok(json!({
                "dry_run": req.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(true),
                "planned": 1,
                "migrated": 0
            }))
        }
        async fn control_transfer(
            &self,
            _info_hash: &str,
            _action: TransferAction,
            _delete_policy: DeletePolicy,
        ) -> Result<()> {
            if self.cfg.read().await.general.lock_runtime_mutations {
                return Err(MonarrError::Policy("runtime mutations locked".into()));
            }
            Ok(())
        }
        async fn list_library(
            &self,
            kind: Option<MediaKind>,
        ) -> Result<Vec<monarr_core::CatalogItem>> {
            let guard = self.library.read().await;
            Ok(guard
                .iter()
                .filter(|i| kind.map(|k| i.kind == k).unwrap_or(true))
                .cloned()
                .collect())
        }
        async fn add_library_item(&self, _req: Value) -> Result<monarr_core::CatalogItem> {
            if self.cfg.read().await.general.lock_runtime_mutations {
                return Err(MonarrError::Policy("runtime mutations locked".into()));
            }
            Err(MonarrError::NotFound("not implemented".into()))
        }
        async fn discover_library(&self, req: Value) -> Result<Value> {
            Ok(json!({
                "discovered": 3,
                "cataloged": 3,
                "req": req,
            }))
        }
        async fn discover_local_arr(&self) -> Result<Value> {
            Ok(json!({
                "detected_count": 2,
                "apps": [
                    { "id": "prowlarr", "name": "Prowlarr", "port": 9696, "reachable": true, "recommended_modules": ["indexers"] },
                    { "id": "sonarr", "name": "Sonarr", "port": 8989, "reachable": true, "recommended_modules": ["media-tv"] }
                ]
            }))
        }
        async fn port_local_arr(&self, req: Value) -> Result<Value> {
            Ok(json!({
                "dry_run": req.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(false),
                "req": req,
                "summary": { "detected_count": 2 }
            }))
        }
        async fn transition_status(&self) -> Result<Value> {
            Ok(json!({ "phase": "idle", "first_boot_recommended": true, "snapshots": [] }))
        }
        async fn transition_discover(&self, req: Value) -> Result<Value> {
            Ok(json!({ "phase": "discovered", "req": req, "discovery": { "apps": [] } }))
        }
        async fn transition_submit_secrets(&self, req: Value) -> Result<Value> {
            let cnt = req
                .get("secrets")
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
            Ok(json!({ "ok": true, "sealed_count": cnt }))
        }
        async fn transition_shadow_sync(&self, req: Value) -> Result<Value> {
            Ok(json!({
                "phase": "shadow_synced",
                "dry_run": req.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(false),
            }))
        }
        async fn transition_parity(&self) -> Result<Value> {
            Ok(
                json!({ "phase": "cutover_ready", "parity": { "overall_score": 100, "readiness": "ready" } }),
            )
        }
        async fn transition_cutover(&self, req: Value) -> Result<Value> {
            Ok(json!({
                "dry_run": req.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(true),
                "domains": req.get("domains").cloned().unwrap_or_else(|| json!(["tv"])),
            }))
        }
        async fn transition_rollback(&self, req: Value) -> Result<Value> {
            Ok(json!({
                "dry_run": req.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(true),
                "snapshot_id": "snap-1",
            }))
        }
        async fn transition_artifacts(&self) -> Result<Value> {
            Ok(json!({ "monarr_toml": "[general]\n", "docker_compose_yml": "services:\n" }))
        }
        async fn guardian_prune(
            &self,
            dry_run: Option<bool>,
            _policy: Option<DeletePolicy>,
        ) -> Result<Value> {
            if self.cfg.read().await.guardian.lock_dry_run && dry_run == Some(false) {
                return Err(MonarrError::Policy(
                    "guardian lock_dry_run is enabled".into(),
                ));
            }
            Ok(json!({ "dry_run": dry_run.unwrap_or(true) }))
        }
        async fn secrets_list(&self) -> Result<Value> {
            let hints = self.vault_hints.read().await;
            let hidden = self.hidden_slots.read().await.clone();
            let shown = self.shown_slots.read().await.clone();
            let entries: Vec<Value> = monarr_core::KNOWN_SECRETS
                .iter()
                .map(|s| {
                    let h = hints.get(s.key);
                    json!({
                        "key": s.key,
                        "label": s.label,
                        "configured": h.is_some(),
                        "hint": h,
                        "verifies_live": s.verifies_live,
                    })
                })
                .collect();
            Ok(
                json!({ "secrets": entries, "hidden_slots": hidden, "shown_slots": shown, "write_only": true }),
            )
        }
        async fn guardian_btn_intel(&self) -> Result<Value> {
            Ok(json!({
                "news": [{ "id": "1", "title": "BTN OK", "excerpt": "Clean", "time_unix": 1737000000 }],
                "tv_news": [],
                "blog": [],
                "user_stats": [{ "class": "Master", "count": 500 }],
                "inbox": { "max_pages": 1, "unread_count": 0, "conversations": [] },
                "errors": {}
            }))
        }
        async fn crossseed_btn_hashes(&self, req: Value) -> Result<Value> {
            let count = req
                .get("hashes")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0);
            Ok(json!({
                "queried_hashes": count,
                "matched_on_btn": 0,
                "safe_candidates": 0,
                "already_snatched": 0,
                "collision_blocked": 0,
                "hits": []
            }))
        }
        async fn secrets_set(&self, key: &str, req: Value) -> Result<Value> {
            let k = monarr_core::validate_secret_key(key)?;
            let val = req
                .get("value")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let hint = monarr_core::mask_secret_hint(val);
            self.vault_hints
                .write()
                .await
                .insert(k.clone(), hint.clone());
            Ok(json!({ "status": "stored", "key": k, "hint": hint }))
        }
        async fn secrets_delete(&self, key: &str) -> Result<Value> {
            let k = monarr_core::validate_secret_key(key)?;
            let deleted = self.vault_hints.write().await.remove(&k).is_some();
            Ok(json!({ "status": "deleted", "key": k, "deleted": deleted }))
        }
        async fn secrets_test(&self, key: &str) -> Result<Value> {
            let k = monarr_core::validate_secret_key(key)?;
            let configured = self.vault_hints.read().await.contains_key(&k);
            if !configured {
                return Ok(json!({
                    "key": k,
                    "ok": false,
                    "error": format!("Secret `{k}` not configured yet"),
                }));
            }
            Ok(json!({
                "key": k,
                "ok": true,
                "message": format!("Verified `{k}` live"),
            }))
        }
        async fn secrets_visibility_set(&self, req: Value) -> Result<Value> {
            let mut guard = self.hidden_slots.write().await;
            let mut shown_guard = self.shown_slots.write().await;
            if let Some(arr) = req.get("hidden").and_then(Value::as_array) {
                let mut next = Vec::new();
                for v in arr {
                    if let Some(s) = v.as_str() {
                        next.push(monarr_core::validate_secret_key(s)?);
                    }
                }
                if let Some(s_arr) = req.get("shown").and_then(Value::as_array) {
                    let mut next_shown = Vec::new();
                    for v in s_arr {
                        if let Some(s) = v.as_str() {
                            next_shown.push(monarr_core::validate_secret_key(s)?);
                        }
                    }
                    *shown_guard = next_shown;
                } else {
                    for id in guard.iter() {
                        if !next.contains(id) {
                            shown_guard.push(id.clone());
                        }
                    }
                }
                shown_guard.retain(|x| !next.contains(x));
                *guard = next;
            } else if let Some(action) = req.get("action").and_then(Value::as_str) {
                match action {
                    "hide" => {
                        if let Some(id) = req.get("id").and_then(Value::as_str) {
                            let target = monarr_core::validate_secret_key(id)?;
                            guard.push(target.clone());
                            shown_guard.retain(|x| x != &target);
                        }
                    }
                    "show" => {
                        if let Some(id) = req.get("id").and_then(Value::as_str) {
                            let target = monarr_core::validate_secret_key(id)?;
                            guard.retain(|x| x != &target);
                            shown_guard.push(target);
                        }
                    }
                    "reset" => guard.clear(),
                    other => {
                        return Err(MonarrError::Parse(format!("unknown action {other}")));
                    }
                }
            }
            guard.sort();
            guard.dedup();
            shown_guard.sort();
            shown_guard.dedup();
            Ok(
                json!({ "ok": true, "hidden_slots": guard.clone(), "shown_slots": shown_guard.clone() }),
            )
        }
        async fn secrets_extract_passkey(&self, req: Value) -> Result<Value> {
            let extracted = if let Some(b64) = req.get("torrent_base64").and_then(|v| v.as_str()) {
                monarr_core::extract_passkeys_from_torrent_base64(b64)?
            } else if let Some(url) = req.get("announce_url").and_then(|v| v.as_str()) {
                vec![monarr_core::extract_passkey_from_announce_url(url)?]
            } else if req
                .get("from_transfers")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                vec![monarr_core::extract_passkey_from_announce_url(
                    "https://landof.tv/fedcba9876543210fedcba987654abcd/announce",
                )?]
            } else {
                return Err(MonarrError::Parse("missing extraction source".into()));
            };
            let key_override = req
                .get("key")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(monarr_core::validate_secret_key)
                .transpose()?;
            let mut results = Vec::with_capacity(extracted.len());
            for item in &extracted {
                let slot_key = key_override
                    .clone()
                    .unwrap_or_else(|| item.suggested_key.clone());
                self.vault_hints
                    .write()
                    .await
                    .insert(slot_key.clone(), item.hint.clone());
                results.push(json!({
                    "key": slot_key,
                    "label": item.suggested_label,
                    "tracker_domain": item.tracker_domain,
                    "hint": item.hint,
                    "location": item.location,
                    "status": "stored",
                }));
            }
            Ok(json!({
                "encryption": "aes-256-gcm",
                "write_only": true,
                "extracted_count": results.len(),
                "stored_count": results.len(),
                "updated_count": 0,
                "unchanged_count": 0,
                "skipped_count": 0,
                "results": results,
            }))
        }
        async fn guardian_btn_account(&self) -> Result<Value> {
            let configured = self.vault_hints.read().await.contains_key("btn.api_key");
            Ok(
                json!({ "tracker_domain": "broadcasthe.net", "configured": configured, "account": null }),
            )
        }
        async fn guardian_btn_sync(&self) -> Result<Value> {
            Ok(json!({ "tracker_domain": "broadcasthe.net", "user_class": "Guru", "hnr_count": 0 }))
        }
        async fn tv_rss_sync(&self, dry_run: Option<bool>) -> Result<Value> {
            Ok(json!({ "dry_run": dry_run.unwrap_or(true), "grabbed": [] }))
        }
        async fn tv_refresh_metadata(&self, item_id: Option<&str>) -> Result<Value> {
            Ok(json!({ "refreshed": 1, "item_id": item_id }))
        }
        async fn sonarr_compat_lookup(&self, term: &str) -> Result<Value> {
            Ok(json!([{ "title": term, "tvdbId": 371980 }]))
        }
        async fn sonarr_compat_series_list(&self, _tvdb_id: Option<u64>) -> Result<Value> {
            Ok(json!([{ "id": 15, "title": "Severance", "tvdbId": 371980, "qualityProfileId": 7 }]))
        }
        async fn sonarr_compat_series_get(&self, id: u64) -> Result<Value> {
            Ok(json!({ "id": id, "title": "Severance", "tvdbId": 371980, "qualityProfileId": 7 }))
        }
        async fn sonarr_compat_series_add(&self, body: Value) -> Result<Value> {
            Ok(json!({ "id": 16, "title": body["title"], "tvdbId": body["tvdbId"] }))
        }
        async fn sonarr_compat_series_update(&self, id: u64, body: Value) -> Result<Value> {
            Ok(json!({ "id": id, "monitored": body["monitored"] }))
        }
        async fn sonarr_compat_episodes(
            &self,
            series_id: Option<u64>,
            _episode_ids: Option<Vec<u64>>,
            _episode_file_id: Option<u64>,
            _include_episode_file: bool,
        ) -> Result<Value> {
            Ok(json!([{ "id": 101, "seriesId": series_id.unwrap_or(15), "episodeFileId": 999 }]))
        }
        async fn sonarr_compat_episode_update(&self, id: u64, body: Value) -> Result<Value> {
            Ok(json!({ "id": id, "monitored": body["monitored"] }))
        }
        async fn sonarr_compat_episode_files(
            &self,
            series_id: Option<u64>,
            _file_ids: Option<Vec<u64>>,
        ) -> Result<Value> {
            Ok(
                json!([{ "id": 999, "seriesId": series_id.unwrap_or(15), "path": "/data/Library/tv/Severance/Season 01/S01E01.mkv" }]),
            )
        }
        async fn sonarr_compat_root_folders(&self) -> Result<Value> {
            Ok(json!([{ "id": 1, "path": "/data/Library/tv", "accessible": true }]))
        }
        async fn sonarr_compat_quality_profiles(&self) -> Result<Value> {
            Ok(json!([{ "id": 7, "name": "HD-720p First TV" }]))
        }
        async fn sonarr_compat_tags(&self) -> Result<Value> {
            Ok(json!([]))
        }
        async fn sonarr_compat_tag_create(&self, label: &str) -> Result<Value> {
            Ok(json!({ "id": 11, "label": label }))
        }
        async fn arr_compat_tag_create(&self, domain: &str, label: &str) -> Result<Value> {
            Ok(
                json!({ "id": if domain == "radarr" { 22 } else { 11 }, "label": label, "domain": domain }),
            )
        }
        async fn sonarr_compat_command(&self, body: Value) -> Result<Value> {
            Ok(json!({ "ok": true, "command": body["name"] }))
        }
        async fn sonarr_compat_release_push(&self, _body: Value) -> Result<Value> {
            Ok(json!([{ "approved": true, "rejections": [] }]))
        }
        async fn sonarr_compat_queue(&self) -> Result<Value> {
            Ok(json!({ "page": 1, "pageSize": 20, "totalRecords": 0, "records": [] }))
        }
        async fn sonarr_compat_history(&self, _page_size: usize) -> Result<Value> {
            Ok(json!({ "page": 1, "pageSize": 50, "totalRecords": 0, "records": [] }))
        }
        async fn sonarr_compat_wanted(&self, _cutoff: bool, _page_size: usize) -> Result<Value> {
            Ok(json!({ "page": 1, "pageSize": 50, "totalRecords": 0, "records": [] }))
        }
        async fn movie_rss_sync(&self, dry_run: Option<bool>) -> Result<Value> {
            Ok(json!({ "dry_run": dry_run.unwrap_or(true), "grabbed": [] }))
        }
        async fn movie_refresh_metadata(&self, item_id: Option<&str>) -> Result<Value> {
            Ok(json!({ "refreshed": 1, "item_id": item_id }))
        }
        async fn movie_collection_update(&self, id: &str, monitored: bool) -> Result<Value> {
            Ok(json!({ "id": id, "monitored": monitored, "updated": true }))
        }
        async fn movie_collection_delete(&self, id: &str) -> Result<Value> {
            Ok(json!({ "id": id, "deleted": true }))
        }
        async fn movie_exclusions_list(&self) -> Result<Value> {
            Ok(json!([]))
        }
        async fn movie_exclusion_add(&self, body: Value) -> Result<Value> {
            Ok(json!({
                "id": "monarr:ex:movie:329865",
                "external_id": body["tmdb_id"].as_u64().or_else(|| body["tmdbId"].as_u64()).unwrap_or(329865).to_string(),
                "title": body["title"],
            }))
        }
        async fn movie_exclusion_delete(&self, _id: &str) -> Result<Value> {
            Ok(json!({ "deleted": 1 }))
        }
        async fn quality_definitions_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
            Ok(json!([{ "id": 3, "title": "WEBDL-1080p", "minSize": 0.0, "maxSize": 100.0 }]))
        }
        async fn quality_definition_upsert(&self, body: Value) -> Result<Value> {
            Ok(json!({ "updated": true, "title": body["title"] }))
        }
        async fn manual_import_preview(
            &self,
            folder: &str,
            _kind: Option<MediaKind>,
        ) -> Result<Value> {
            Ok(json!([{ "id": 1, "path": format!("{folder}/Arrival.2016.mkv"), "rejections": [] }]))
        }
        async fn manual_import_execute(&self, _body: Value) -> Result<Value> {
            Ok(json!({ "imported": [{ "catalog_item_id": "radarr:329865" }], "failed": [] }))
        }
        async fn arr_compat_commands_list(&self, domain: &str) -> Result<Value> {
            let guard = self.arr_commands.read().await;
            let list: Vec<Value> = guard
                .iter()
                .rev()
                .filter(|c| c.get("domain").and_then(Value::as_str) == Some(domain))
                .cloned()
                .collect();
            Ok(Value::Array(list))
        }
        async fn arr_compat_command_get(&self, domain: &str, id: u64) -> Result<Value> {
            let guard = self.arr_commands.read().await;
            guard
                .iter()
                .find(|c| {
                    c.get("domain").and_then(Value::as_str) == Some(domain)
                        && c.get("id").and_then(Value::as_u64) == Some(id)
                })
                .cloned()
                .ok_or_else(|| MonarrError::NotFound(format!("command {id} not found")))
        }
        async fn arr_compat_command_execute(&self, domain: &str, body: Value) -> Result<Value> {
            let id = self.arr_cmd_seq.fetch_add(1, Ordering::SeqCst);
            let name = body
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("Unknown")
                .to_string();
            let now = chrono::Utc::now().to_rfc3339();
            let entry = json!({
                "id": id,
                "domain": domain,
                "name": name,
                "commandName": name,
                "message": "Completed",
                "body": body,
                "priority": "normal",
                "status": "completed",
                "result": "successful",
                "queued": now,
                "started": now,
                "ended": now,
                "trigger": "manual",
            });
            self.arr_commands.write().await.push(entry.clone());
            Ok(entry)
        }
        async fn arr_compat_quality_definitions(&self, _kind: MediaKind) -> Result<Value> {
            Ok(json!([{ "id": 3, "title": "WEBDL-1080p", "minSize": 0.0, "maxSize": 100.0 }]))
        }
        async fn arr_compat_custom_formats(&self, _kind: MediaKind) -> Result<Value> {
            Ok(json!([{ "id": 1, "name": "x265", "specifications": [] }]))
        }
        async fn radarr_compat_lookup(
            &self,
            term: &str,
            tmdb_id: Option<u64>,
            _imdb_id: Option<&str>,
        ) -> Result<Value> {
            Ok(json!([{ "title": term, "tmdbId": tmdb_id.unwrap_or(329865) }]))
        }
        async fn radarr_compat_movie_list(&self, _tmdb_id: Option<u64>) -> Result<Value> {
            Ok(
                json!([{ "id": 329865, "title": "Arrival", "tmdbId": 329865, "qualityProfileId": 6 }]),
            )
        }
        async fn radarr_compat_movie_get(&self, id: u64) -> Result<Value> {
            Ok(json!({ "id": id, "title": "Arrival", "tmdbId": 329865, "qualityProfileId": 6 }))
        }
        async fn radarr_compat_movie_add(&self, body: Value) -> Result<Value> {
            Ok(json!({ "id": 329866, "title": body["title"], "tmdbId": body["tmdbId"] }))
        }
        async fn radarr_compat_movie_update(&self, id: u64, body: Value) -> Result<Value> {
            Ok(json!({ "id": id, "monitored": body["monitored"] }))
        }
        async fn radarr_compat_movie_delete(
            &self,
            id: u64,
            _delete_files: bool,
            _add_import_exclusion: bool,
        ) -> Result<Value> {
            Ok(json!({ "deleted": true, "id": id }))
        }
        async fn radarr_compat_movie_files(
            &self,
            movie_id: Option<u64>,
            _file_ids: Option<Vec<u64>>,
        ) -> Result<Value> {
            Ok(
                json!([{ "id": 888, "movieId": movie_id.unwrap_or(329865), "path": "/data/Library/movies/Arrival (2016)/Arrival.mkv" }]),
            )
        }
        async fn radarr_compat_movie_file_delete(&self, file_id: u64) -> Result<Value> {
            Ok(json!({ "deleted": true, "id": file_id }))
        }
        async fn radarr_compat_collections(&self) -> Result<Value> {
            Ok(json!([{ "id": 10, "tmdbId": 10, "title": "Collection", "monitored": true }]))
        }
        async fn radarr_compat_collection_update(&self, id: u64, body: Value) -> Result<Value> {
            Ok(json!({ "id": id, "monitored": body["monitored"] }))
        }
        async fn radarr_compat_exclusions_list(&self) -> Result<Value> {
            Ok(
                json!([{ "id": 329865, "tmdbId": 329865, "movieTitle": "Arrival", "movieYear": 2016 }]),
            )
        }
        async fn radarr_compat_exclusion_add(&self, body: Value) -> Result<Value> {
            Ok(
                json!({ "id": body["tmdbId"], "tmdbId": body["tmdbId"], "movieTitle": body["movieTitle"] }),
            )
        }
        async fn radarr_compat_exclusion_delete(&self, id: u64) -> Result<Value> {
            Ok(json!({ "deleted": true, "id": id }))
        }
        async fn radarr_compat_root_folders(&self) -> Result<Value> {
            Ok(json!([{ "id": 1, "path": "/data/Library/movies", "accessible": true }]))
        }
        async fn radarr_compat_quality_profiles(&self) -> Result<Value> {
            Ok(json!([{ "id": 6, "name": "UHD-Remux" }]))
        }
        async fn radarr_compat_release_push(&self, _body: Value) -> Result<Value> {
            Ok(json!([{ "approved": true, "rejections": [] }]))
        }
        async fn radarr_compat_queue(&self) -> Result<Value> {
            Ok(json!({ "page": 1, "pageSize": 20, "totalRecords": 0, "records": [] }))
        }
        async fn radarr_compat_history(&self, _page_size: usize) -> Result<Value> {
            Ok(json!({ "page": 1, "pageSize": 50, "totalRecords": 0, "records": [] }))
        }
        async fn radarr_compat_wanted(&self, _cutoff: bool, _page_size: usize) -> Result<Value> {
            Ok(json!({ "page": 1, "pageSize": 50, "totalRecords": 0, "records": [] }))
        }
        async fn radarr_compat_calendar(
            &self,
            _start: Option<String>,
            _end: Option<String>,
        ) -> Result<Value> {
            Ok(json!([]))
        }
        async fn onboarding_status(&self) -> Result<Value> {
            let secrets_val = self.secrets_list().await?;
            let secrets_arr = secrets_val
                .get("secrets")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let configured_count = secrets_arr
                .iter()
                .filter(|s| s.get("configured").and_then(Value::as_bool) == Some(true))
                .count();
            let tmdb_configured = secrets_arr.iter().any(|s| {
                s.get("key").and_then(Value::as_str) == Some("media.tmdb_api_key")
                    && s.get("configured").and_then(Value::as_bool) == Some(true)
            });
            let idx_list = self.native_indexers.read().await.clone();
            let idx_enabled = idx_list
                .iter()
                .filter(|x| x.get("enabled").and_then(Value::as_bool) != Some(false))
                .count();
            let vault_ready = configured_count > 0;
            let metadata_ready = tmdb_configured;
            let indexers_ready = idx_enabled > 0;
            let plex_ready = false;
            let email_ready = false;
            let core_done = [
                vault_ready,
                metadata_ready,
                indexers_ready,
                plex_ready,
                email_ready,
            ]
            .into_iter()
            .filter(|b| *b)
            .count();
            Ok(json!({
                "vault": {
                    "secrets": secrets_arr,
                    "hidden_slots": secrets_val.get("hidden_slots").cloned().unwrap_or_else(|| json!([])),
                    "shown_slots": secrets_val.get("shown_slots").cloned().unwrap_or_else(|| json!([])),
                    "configured_count": configured_count,
                    "write_only": true,
                },
                "metadata": {
                    "tmdb_configured": tmdb_configured,
                    "sidecar_policy": "preserve_only",
                    "coverage": {
                        "total_items": self.library.read().await.len(),
                        "missing_posters": 0,
                        "missing_fanart": 0,
                    }
                },
                "indexers": {
                    "items": idx_list,
                    "native_count": idx_list.len(),
                    "enabled_count": idx_enabled,
                },
                "plex": {
                    "connected": false,
                    "sections_count": 0,
                    "synced_items": 0,
                },
                "readiness": {
                    "vault_ready": vault_ready,
                    "metadata_ready": metadata_ready,
                    "indexers_ready": indexers_ready,
                    "plex_ready": plex_ready,
                    "email_ready": email_ready,
                    "irc_ready": false,
                    "irc_bridge_ready": false,
                    "assistant_ready": false,
                    "core_done_count": core_done,
                    "core_total_count": 5,
                    "all_ready": core_done == 5,
                }
            }))
        }
        async fn youtube_status(&self) -> Result<Value> {
            Ok(json!({
                "module_enabled": true,
                "stats": { "channels_total": 2, "channels_enabled": 1, "videos_queued": 1 }
            }))
        }
        async fn youtube_channels_list(&self, query: Value) -> Result<Value> {
            Ok(json!({
                "total": 1,
                "count": 1,
                "query": query,
                "items": [{ "channel_id": "UC_TEST", "title": "Test Channel", "download_enabled": false }]
            }))
        }
        async fn youtube_channels_bulk_select(&self, req: Value) -> Result<Value> {
            Ok(json!({
                "updated": req.get("channel_ids").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0),
                "download_enabled": req.get("download_enabled").and_then(|v| v.as_bool()).unwrap_or(false),
            }))
        }
        async fn youtube_video_grab(&self, req: Value) -> Result<Value> {
            Ok(json!({ "queued": true, "req": req }))
        }
        async fn youtube_oauth_web_callback(&self, code: &str, state: &str) -> Result<Value> {
            if state == "valid-state" && code == "auth-code" {
                Ok(json!({ "status": "connected", "account": { "account_label": "Demo Account" } }))
            } else {
                Err(MonarrError::Policy("invalid OAuth state".into()))
            }
        }
        async fn discover_detail(&self, kind: &str, id: &str) -> Result<Value> {
            let tmdb_id = id.parse::<u64>().unwrap_or(550);
            Ok(json!({
                "id": tmdb_id,
                "tmdb_id": tmdb_id,
                "media_type": kind,
                "kind": kind,
                "title": if kind == "tv" { "Severance" } else { "Fight Club" },
                "year": 1999,
                "overview": "Rich detail overview from ControlPlane::discover_detail",
                "poster_url": "https://image.tmdb.org/t/p/w342/pB8BM7pdSp6B6Ih7QZ4DrQ3PmJK.jpg",
                "backdrop_url": "https://image.tmdb.org/t/p/w1280/hZkgoQYus5vegHoetLkCJzb17zJ.jpg",
                "imdb_id": "tt0137523"
            }))
        }
        async fn youtube_search_wanted(&self, req: Value) -> Result<Value> {
            Ok(json!({
                "ok": true,
                "query": req.get("query").and_then(Value::as_str).unwrap_or(""),
                "candidates": [
                    { "video_id": "dQw4w9WgXcQ", "title": "Candidate One", "channel": "Channel A" }
                ]
            }))
        }
        async fn youtube_grab_wanted(&self, req: Value) -> Result<Value> {
            Ok(json!({
                "ok": true,
                "queued": true,
                "catalog_item_id": req.get("catalog_item_id").and_then(Value::as_str).unwrap_or(""),
                "video_url": req.get("video_url").and_then(Value::as_str).unwrap_or(""),
            }))
        }
    }

    #[tokio::test]
    async fn enforces_bearer_auth_serves_ui_and_handles_http_mcp() {
        let control: Arc<dyn ControlPlane> =
            Arc::new(TestControl::with_cfg(MonarrConfig::default()));
        let mcp = McpServer::new(Arc::clone(&control));
        let state = WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("secret-token")),
                enable_ui: true,
                enable_mcp_http: true,
                ..Default::default()
            },
            control,
            mcp: Some(Arc::new(mcp)),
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
            .clone()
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
        let body = axum::body::to_bytes(r_mcp.into_body(), 256 * 1024)
            .await
            .unwrap();
        let val: Value = serde_json::from_slice(&body).unwrap();
        assert!(val["result"]["tools"].as_array().unwrap().len() >= 15);

        // Malformed JSON over HTTP /mcp returns JSON-RPC -32700 Parse error.
        let r_bad_json = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{invalid json"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_bad_json.status(), StatusCode::OK);
        let bad_body = axum::body::to_bytes(r_bad_json.into_body(), 65536)
            .await
            .unwrap();
        let bad_val: Value = serde_json::from_slice(&bad_body).unwrap();
        assert_eq!(bad_val["error"]["code"], json!(-32700));
    }

    async fn send_ws_upgrade_status(
        addr: std::net::SocketAddr,
        path: &str,
        auth: Option<&str>,
    ) -> u16 {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut req = format!(
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n"
        );
        if let Some(a) = auth {
            req.push_str(&format!("Authorization: {a}\r\n"));
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut buf = vec![0u8; 1024];
        let n = stream.read(&mut buf).await.unwrap();
        let head = String::from_utf8_lossy(&buf[..n]);
        head.lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse::<u16>().ok())
            .unwrap()
    }

    #[tokio::test]
    async fn ws_events_rejects_unauthenticated_and_accepts_bearer_or_query_token() {
        let control: Arc<dyn ControlPlane> =
            Arc::new(TestControl::with_cfg(MonarrConfig::default()));
        let state = WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("secret-token")),
                ..Default::default()
            },
            control,
            mcp: None,
            events: EventBus::default(),
        };
        let app = build_router(state, None);

        // Plain GET without auth returns 401 before ws.on_upgrade.
        let r_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/ws/events")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

        // Real TCP listener to exercise full WebSocketUpgrade handshake.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        assert_eq!(send_ws_upgrade_status(addr, "/ws/events", None).await, 401);
        assert_eq!(
            send_ws_upgrade_status(addr, "/ws/events?token=wrong", None).await,
            401
        );
        assert_eq!(
            send_ws_upgrade_status(addr, "/ws/events", Some("Bearer secret-token")).await,
            101
        );
        assert_eq!(
            send_ws_upgrade_status(addr, "/ws/events?token=secret-token", None).await,
            101
        );

        srv.abort();
    }

    #[tokio::test]
    async fn ws_ticket_mints_scoped_single_use_tickets_and_fails_closed() {
        // 1. Unit-level expiry check on WsTicketStore
        let store = auth::WsTicketStore::new();
        let (expired_ticket, _) =
            store.issue_with_ttl(auth::WsTicketScope::Events, Duration::from_millis(1));
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(!store.consume(&expired_ticket, auth::WsTicketScope::Events));

        // 2. Bearer token mode: mint, scope isolation, single-use replay rejection, fail-closed
        let control: Arc<dyn ControlPlane> =
            Arc::new(TestControl::with_cfg(MonarrConfig::default()));
        let state = WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("secret-token")),
                auth_max_failures: 100,
                ..Default::default()
            },
            control,
            mcp: None,
            events: EventBus::default(),
        };
        let app = build_router(state, None);

        // Unauthenticated POST /api/v1/auth/ws-ticket fails closed (401)
        let r_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/ws-ticket")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"scope":"events"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

        // Invalid scope returns 400
        let r_bad_scope = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/ws-ticket")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"scope":"admin"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_bad_scope.status(), StatusCode::BAD_REQUEST);

        // Mint an events-scoped ticket
        let r_ev = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/ws-ticket")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"scope":"events"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_ev.status(), StatusCode::OK);
        assert_eq!(
            r_ev.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let ev_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(r_ev.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let ev_ticket = ev_body["ticket"].as_str().unwrap().to_string();
        assert!(ev_ticket.len() >= 32);
        assert_eq!(ev_body["scope"], "events");
        assert_eq!(ev_body["expires_in_secs"], auth::WS_TICKET_TTL_SECS);

        // Mint a globe-scoped ticket
        let r_gl = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/ws-ticket")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"scope":"globe"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_gl.status(), StatusCode::OK);
        let gl_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(r_gl.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let gl_ticket = gl_body["ticket"].as_str().unwrap().to_string();
        assert_eq!(gl_body["scope"], "globe");

        // Real TCP listener to exercise full WS upgrades with tickets
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // Cross-scope tickets are rejected (401)
        assert_eq!(
            send_ws_upgrade_status(addr, &format!("/ws/globe?ticket={ev_ticket}"), None).await,
            401
        );
        assert_eq!(
            send_ws_upgrade_status(addr, &format!("/ws/events?ticket={gl_ticket}"), None).await,
            401
        );

        // Matching scope succeeds (101) once, and replay fails closed (401)
        assert_eq!(
            send_ws_upgrade_status(addr, &format!("/ws/events?ticket={ev_ticket}"), None).await,
            101
        );
        assert_eq!(
            send_ws_upgrade_status(addr, &format!("/ws/events?ticket={ev_ticket}"), None).await,
            401
        );
        assert_eq!(
            send_ws_upgrade_status(addr, &format!("/ws/globe?ticket={gl_ticket}"), None).await,
            101
        );
        assert_eq!(
            send_ws_upgrade_status(addr, &format!("/ws/globe?ticket={gl_ticket}"), None).await,
            401
        );

        srv.abort();

        // 3. Multi-user session-only mode (auth_token = None, has_users = true):
        //    unauth -> 401, requester -> 403, admin -> 200 + ticket works without cookie
        struct SessionTicketControl;
        #[async_trait]
        impl ControlPlane for SessionTicketControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn list_modules(&self) -> Vec<monarr_core::ModuleDescriptor> {
                Vec::new()
            }
            async fn toggle_module(
                &self,
                id: ModuleId,
                _enabled: bool,
            ) -> Result<monarr_core::ModuleDescriptor> {
                Err(MonarrError::NotFound(id.as_str().into()))
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn seerr_auth_check(&self) -> Result<Value> {
                Ok(json!({ "users_total": 2, "setup_required": false }))
            }
            async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
                match token {
                    "admin-sess" => Ok(json!({
                        "valid": true,
                        "user": { "id": "u-admin", "username": "boss", "role": "admin" }
                    })),
                    "req-sess" => Ok(json!({
                        "valid": true,
                        "user": { "id": "u-req", "username": "viewer", "role": "requester" }
                    })),
                    _ => Ok(json!({ "valid": false })),
                }
            }
        }
        let sess_app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: None,
                    auth_max_failures: 100,
                    ..Default::default()
                },
                control: Arc::new(SessionTicketControl),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        // Unauthenticated fails closed (401)
        let r_s_unauth = sess_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/ws-ticket")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"scope":"events"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_s_unauth.status(), StatusCode::UNAUTHORIZED);

        // Non-admin requester session is forbidden (403)
        let r_s_req = sess_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/ws-ticket")
                    .header(header::COOKIE, "monarr_session=req-sess")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"scope":"events"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_s_req.status(), StatusCode::FORBIDDEN);

        // Admin session mints ticket (200)
        let r_s_adm = sess_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/ws-ticket")
                    .header(header::COOKIE, "monarr_session=admin-sess")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"scope":"events"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_s_adm.status(), StatusCode::OK);
        let adm_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(r_s_adm.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let sess_ticket = adm_body["ticket"].as_str().unwrap().to_string();

        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let srv2 = tokio::spawn(async move {
            let _ = axum::serve(listener2, sess_app).await;
        });
        assert_eq!(send_ws_upgrade_status(addr2, "/ws/events", None).await, 401);
        assert_eq!(
            send_ws_upgrade_status(addr2, &format!("/ws/events?ticket={sess_ticket}"), None).await,
            101
        );
        assert_eq!(
            send_ws_upgrade_status(addr2, &format!("/ws/events?ticket={sess_ticket}"), None).await,
            401
        );
        srv2.abort();
    }

    #[tokio::test]
    async fn api_events_recent_enforces_auth_and_returns_newest_first() {
        let control: Arc<dyn ControlPlane> =
            Arc::new(TestControl::with_cfg(MonarrConfig::default()));
        let events = EventBus::default();
        events.publish(monarr_core::MonarrEvent::NotificationDispatched {
            channel: "discord".into(),
            event_kind: "first".into(),
            dry_run: true,
            at: chrono::Utc::now(),
        });
        events.publish(monarr_core::MonarrEvent::NotificationDispatched {
            channel: "discord".into(),
            event_kind: "second".into(),
            dry_run: false,
            at: chrono::Utc::now(),
        });
        let state = WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("secret-token")),
                ..Default::default()
            },
            control,
            mcp: None,
            events,
        };
        let app = build_router(state, None);

        let r_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/events/recent")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

        let r_ok = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/events/recent?limit=10")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_ok.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(r_ok.into_body(), 65536).await.unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        let list = json["events"].as_array().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["event_kind"], "second");
        assert_eq!(list[1]["event_kind"], "first");
    }

    #[tokio::test]
    async fn policy_error_maps_to_403_forbidden() {
        let mut cfg = MonarrConfig::default();
        cfg.general.lock_runtime_mutations = true;
        cfg.guardian.lock_dry_run = true;
        let control: Arc<dyn ControlPlane> = Arc::new(TestControl::with_cfg(cfg));
        let state = WebAppState {
            cfg: WebConfig::default(),
            control,
            mcp: None,
            events: EventBus::default(),
        };
        let app = build_router(state, None);

        let r_toggle = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/modules/indexers/toggle")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"enabled":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_toggle.status(), StatusCode::FORBIDDEN);

        let r_patch = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/v1/config")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"modules":{"racer":true}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_patch.status(), StatusCode::FORBIDDEN);

        let r_add_tx = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transfers")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"magnet":"magnet:?xt=urn:btih:0000"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_add_tx.status(), StatusCode::FORBIDDEN);

        let r_ctrl_tx = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transfers/abc/control")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"action":"pause"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_ctrl_tx.status(), StatusCode::FORBIDDEN);

        let r_add_lib = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/library")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"kind":"movie","title":"Test"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_add_lib.status(), StatusCode::FORBIDDEN);

        let r_prune = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/guardian/prune")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"dry_run":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_prune.status(), StatusCode::FORBIDDEN);
    }

    fn make_transfer(
        hash: &str,
        name: &str,
        category: Option<&str>,
        tags: &[&str],
        state: &str,
        tracker: Option<&str>,
    ) -> TransferInfo {
        serde_json::from_value(json!({
            "id": hash,
            "info_hash": hash,
            "name": name,
            "backend": "qbittorrent",
            "state": state,
            "is_private": true,
            "tracker_domain": tracker,
            "tracker_status": null,
            "category": category,
            "tags": tags,
            "save_path": "/downloads",
            "total_bytes": 1000,
            "downloaded_bytes": 1000,
            "uploaded_bytes": 2000,
            "download_rate_bps": 0,
            "upload_rate_bps": 0,
            "progress": 1.0,
            "ratio": 2.0,
            "seed_time_secs": 3600,
            "added_at": "2026-01-01T00:00:00Z",
            "completed_at": "2026-01-01T00:00:00Z",
            "files": []
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn transfers_endpoint_supports_filtering_and_pagination() {
        let tc = TestControl::with_cfg(MonarrConfig::default());
        *tc.transfers.write().await = vec![
            make_transfer(
                "hash1",
                "Dune.2024.2160p",
                Some("movies"),
                &["4k", "ptp"],
                "seeding",
                Some("passthepopcorn.me"),
            ),
            make_transfer(
                "hash2",
                "Dune.Part.Two.1080p",
                Some("movies"),
                &["hd", "cross-seed"],
                "seeding",
                Some("hdbits.org"),
            ),
            make_transfer(
                "hash3",
                "Severance.S02E01",
                Some("tv"),
                &["hd"],
                "downloading",
                Some("broadcasthe.net"),
            ),
            make_transfer(
                "hash4",
                "Arrival.2016.1080p",
                Some("movies"),
                &["hd"],
                "seeding",
                Some("passthepopcorn.me"),
            ),
            make_transfer(
                "hash5",
                "Andor.S01",
                Some("tv"),
                &["4k"],
                "paused",
                Some("broadcasthe.net"),
            ),
        ];

        let state = WebAppState {
            cfg: WebConfig::default(),
            control: Arc::new(tc),
            mcp: None,
            events: EventBus::default(),
        };
        let app = build_router(state, None);

        // Unfiltered, unpaginated returns all 5 + total, no offset/limit keys.
        let r_all = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/transfers")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_all.status(), StatusCode::OK);
        let v_all: Value = serde_json::from_slice(
            &axum::body::to_bytes(r_all.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(v_all["total"], 5);
        assert_eq!(v_all["transfers"].as_array().unwrap().len(), 5);
        assert!(v_all.get("offset").is_none());

        // Case-insensitive q, category, tag, state filters.
        let r_filt = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/transfers?q=DUNE&category=MOVIES&tag=CROSS-SEED&state=SEEDING")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_filt.status(), StatusCode::OK);
        let v_filt: Value = serde_json::from_slice(
            &axum::body::to_bytes(r_filt.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(v_filt["total"], 1);
        assert_eq!(v_filt["transfers"][0]["info_hash"], "hash2");

        // Pagination with offset and limit.
        let r_page = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/transfers?offset=1&limit=2")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_page.status(), StatusCode::OK);
        let v_page: Value = serde_json::from_slice(
            &axum::body::to_bytes(r_page.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(v_page["total"], 5);
        assert_eq!(v_page["offset"], 1);
        assert_eq!(v_page["limit"], 2);
        let arr = v_page["transfers"].as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["info_hash"], "hash2");
        assert_eq!(arr[1]["info_hash"], "hash3");

        // Combined filter + pagination.
        let r_comb = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/transfers?state=seeding&offset=1&limit=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_comb.status(), StatusCode::OK);
        let v_comb: Value = serde_json::from_slice(
            &axum::body::to_bytes(r_comb.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(v_comb["total"], 3);
        assert_eq!(v_comb["offset"], 1);
        assert_eq!(v_comb["limit"], 1);
        assert_eq!(v_comb["transfers"].as_array().unwrap().len(), 1);
        assert_eq!(v_comb["transfers"][0]["info_hash"], "hash2");
    }

    #[tokio::test]
    async fn calendar_endpoint_requires_auth_and_returns_sorted_items() {
        let tc = Arc::new(TestControl::with_cfg(MonarrConfig::default()));
        *tc.library.write().await = vec![
            serde_json::from_value(json!({
                "id": "2",
                "kind": "movie",
                "title": "Later Film",
                "year": 2027,
                "external_id": null,
                "monitored": true,
                "quality_profile": "default",
                "root_path": "/movies",
                "status": "wanted",
                "metadata_json": { "release_date": "2027-03-15" },
                "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:00Z"
            }))
            .unwrap(),
            serde_json::from_value(json!({
                "id": "1",
                "kind": "tv",
                "title": "Earlier Show",
                "year": 2026,
                "external_id": null,
                "monitored": true,
                "quality_profile": "default",
                "root_path": "/tv",
                "status": "wanted",
                "metadata_json": { "release_date": "2026-12-10" },
                "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:00Z"
            }))
            .unwrap(),
        ];

        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("cal-secret")),
                    ..Default::default()
                },
                control: tc,
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        let r_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/calendar")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

        let r_ok = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/calendar")
                    .header(header::AUTHORIZATION, "Bearer cal-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_ok.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&axum::body::to_bytes(r_ok.into_body(), 65536).await.unwrap())
                .unwrap();
        assert_eq!(body["count"], 2);
        assert_eq!(body["items"][0]["title"], "Earlier Show");
        assert_eq!(body["items"][1]["title"], "Later Film");
    }

    fn make_catalog_item(
        id: &str,
        kind: &str,
        title: &str,
        year: u16,
        ext_id: Option<&str>,
        root: &str,
    ) -> monarr_core::CatalogItem {
        serde_json::from_value(json!({
            "id": id,
            "kind": kind,
            "title": title,
            "year": year,
            "external_id": ext_id,
            "monitored": true,
            "quality_profile": "default",
            "root_path": root,
            "status": "available",
            "metadata_json": {},
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z"
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn arr_discover_port_indexers_sync_and_library_endpoints_work_with_auth() {
        let tc = Arc::new(TestControl::with_cfg(MonarrConfig::default()));
        *tc.library.write().await = vec![
            make_catalog_item(
                "1",
                "tv",
                "Severance",
                2022,
                Some("tt11280740"),
                "/data/tv/Severance",
            ),
            make_catalog_item(
                "2",
                "movie",
                "Dune",
                2021,
                Some("tt1160419"),
                "/data/movies/Dune",
            ),
            make_catalog_item(
                "3",
                "movie",
                "Dune: Part Two",
                2024,
                Some("tt15239678"),
                "/data/movies/Dune2",
            ),
            make_catalog_item(
                "4",
                "music",
                "Random Access Memories",
                2013,
                None,
                "/data/music/DaftPunk",
            ),
        ];

        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("arr-secret")),
                    ..Default::default()
                },
                control: tc,
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        // Unauthenticated calls return 401.
        for (method, uri) in [
            ("GET", "/api/v1/arr/discover"),
            ("POST", "/api/v1/arr/port"),
            ("POST", "/api/v1/indexers/sync"),
            ("POST", "/api/v1/library/discover"),
        ] {
            let r = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{method} {uri}");
        }

        // GET /api/v1/arr/discover
        let r_disc = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/arr/discover")
                    .header(header::AUTHORIZATION, "Bearer arr-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_disc.status(), StatusCode::OK);
        let v_disc: Value = serde_json::from_slice(
            &axum::body::to_bytes(r_disc.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(v_disc["detected_count"], 2);

        // POST /api/v1/arr/port with empty body falls back to {}
        let r_port_empty = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/arr/port")
                    .header(header::AUTHORIZATION, "Bearer arr-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_port_empty.status(), StatusCode::OK);
        let v_port: Value = serde_json::from_slice(
            &axum::body::to_bytes(r_port_empty.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(v_port["dry_run"], false);

        // POST /api/v1/indexers/sync
        let r_sync = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/indexers/sync")
                    .header(header::AUTHORIZATION, "Bearer arr-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_sync.status(), StatusCode::OK);
        let v_sync: Value = serde_json::from_slice(
            &axum::body::to_bytes(r_sync.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(v_sync["synced_count"], 2);

        // POST /api/v1/library/discover with empty body and with JSON body
        let r_lib_empty = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/library/discover")
                    .header(header::AUTHORIZATION, "Bearer arr-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_lib_empty.status(), StatusCode::OK);

        let r_lib_body = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/library/discover")
                    .header(header::AUTHORIZATION, "Bearer arr-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"roots":["/data/Library"],"dry_run":true}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_lib_body.status(), StatusCode::OK);
        let v_lib_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(r_lib_body.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(v_lib_body["req"]["dry_run"], true);

        // GET /api/v1/library unpaginated includes total
        let r_lib_all = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/library")
                    .header(header::AUTHORIZATION, "Bearer arr-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_lib_all.status(), StatusCode::OK);
        let v_lib_all: Value = serde_json::from_slice(
            &axum::body::to_bytes(r_lib_all.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(v_lib_all["total"], 4);
        assert_eq!(v_lib_all["items"].as_array().unwrap().len(), 4);
        assert!(v_lib_all.get("offset").is_none());

        // GET /api/v1/library?kind=movie&q=dune&offset=1&limit=1
        let r_lib_page = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/library?kind=movie&q=DUNE&offset=1&limit=1")
                    .header(header::AUTHORIZATION, "Bearer arr-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_lib_page.status(), StatusCode::OK);
        let v_lib_page: Value = serde_json::from_slice(
            &axum::body::to_bytes(r_lib_page.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(v_lib_page["total"], 2);
        assert_eq!(v_lib_page["offset"], 1);
        assert_eq!(v_lib_page["limit"], 1);
        assert_eq!(v_lib_page["items"].as_array().unwrap().len(), 1);
        assert_eq!(v_lib_page["items"][0]["title"], "Dune: Part Two");
    }

    #[tokio::test]
    async fn transition_endpoints_enforce_auth_and_lifecycle() {
        let tc = Arc::new(TestControl::with_cfg(MonarrConfig::default()));
        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("tx-secret")),
                    ..Default::default()
                },
                control: tc,
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        for (method, uri) in [
            ("GET", "/api/v1/transition/status"),
            ("POST", "/api/v1/transition/discover"),
            ("POST", "/api/v1/transition/secrets"),
            ("POST", "/api/v1/transition/shadow"),
            ("POST", "/api/v1/transition/parity"),
            ("POST", "/api/v1/transition/cutover"),
            ("POST", "/api/v1/transition/rollback"),
            ("GET", "/api/v1/transition/artifacts"),
        ] {
            let r = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{method} {uri}");
        }

        let r_st = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/transition/status")
                    .header(header::AUTHORIZATION, "Bearer tx-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_st.status(), StatusCode::OK);

        let r_cut = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transition/cutover")
                    .header(header::AUTHORIZATION, "Bearer tx-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"domains":["tv","movies"],"dry_run":true}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_cut.status(), StatusCode::OK);
        let v_cut: Value = serde_json::from_slice(
            &axum::body::to_bytes(r_cut.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(v_cut["dry_run"], true);
    }

    #[tokio::test]
    async fn ecosystem_provenance_and_ops_endpoints_enforce_auth_and_respond() {
        struct EcoControl;
        #[async_trait]
        impl ControlPlane for EcoControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: "m".into(),
                    description: "d".into(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn ecosystem_overview(&self) -> Result<Value> {
                Ok(json!({ "total_modules": 24, "archetypes": [] }))
            }
            async fn library_item_provenance(&self, item_id: &str) -> Result<Value> {
                Ok(
                    json!({ "item": { "id": item_id }, "overall_safety": { "safe_to_delete_file": false } }),
                )
            }
            async fn list_policy_bundles(&self) -> Result<Value> {
                Ok(json!([{ "spec": { "id": "trash-uhd-remux" } }]))
            }
            async fn list_requests(&self) -> Result<Value> {
                Ok(json!([]))
            }
            async fn livetv_m3u(&self) -> Result<String> {
                Ok("#EXTM3U\n".into())
            }
        }

        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(monarr_core::SecretString::new("eco-tok")),
                    ..Default::default()
                },
                control: Arc::new(EcoControl),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        // Unauthorized rejected.
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/ecosystem")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Authorized succeeds across ecosystem, provenance, policy, requests, and m3u.
        for (uri, expected_status) in [
            ("/api/v1/ecosystem", StatusCode::OK),
            ("/api/v1/library/mov-1/provenance", StatusCode::OK),
            ("/api/v1/policy/bundles", StatusCode::OK),
            ("/api/v1/requests", StatusCode::OK),
            ("/api/v1/livetv/playlist.m3u", StatusCode::OK),
        ] {
            let r = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header(header::AUTHORIZATION, "Bearer eco-tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), expected_status, "failed on {uri}");
        }
    }

    #[tokio::test]
    async fn postops_and_ops_execution_endpoints_enforce_auth_and_delegate() {
        struct ExecControl;
        #[async_trait]
        impl ControlPlane for ExecControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: "m".into(),
                    description: "d".into(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn execute_transcode_job(&self, req: Value) -> Result<Value> {
                Ok(
                    json!({ "executed": true, "dry_run": req.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(true) }),
                )
            }
            async fn run_integrity_check_detailed(
                &self,
                limit: Option<usize>,
                _time_budget_ms: Option<u64>,
                use_ffprobe: bool,
                include_sha256: bool,
            ) -> Result<Value> {
                Ok(
                    json!({ "detailed": true, "limit": limit, "use_ffprobe": use_ffprobe, "include_sha256": include_sha256 }),
                )
            }
            async fn sync_collections_to_plex(&self, req: Value) -> Result<Value> {
                Ok(
                    json!({ "synced": true, "dry_run": req.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(true) }),
                )
            }
            async fn seerr_redeem_invite(&self, req: Value) -> Result<Value> {
                Ok(json!({
                    "code": req.get("code").and_then(Value::as_str).unwrap_or(""),
                    "username": req.get("username").and_then(Value::as_str),
                    "email": req.get("email").and_then(Value::as_str),
                }))
            }
            async fn livetv_import_m3u(&self, m3u: &str) -> Result<Value> {
                Ok(json!({ "imported_count": 1, "bytes": m3u.len() }))
            }
        }

        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(monarr_core::SecretString::new("exec-tok")),
                    ..Default::default()
                },
                control: Arc::new(ExecControl),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transcode/execute")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"dry_run":true}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        for (uri, payload, expected_key) in [
            (
                "/api/v1/transcode/execute",
                r##"{"dry_run":true}"##,
                "executed",
            ),
            (
                "/api/v1/integrity/scan",
                r##"{"detailed":true,"use_ffprobe":false,"limit":5}"##,
                "detailed",
            ),
            (
                "/api/v1/collections/sync-plex",
                r##"{"dry_run":true}"##,
                "synced",
            ),
            (
                "/api/v1/invites/redeem",
                r##"{"code":"INV-1","username":"alice","email":"a@b.c"}"##,
                "username",
            ),
            (
                "/api/v1/livetv/import-m3u",
                r##"{"m3u":"#EXTM3U\n"}"##,
                "imported_count",
            ),
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header(header::AUTHORIZATION, "Bearer exec-tok")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(payload))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "failed POST on {uri}");
            let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 64)
                .await
                .unwrap();
            let v: Value = serde_json::from_slice(&bytes).unwrap();
            assert!(
                v.get(expected_key).is_some(),
                "missing {expected_key} on {uri}: {v}"
            );
        }

        // Retired /api/v1/hunt/run returns 410 Gone with Deprecation: true.
        let hunt_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/hunt/run")
                    .header(header::AUTHORIZATION, "Bearer exec-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"execute_searches":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(hunt_resp.status(), StatusCode::GONE);
        assert_eq!(
            hunt_resp
                .headers()
                .get("deprecation")
                .and_then(|v| v.to_str().ok()),
            Some("true")
        );
    }

    #[tokio::test]
    async fn sonarr_radarr_fidelity_endpoints_and_ui_smoke() {
        struct ArrFidelityControl;
        #[async_trait]
        impl ControlPlane for ArrFidelityControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: "m".into(),
                    description: "d".into(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn tv_series_detail(&self, item_id: &str) -> Result<Value> {
                Ok(json!({ "item": { "id": item_id, "kind": "tv" }, "seasons": [] }))
            }
            async fn tv_apply_monitoring(
                &self,
                item_id: &str,
                monitor_type: &str,
            ) -> Result<Value> {
                Ok(
                    json!({ "item_id": item_id, "monitor_type": monitor_type, "updated_episodes": 3 }),
                )
            }
            async fn library_node_monitor(
                &self,
                item_id: &str,
                node_id: &str,
                monitored: bool,
            ) -> Result<Value> {
                Ok(json!({ "id": node_id, "catalog_item_id": item_id, "monitored": monitored }))
            }
            async fn movie_detail(&self, item_id: &str) -> Result<Value> {
                Ok(json!({ "item": { "id": item_id, "kind": "movie" }, "available_now": true }))
            }
            async fn movie_collections_list(&self) -> Result<Value> {
                Ok(json!([{ "id": "col-1", "title": "Dune Collection", "tmdb_id": 726871 }]))
            }
            async fn interactive_search(&self, item_id: &str, req: Value) -> Result<Value> {
                Ok(
                    json!({ "item": { "id": item_id }, "req": req, "results": [], "total_results": 0, "approved_count": 0 }),
                )
            }
            async fn wanted_missing(&self, kind: Option<MediaKind>) -> Result<Value> {
                Ok(json!({
                    "kind": kind,
                    "count": 2,
                    "items": [
                        { "kind": "tv", "series_title": "Andor", "episode_title": "Kassa", "quality_profile": "WEB-2160p" },
                        { "kind": "tv", "series_title": "Severance", "episode_title": "Half Loop", "quality_profile": "WEB-2160p" },
                    ]
                }))
            }
            async fn wanted_cutoff(&self, kind: Option<MediaKind>) -> Result<Value> {
                Ok(json!({ "kind": kind, "count": 2, "items": [] }))
            }
            async fn storage_stats(&self) -> Result<Value> {
                Ok(json!({
                    "stats": {
                        "total_files": 16867,
                        "unique_inodes": 15200,
                        "shared_hardlink_files": 3334,
                        "total_bytes": 1000000,
                        "unique_bytes": 800000,
                        "saved_bytes": 200000
                    }
                }))
            }
            async fn storage_scan(&self, req: Value) -> Result<Value> {
                Ok(json!({
                    "files_indexed": 16867,
                    "req": req,
                }))
            }
            async fn activity_queue(&self) -> Result<Value> {
                Ok(json!({ "count": 1, "items": [] }))
            }
            async fn activity_history(&self, item_id: Option<&str>, limit: usize) -> Result<Value> {
                Ok(json!([{ "item_id": item_id, "limit": limit }]))
            }
            async fn blocklist_list(&self, item_id: Option<&str>) -> Result<Value> {
                Ok(json!([{ "id": "bl-1", "catalog_item_id": item_id }]))
            }
            async fn blocklist_remove(&self, id: &str) -> Result<Value> {
                Ok(json!({ "deleted": 1, "id": id }))
            }
            async fn calendar_events(
                &self,
                _start: Option<&str>,
                _end: Option<&str>,
                include_unmonitored: bool,
                _horizon_overlay: Option<&str>,
            ) -> Result<Value> {
                Ok(
                    json!({ "include_unmonitored": include_unmonitored, "count": 1, "items": [{ "event_type": "episode_air" }] }),
                )
            }
            async fn rename_preview(&self, item_id: &str) -> Result<Value> {
                Ok(json!({ "catalog_item_id": item_id, "count": 0, "items": [] }))
            }
            async fn rename_apply(&self, item_id: &str, dry_run: bool) -> Result<Value> {
                Ok(
                    json!({ "catalog_item_id": item_id, "dry_run": dry_run, "renamed": [], "skipped": [] }),
                )
            }
            async fn quality_profiles_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
                Ok(json!([{ "name": "WEB-2160p" }]))
            }
            async fn quality_profile_upsert(&self, req: Value) -> Result<Value> {
                Ok(req)
            }
            async fn custom_formats_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
                Ok(json!([{ "name": "DV" }]))
            }
            async fn custom_format_upsert(&self, req: Value) -> Result<Value> {
                Ok(req)
            }
            async fn delay_profiles_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
                Ok(json!([]))
            }
            async fn release_profiles_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
                Ok(json!([]))
            }
            async fn naming_config_get(&self, kind: MediaKind) -> Result<Value> {
                Ok(json!({ "kind": kind.as_str(), "renameEpisodes": true }))
            }
            async fn naming_config_set(&self, _kind: MediaKind, req: Value) -> Result<Value> {
                Ok(req)
            }
            async fn horizon_status(&self) -> Result<Value> {
                Ok(json!({ "module": "horizon", "stats": { "open_conflicts": 1 } }))
            }
            async fn horizon_next(&self, query: Value) -> Result<Value> {
                Ok(
                    json!({ "total": 1, "count": 1, "query": query, "items": [{ "title": "Severance", "milestone": "episode_air" }] }),
                )
            }
            async fn horizon_recent(&self, query: Value) -> Result<Value> {
                Ok(
                    json!({ "total": 1, "count": 1, "query": query, "items": [{ "title": "Harry Potter", "kind": "tv" }], "available_networks": ["HBO"], "available_genres": ["Fantasy"] }),
                )
            }
            async fn horizon_premieres(&self, query: Value) -> Result<Value> {
                Ok(json!({
                    "month": query.get("month").and_then(|v| v.as_str()).unwrap_or("2026-12"),
                    "month_label": "December 2026",
                    "prev_month": "2026-11",
                    "next_month": "2027-01",
                    "new_tv": [{ "title": "Trinity", "kind": "tv" }],
                    "returning_tv": [{ "title": "Bad Monkey", "kind": "tv" }],
                    "movies": [],
                    "available_networks": ["Netflix"],
                    "available_genres": ["Drama"]
                }))
            }
            async fn horizon_conflicts(
                &self,
                status: Option<&str>,
                _limit: usize,
            ) -> Result<Value> {
                Ok(
                    json!({ "count": 1, "status": status, "items": [{ "id": "conf-1", "conflict_kind": "date_discrepancy" }] }),
                )
            }
            async fn youtube_status(&self) -> Result<Value> {
                Ok(json!({
                    "module_enabled": true,
                    "stats": { "channels_total": 2, "channels_enabled": 1, "videos_queued": 1 }
                }))
            }
            async fn youtube_channels_list(&self, query: Value) -> Result<Value> {
                Ok(json!({
                    "total": 1,
                    "count": 1,
                    "query": query,
                    "items": [{ "channel_id": "UC_TEST", "title": "Test Channel", "download_enabled": false }]
                }))
            }
            async fn youtube_channels_bulk_select(&self, req: Value) -> Result<Value> {
                Ok(json!({
                    "updated": req.get("channel_ids").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0),
                    "download_enabled": req.get("download_enabled").and_then(|v| v.as_bool()).unwrap_or(false),
                }))
            }
            async fn youtube_video_grab(&self, req: Value) -> Result<Value> {
                Ok(json!({ "queued": true, "req": req }))
            }
            async fn youtube_oauth_web_callback(&self, code: &str, state: &str) -> Result<Value> {
                if state == "valid-state" && code == "auth-code" {
                    Ok(
                        json!({ "status": "connected", "account": { "account_label": "Demo Account" } }),
                    )
                } else {
                    Err(MonarrError::Policy("invalid OAuth state".into()))
                }
            }
        }

        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("arr-fid-tok")),
                    ..Default::default()
                },
                control: Arc::new(ArrFidelityControl),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        // Unauthorized rejected on new Sonarr/Radarr routes.
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/tv/tv-1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Dashboard HTML contains the new modular Sonarr/Radarr shell, auth gate, palette, and drawer.
        let ui = app
            .clone()
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(ui.status(), StatusCode::OK);
        assert_eq!(
            ui.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-cache")
        );
        let html = String::from_utf8(
            axum::body::to_bytes(ui.into_body(), 2 * 1024 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        for needle in [
            r#"id="app""#,
            r#"id="monarr-boot-splash""#,
            "/assets/monarr-ui.css?v=",
            "/assets/monarr-boot.js?v=",
            "/assets/globe.js?v=",
            "Monarr",
        ] {
            assert!(html.contains(needle), "dashboard missing {needle}");
        }
        assert!(!html.contains("__CSS_V__"));
        assert!(!html.contains("__BOOT_V__"));
        assert!(!html.contains("__GLOBE_V__"));
        assert!(!html.contains("/*__MONARR_CSS__*/"));
        assert!(!html.contains("/*__MONARR_JS__*/"));

        // Paginated & filtered Wanted endpoint works cleanly.
        let r_wanted_page = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/wanted/missing?kind=tv&q=andor&offset=0&limit=1")
                    .header(header::AUTHORIZATION, "Bearer arr-fid-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_wanted_page.status(), StatusCode::OK);
        let wp: Value = serde_json::from_slice(
            &axum::body::to_bytes(r_wanted_page.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(wp["total"], 1);
        assert_eq!(wp["count"], 1);
        assert_eq!(wp["items"][0]["series_title"], "Andor");

        // Scoring explain requires auth and includes sonarr_parse & radarr_parse.
        let explain_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/scoring/explain")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(explain_unauth.status(), StatusCode::UNAUTHORIZED);

        let explain = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/scoring/explain?title=Severance.S02E01.2160p.WEB-DL.DDP5.1.Atmos.DV.H.265-NTb")
                    .header(header::AUTHORIZATION, "Bearer arr-fid-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(explain.status(), StatusCode::OK);
        let exp_v: Value = serde_json::from_slice(
            &axum::body::to_bytes(explain.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(exp_v["sonarr_parse"].is_object());
        assert!(exp_v["radarr_parse"].is_object());

        // All new GET routes return 200 OK.
        for uri in [
            "/api/v1/tv/tv-1",
            "/api/v1/movies/mv-1",
            "/api/v1/movies/collections",
            "/api/v1/wanted/missing?kind=tv",
            "/api/v1/wanted/cutoff?kind=movie",
            "/api/v1/activity/queue",
            "/api/v1/activity/history?limit=10",
            "/api/v1/activity/blocklist",
            "/api/v1/library/tv-1/rename-preview",
            "/api/v1/profiles/quality?kind=tv",
            "/api/v1/profiles/custom-formats?kind=tv",
            "/api/v1/profiles/delay?kind=tv",
            "/api/v1/profiles/release?kind=tv",
            "/api/v1/naming/tv",
            "/api/v1/calendar?include_unmonitored=true",
        ] {
            let r = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header(header::AUTHORIZATION, "Bearer arr-fid-tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK, "failed GET {uri}");
        }

        // POST /api/v1/library/{id}/rename-apply defaults dry_run = true with empty body.
        let r_rename = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/library/tv-1/rename-apply")
                    .header(header::AUTHORIZATION, "Bearer arr-fid-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_rename.status(), StatusCode::OK);
        let v_rename: Value = serde_json::from_slice(
            &axum::body::to_bytes(r_rename.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(v_rename["dry_run"], true);

        // Mutations: POST /monitor, PATCH /nodes/{node_id}, POST /interactive-search, PUT /naming/tv, DELETE /blocklist/{id}.
        for (method, uri, body_json) in [
            (
                "POST",
                "/api/v1/tv/tv-1/monitor",
                r#"{"monitor_type":"pilot"}"#,
            ),
            (
                "PATCH",
                "/api/v1/library/tv-1/nodes/ep-1",
                r#"{"monitored":false}"#,
            ),
            (
                "POST",
                "/api/v1/library/tv-1/interactive-search",
                r#"{"season":1}"#,
            ),
            ("PUT", "/api/v1/naming/tv", r#"{"renameEpisodes":true}"#),
            ("PATCH", "/api/v1/naming/tv", r#"{"renameEpisodes":false}"#),
            ("PATCH", "/api/v1/naming/movie", r#"{"renameMovies":true}"#),
            ("DELETE", "/api/v1/activity/blocklist/bl-1", ""),
        ] {
            let req_b = if body_json.is_empty() {
                Body::empty()
            } else {
                Body::from(body_json)
            };
            let r = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header(header::AUTHORIZATION, "Bearer arr-fid-tok")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(req_b)
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK, "failed {method} {uri}");
        }
    }

    #[tokio::test]
    async fn local_lan_auth_bypass_allows_direct_lan_and_blocks_external_or_proxied() {
        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("lan-secret")),
                    auth_bypass_local_lan: true,
                    ..Default::default()
                },
                control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        let lan_ip: SocketAddr = "192.168.1.50:55555".parse().unwrap();
        let lan_mapped: SocketAddr = "[::ffff:192.168.1.50]:55555".parse().unwrap();
        let ext_ip: SocketAddr = "203.0.113.9:55555".parse().unwrap();

        // Direct RFC1918 LAN peer -> 200 OK without Authorization header.
        let r_lan = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/status")
                    .extension(ConnectInfo(lan_ip))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_lan.status(), StatusCode::OK);

        // IPv4-mapped IPv6 RFC1918 peer -> 200 OK without Authorization header.
        let r_mapped = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/status")
                    .extension(ConnectInfo(lan_mapped))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_mapped.status(), StatusCode::OK);

        // LAN peer with X-Forwarded-For proxy header -> 401 Unauthorized.
        let r_proxied = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/status")
                    .header("x-forwarded-for", "203.0.113.9")
                    .extension(ConnectInfo(lan_ip))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_proxied.status(), StatusCode::UNAUTHORIZED);

        // External IP without token -> 401 Unauthorized.
        let r_ext = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/status")
                    .extension(ConnectInfo(ext_ip))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_ext.status(), StatusCode::UNAUTHORIZED);

        // Spoofed internal header from external IP -> 401 Unauthorized.
        let r_spoof = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/status")
                    .header(INTERNAL_LAN_BYPASS_HEADER, LAN_BYPASS_NONCE.as_str())
                    .extension(ConnectInfo(ext_ip))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_spoof.status(), StatusCode::UNAUTHORIZED);

        // External IP with valid Bearer token -> 200 OK.
        let r_ext_auth = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/status")
                    .header(header::AUTHORIZATION, "Bearer lan-secret")
                    .extension(ConnectInfo(ext_ip))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_ext_auth.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn horizon_endpoints_require_auth_and_return_next_and_conflicts() {
        struct HorizonMockControl;
        #[async_trait]
        impl ControlPlane for HorizonMockControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                Vec::new()
            }
            async fn toggle_module(
                &self,
                _id: ModuleId,
                _enabled: bool,
            ) -> Result<ModuleDescriptor> {
                Err(MonarrError::Policy("noop".into()))
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn horizon_next(&self, query: Value) -> Result<Value> {
                Ok(
                    json!({ "total": 1, "count": 1, "query": query, "items": [{ "title": "Severance", "milestone": "episode_air" }] }),
                )
            }
            async fn horizon_recent(&self, query: Value) -> Result<Value> {
                Ok(
                    json!({ "total": 1, "count": 1, "query": query, "items": [{ "title": "Harry Potter", "kind": "tv" }], "available_networks": ["HBO"], "available_genres": ["Fantasy"] }),
                )
            }
            async fn horizon_premieres(&self, query: Value) -> Result<Value> {
                Ok(json!({
                    "month": query.get("month").and_then(|v| v.as_str()).unwrap_or("2026-12"),
                    "month_label": "December 2026",
                    "prev_month": "2026-11",
                    "next_month": "2027-01",
                    "new_tv": [{ "title": "Trinity", "kind": "tv" }],
                    "returning_tv": [{ "title": "Bad Monkey", "kind": "tv" }],
                    "movies": [],
                    "available_networks": ["Netflix"],
                    "available_genres": ["Drama"]
                }))
            }
            async fn horizon_conflicts(
                &self,
                status: Option<&str>,
                _limit: usize,
            ) -> Result<Value> {
                Ok(
                    json!({ "count": 1, "status": status, "items": [{ "id": "conf-1", "conflict_kind": "date_discrepancy" }] }),
                )
            }
            async fn youtube_status(&self) -> Result<Value> {
                Ok(json!({
                    "module_enabled": true,
                    "stats": { "channels_total": 2, "channels_enabled": 1, "videos_queued": 1 }
                }))
            }
            async fn youtube_channels_list(&self, query: Value) -> Result<Value> {
                Ok(json!({
                    "total": 1,
                    "count": 1,
                    "query": query,
                    "items": [{ "channel_id": "UC_TEST", "title": "Test Channel", "download_enabled": false }]
                }))
            }
            async fn youtube_channels_bulk_select(&self, req: Value) -> Result<Value> {
                Ok(json!({
                    "updated": req.get("channel_ids").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0),
                    "download_enabled": req.get("download_enabled").and_then(|v| v.as_bool()).unwrap_or(false),
                }))
            }
            async fn youtube_video_grab(&self, req: Value) -> Result<Value> {
                Ok(json!({ "queued": true, "req": req }))
            }
            async fn youtube_oauth_web_callback(&self, code: &str, state: &str) -> Result<Value> {
                if state == "valid-state" && code == "auth-code" {
                    Ok(
                        json!({ "status": "connected", "account": { "account_label": "Demo Account" } }),
                    )
                } else {
                    Err(MonarrError::Policy("invalid OAuth state".into()))
                }
            }
        }

        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("dop-secret")),
                    ..Default::default()
                },
                control: Arc::new(HorizonMockControl),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        let r_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/horizon/next")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

        let r_next = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/horizon/next?kind=tv")
                    .header(header::AUTHORIZATION, "Bearer dop-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_next.status(), StatusCode::OK);
        let next_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(r_next.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(next_body["items"][0]["title"], "Severance");
        assert_eq!(next_body["query"]["kind"], "tv");

        let r_conf = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/horizon/conflicts?status=open")
                    .header(header::AUTHORIZATION, "Bearer dop-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_conf.status(), StatusCode::OK);
        let conf_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(r_conf.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(conf_body["items"][0]["id"], "conf-1");

        let r_rec = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/horizon/recent?kind=tv")
                    .header(header::AUTHORIZATION, "Bearer dop-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_rec.status(), StatusCode::OK);
        let rec_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(r_rec.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(rec_body["items"][0]["title"], "Harry Potter");

        let r_rec_pk = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/horizon/recent?kind=tv&premiere_kind=series_premiere")
                    .header(header::AUTHORIZATION, "Bearer dop-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_rec_pk.status(), StatusCode::OK);
        let rec_pk_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(r_rec_pk.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(rec_pk_body["query"]["premiere_kind"], "series_premiere");

        let r_prem = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/horizon/premieres?month=2026-12")
                    .header(header::AUTHORIZATION, "Bearer dop-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_prem.status(), StatusCode::OK);
        let prem_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(r_prem.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(prem_body["new_tv"][0]["title"], "Trinity");
        assert_eq!(prem_body["returning_tv"][0]["title"], "Bad Monkey");
    }

    #[tokio::test]
    async fn storage_stats_and_scan_routes_honor_auth() {
        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("store-tok")),
                    auth_bypass_local_lan: false,
                    ..Default::default()
                },
                control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/storage/stats")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let stats_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/storage/stats")
                    .header(header::AUTHORIZATION, "Bearer store-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // Default TestControl does not override storage_stats -> 503 ModuleUnavailable.
        assert_eq!(stats_res.status(), StatusCode::SERVICE_UNAVAILABLE);

        // Authorized POST with empty body parses cleanly.
        let scan_res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/storage/scan")
                    .header(header::AUTHORIZATION, "Bearer store-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(scan_res.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn wanted_unreleased_and_library_availability_filter_work() {
        struct AvailMockControl {
            movies: Vec<CatalogItem>,
        }
        #[async_trait]
        impl ControlPlane for AvailMockControl {
            async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
                Ok(())
            }
            async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
                Ok(())
            }
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: "m".into(),
                    description: "d".into(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn list_library(&self, _kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
                Ok(self.movies.clone())
            }
            async fn wanted_unreleased(
                &self,
                _kind: Option<MediaKind>,
                stage: Option<&str>,
            ) -> Result<Value> {
                let items = if stage == Some("in_cinemas") {
                    vec![
                        json!({ "kind": "movie", "title": "Theater Film", "availability_state": "in_cinemas" }),
                    ]
                } else {
                    vec![
                        json!({ "kind": "movie", "title": "Theater Film", "availability_state": "in_cinemas" }),
                        json!({ "kind": "tv", "series_title": "Future Show", "title": "Ep", "availability_state": "upcoming" }),
                    ]
                };
                Ok(json!({
                    "count": items.len(),
                    "stage_counts": { "in_cinemas": 1, "upcoming": 1, "tba": 0, "total": 2 },
                    "items": items,
                }))
            }
        }

        let now = chrono::Utc::now();
        let make_movie =
            |id: &str, title: &str, status: &str, monitored: bool, meta: Value| CatalogItem {
                id: id.into(),
                kind: MediaKind::Movie,
                title: title.into(),
                year: Some(2026),
                external_id: None,
                monitored,
                quality_profile: "default".into(),
                root_path: std::path::PathBuf::from("/movies"),
                status: status.into(),
                metadata_json: meta,
                created_at: now,
                updated_at: now,
            };
        let movies = vec![
            make_movie("m1", "On Disk Movie", "available", true, json!({})),
            make_movie(
                "m2",
                "Released Missing",
                "wanted",
                true,
                json!({
                    "status": "released",
                    "minimum_availability": "released",
                    "digital_release": (now - chrono::Duration::days(10)).to_rfc3339(),
                }),
            ),
            make_movie(
                "m3",
                "In Cinemas Only",
                "wanted",
                true,
                json!({
                    "status": "inCinemas",
                    "minimum_availability": "released",
                    "in_cinemas": (now - chrono::Duration::days(5)).to_rfc3339(),
                    "digital_release": (now + chrono::Duration::days(30)).to_rfc3339(),
                }),
            ),
            make_movie(
                "m4",
                "Upcoming Movie",
                "wanted",
                true,
                json!({
                    "status": "announced",
                    "minimum_availability": "released",
                    "in_cinemas": (now + chrono::Duration::days(60)).to_rfc3339(),
                }),
            ),
            make_movie("m5", "Unmonitored Movie", "wanted", false, json!({})),
            make_movie(
                "fs:movie:kungfu",
                "Kung Fu Panda",
                "wanted",
                true,
                json!({ "source_app": "filesystem", "file_count": 0 }),
            ),
        ];

        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("avail-tok")),
                    auth_bypass_local_lan: false,
                    ..Default::default()
                },
                control: Arc::new(AvailMockControl { movies }),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        let r_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/wanted/unreleased")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

        let r_unrel = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/wanted/unreleased?stage=in_cinemas&limit=10&offset=0")
                    .header(header::AUTHORIZATION, "Bearer avail-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_unrel.status(), StatusCode::OK);
        let unrel_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(r_unrel.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(unrel_body["total"], 1);
        assert_eq!(unrel_body["stage_counts"]["total"], 2);
        assert_eq!(unrel_body["items"][0]["availability_state"], "in_cinemas");

        for (filter, expected_total, expected_state) in [
            ("in_cinemas", 1usize, "in_cinemas"),
            ("unreleased", 2usize, "in_cinemas"),
            ("tba", 0usize, ""),
            ("missing_released", 1usize, "missing_released"),
            ("on_disk", 1usize, "on_disk"),
        ] {
            let r_lib = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!(
                            "/api/v1/library?kind=movie&availability={filter}&limit=10"
                        ))
                        .header(header::AUTHORIZATION, "Bearer avail-tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r_lib.status(), StatusCode::OK);
            let lib_body: Value = serde_json::from_slice(
                &axum::body::to_bytes(r_lib.into_body(), 65536)
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(lib_body["total"], expected_total, "filter={filter}");
            if expected_total > 0 {
                assert_eq!(
                    lib_body["items"][0]["availability_state"], expected_state,
                    "filter={filter}"
                );
            }
        }
    }

    #[test]
    fn wasm_ui_bundle_and_csp_invariants_hold() {
        use flate2::read::GzDecoder;
        use std::io::Read as _;

        let total_gz = assets::MONARR_UI_WASM_GZ.len()
            + assets::MONARR_UI_JS_GZ.len()
            + assets::MONARR_UI_CSS_GZ.len()
            + assets::MONARR_BOOT_JS_GZ.len()
            + assets::GLOBE_JS_GZ.len();
        assert!(
            total_gz <= 1_048_576,
            "combined gzipped WASM UI bundle ({total_gz} B) exceeds 1 MiB limit"
        );

        assert!(CONTENT_SECURITY_POLICY_VALUE.contains("'wasm-unsafe-eval'"));
        assert!(CONTENT_SECURITY_POLICY_VALUE.contains("manifest-src 'self'"));
        assert!(!CONTENT_SECURITY_POLICY_VALUE.contains("script-src 'self' 'unsafe-inline'"));

        let mut html = String::new();
        GzDecoder::new(assets::DASHBOARD_HTML_GZ)
            .read_to_string(&mut html)
            .unwrap();
        assert!(html.contains(r#"id="app""#));
        assert!(html.contains(r#"<link rel="manifest" href="/manifest.webmanifest" />"#));
        assert!(html.contains("/assets/monarr-ui.css?v="));
        assert!(html.contains("/assets/monarr-boot.js?v="));
        assert!(html.contains("/assets/globe.js?v="));
        assert!(!html.contains("__CSS_V__"));
        assert!(!html.contains("__BOOT_V__"));
        assert!(!html.contains("__GLOBE_V__"));
        assert!(!html.contains("onclick="));
        assert!(!html.contains(".innerHTML"));
        // Verify no inline <script> body exists (every <script ...> immediately closes with </script>).
        let mut rest = html.as_str();
        while let Some(pos) = rest.find("<script") {
            let after = &rest[pos..];
            let gt = after.find('>').expect("script open tag closes");
            let after_gt = &after[gt + 1..];
            assert!(
                after_gt.starts_with("</script>"),
                "inline script body forbidden under strict CSP: {}",
                &after[..after.len().min(120)]
            );
            rest = &after_gt["</script>".len()..];
        }

        let mut css = String::new();
        GzDecoder::new(assets::MONARR_UI_CSS_GZ)
            .read_to_string(&mut css)
            .unwrap();
        assert!(css.contains(":root {") || css.contains(":root{"));
        assert_eq!(css.matches('{').count(), css.matches('}').count());
    }

    #[tokio::test]
    async fn wasm_spa_routes_and_assets_serve_with_gzip_etag_and_csp() {
        let app = build_router(
            WebAppState {
                cfg: WebConfig::default(),
                control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        for route in [
            "/",
            "/overview",
            "/library/tv",
            "/schedule",
            "/requests",
            "/pipeline/transfers",
            "/globe",
            "/ops/guardian",
            "/settings/vault",
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(route)
                        .header(header::ACCEPT_ENCODING, "gzip")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "route={route}");
            let csp = resp
                .headers()
                .get(header::CONTENT_SECURITY_POLICY)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert!(csp.contains("'wasm-unsafe-eval'"), "route={route}");
            assert!(
                !csp.contains("script-src 'self' 'unsafe-inline'"),
                "route={route}"
            );
            assert_eq!(
                resp.headers()
                    .get(header::CONTENT_ENCODING)
                    .and_then(|v| v.to_str().ok()),
                Some("gzip"),
                "route={route}"
            );
        }

        let wasm_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/assets/monarr-ui.wasm")
                    .header(header::ACCEPT_ENCODING, "gzip")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wasm_resp.status(), StatusCode::OK);
        assert_eq!(
            wasm_resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/wasm")
        );
        assert_eq!(
            wasm_resp
                .headers()
                .get(header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("gzip")
        );
        let etag = wasm_resp
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .unwrap()
            .to_string();
        assert_eq!(etag, assets::MONARR_UI_WASM_ETAG);

        let not_mod = app
            .oneshot(
                Request::builder()
                    .uri("/assets/monarr-ui.wasm")
                    .header(header::IF_NONE_MATCH, &etag)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(not_mod.status(), StatusCode::NOT_MODIFIED);
    }

    #[tokio::test]
    async fn bt_control_routing_and_migration_endpoints_coexist_with_hash_routes() {
        let app = build_router(
            WebAppState {
                cfg: WebConfig::default(),
                control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        let routing_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/transfers/routing")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(routing_resp.status(), StatusCode::OK);
        let routing_bytes = axum::body::to_bytes(routing_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let routing_json: Value = serde_json::from_slice(&routing_bytes).unwrap();
        assert_eq!(
            routing_json["tracker_routes"]["passthepopcorn.me"],
            "qbittorrent"
        );

        let inspect_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/transfers/deadbeef1234")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(inspect_resp.status(), StatusCode::OK);
        let inspect_bytes = axum::body::to_bytes(inspect_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let inspect_json: Value = serde_json::from_slice(&inspect_bytes).unwrap();
        assert_eq!(inspect_json["info"]["info_hash"], "deadbeef1234");

        let mig_resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transfers/migrate")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "source_backend": "qbittorrent",
                            "target_backend": "transmission"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mig_resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn sonarr_compat_disabled_by_default_and_serves_v3_routes_with_apikey_when_enabled() {
        let disabled_app = build_router(
            WebAppState {
                cfg: WebConfig::default(),
                control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );
        let r404 = disabled_app
            .oneshot(
                Request::builder()
                    .uri("/sonarr/api/v3/system/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r404.status(), StatusCode::NOT_FOUND);

        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("main-token")),
                    enable_sonarr_compat: true,
                    sonarr_compat_api_key: Some(SecretString::new("sonarr-shim-key")),
                    ..Default::default()
                },
                control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        let r_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/sonarr/api/v3/system/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

        for (uri, header_key) in [
            ("/sonarr/api", true),
            ("/sonarr/api/v3/system/status", true),
            ("/sonarr/api/v3/rootfolder", true),
            ("/sonarr/api/v3/rootFolder", true),
            ("/sonarr/api/v3/qualityprofile", true),
            ("/sonarr/api/v3/qualityProfile", true),
            ("/sonarr/api/v3/profile", true),
            ("/sonarr/api/v3/series", true),
            ("/sonarr/api/v3/series/", true),
            ("/sonarr/api/v3/episode?seriesId=15", true),
            ("/sonarr/api/v3/episodefile?seriesId=15", true),
            ("/sonarr/api/v3/episodeFile?seriesId=15", true),
            ("/sonarr/api/v3/queue?apikey=sonarr-shim-key", false),
            (
                "/sonarr/api/v3/wanted/missing?apikey=sonarr-shim-key",
                false,
            ),
        ] {
            let mut rb = Request::builder().uri(uri);
            if header_key {
                rb = rb.header("X-Api-Key", "sonarr-shim-key");
            }
            let resp = app
                .clone()
                .oneshot(rb.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "failed GET {uri}");
        }

        let put_series_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/sonarr/api/v3/series")
                    .header("X-Api-Key", "sonarr-shim-key")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "id": 15, "monitored": true }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(put_series_resp.status(), StatusCode::OK);

        let ep_mon_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/sonarr/api/v3/episode/monitor")
                    .header("X-Api-Key", "sonarr-shim-key")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "episodeIds": [101], "monitored": true }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ep_mon_resp.status(), StatusCode::OK);

        let cmd_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/sonarr/api/v3/command")
                    .header("X-Api-Key", "sonarr-shim-key")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "name": "RssSync" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cmd_resp.status(), StatusCode::CREATED);
        let cmd_bytes = axum::body::to_bytes(cmd_resp.into_body(), 65536)
            .await
            .unwrap();
        let cmd_json: Value = serde_json::from_slice(&cmd_bytes).unwrap();
        assert_eq!(cmd_json["status"], "completed");

        let rss_resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/tv/rss-sync?dry_run=true")
                    .header(header::AUTHORIZATION, "Bearer main-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rss_resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn radarr_compat_disabled_by_default_and_serves_v3_routes_with_apikey_when_enabled() {
        let disabled_app = build_router(
            WebAppState {
                cfg: WebConfig::default(),
                control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );
        let r404 = disabled_app
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/system/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r404.status(), StatusCode::NOT_FOUND);

        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("main-token")),
                    enable_radarr_compat: true,
                    radarr_compat_api_key: Some(SecretString::new("radarr-shim-key")),
                    ..Default::default()
                },
                control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        let r_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/system/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

        for (uri, header_key) in [
            ("/radarr/api", true),
            ("/radarr/api/v3/system/status", true),
            ("/radarr/api/v3/rootfolder", true),
            ("/radarr/api/v3/qualityprofile", true),
            ("/radarr/api/v3/qualitydefinition", true),
            ("/radarr/api/v3/customformat", true),
            ("/radarr/api/v3/tag", true),
            ("/radarr/api/v3/movie", true),
            ("/radarr/api/v3/movie/329865", true),
            ("/radarr/api/v3/movie/lookup?term=Arrival", true),
            ("/radarr/api/v3/moviefile?movieId=329865", true),
            ("/radarr/api/v3/collection", true),
            ("/radarr/api/v3/exclusions", true),
            ("/radarr/api/v3/queue?apikey=radarr-shim-key", false),
            ("/radarr/api/v3/queue/status", true),
            ("/radarr/api/v3/history", true),
            (
                "/radarr/api/v3/wanted/missing?apikey=radarr-shim-key",
                false,
            ),
            ("/radarr/api/v3/wanted/cutoff", true),
            ("/radarr/api/v3/calendar", true),
            ("/radarr/api/v3/manualimport?folder=/Inbox", true),
            ("/radarr/api/v3/health", true),
        ] {
            let mut rb = Request::builder().uri(uri);
            if header_key {
                rb = rb.header("X-Api-Key", "radarr-shim-key");
            }
            let resp = app
                .clone()
                .oneshot(rb.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "failed GET {uri}");
        }

        let post_movie = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/movie")
                    .header("X-Api-Key", "radarr-shim-key")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "title": "Dune", "tmdbId": 438631 }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(post_movie.status(), StatusCode::CREATED);

        let post_tag = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/tag")
                    .header("X-Api-Key", "radarr-shim-key")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "label": "4k-hdr" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(post_tag.status(), StatusCode::CREATED);
        let tag_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(post_tag.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(tag_json["domain"], "radarr");

        let put_movie = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/radarr/api/v3/movie")
                    .header("X-Api-Key", "radarr-shim-key")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "id": 329865, "monitored": true }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(put_movie.status(), StatusCode::OK);

        let cmd_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/command")
                    .header("X-Api-Key", "radarr-shim-key")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "name": "RssSync" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cmd_resp.status(), StatusCode::CREATED);
        let cmd_bytes = axum::body::to_bytes(cmd_resp.into_body(), 65536)
            .await
            .unwrap();
        let cmd_json: Value = serde_json::from_slice(&cmd_bytes).unwrap();
        let cmd_id = cmd_json["id"].as_u64().unwrap();
        assert_eq!(cmd_json["status"], "completed");

        let cmd_get = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/radarr/api/v3/command/{cmd_id}"))
                    .header("X-Api-Key", "radarr-shim-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cmd_get.status(), StatusCode::OK);

        let push_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/release/push")
                    .header("X-Api-Key", "radarr-shim-key")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "title": "Arrival.2016.1080p.WEB-DL", "downloadUrl": "magnet:?xt=urn:btih:1234" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(push_resp.status(), StatusCode::OK);

        // Native Monarr endpoints for Movie RSS Sync, Exclusions, Quality Definitions & Manual Import
        for (method, uri, body_opt) in [
            ("POST", "/api/v1/movies/rss-sync?dry_run=true", None),
            ("GET", "/api/v1/movies/exclusions", None),
            (
                "GET",
                "/api/v1/profiles/quality-definitions?kind=movie",
                None,
            ),
            (
                "GET",
                "/api/v1/manual-import?folder=/Inbox&kind=movie",
                None,
            ),
            (
                "POST",
                "/api/v1/manual-import",
                Some(json!({ "items": [] }).to_string()),
            ),
        ] {
            let mut rb = Request::builder()
                .method(method)
                .uri(uri)
                .header(header::AUTHORIZATION, "Bearer main-token");
            let req_body = if let Some(b) = body_opt {
                rb = rb.header("content-type", "application/json");
                Body::from(b)
            } else {
                Body::empty()
            };
            let resp = app
                .clone()
                .oneshot(rb.body(req_body).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "failed {method} {uri}");
        }
    }

    #[tokio::test]
    async fn youtube_endpoints_enforce_auth_and_handle_bulk_select_grab_and_oauth_callback() {
        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("secret")),
                    ..Default::default()
                },
                control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        // Unauthenticated status & bulk-select must fail closed
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/youtube/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Authenticated status & channels
        let st_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/youtube/status")
                    .header(header::AUTHORIZATION, "Bearer secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(st_resp.status(), StatusCode::OK);

        let bulk_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/youtube/channels/bulk-select")
                    .header(header::AUTHORIZATION, "Bearer secret")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "channel_ids": ["UC1", "UC2"], "download_enabled": true })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bulk_resp.status(), StatusCode::OK);
        let bulk_bytes = axum::body::to_bytes(bulk_resp.into_body(), 65536)
            .await
            .unwrap();
        let bulk_json: Value = serde_json::from_slice(&bulk_bytes).unwrap();
        assert_eq!(bulk_json["updated"], 2);

        let grab_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/youtube/grab")
                    .header(header::AUTHORIZATION, "Bearer secret")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "url": "https://www.youtube.com/watch?v=dQw4w9WgXcQ", "quality": "1080p" })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(grab_resp.status(), StatusCode::CREATED);

        // Wanted YouTube search & grab enforce auth and forward payloads.
        let unauth_search_wanted = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/youtube/search-wanted")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "query": "Test Video" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth_search_wanted.status(), StatusCode::UNAUTHORIZED);

        let search_wanted = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/youtube/search-wanted")
                    .header(header::AUTHORIZATION, "Bearer secret")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "query": "Test Video" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(search_wanted.status(), StatusCode::OK);
        let sw_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(search_wanted.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(sw_json["query"], "Test Video");
        assert_eq!(sw_json["candidates"][0]["video_id"], "dQw4w9WgXcQ");

        let unauth_grab_wanted = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/youtube/grab-wanted")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "catalog_item_id": "cat-1",
                            "video_url": "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth_grab_wanted.status(), StatusCode::UNAUTHORIZED);

        let grab_wanted = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/youtube/grab-wanted")
                    .header(header::AUTHORIZATION, "Bearer secret")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "catalog_item_id": "cat-1",
                            "video_url": "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(grab_wanted.status(), StatusCode::OK);
        let gw_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(grab_wanted.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(gw_json["queued"], true);
        assert_eq!(gw_json["catalog_item_id"], "cat-1");

        // OAuth callback renders HTML without Bearer header, authenticated by state
        let cb_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/youtube/oauth/callback?code=auth-code&state=valid-state")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cb_ok.status(), StatusCode::OK);
        let cb_html = String::from_utf8_lossy(
            &axum::body::to_bytes(cb_ok.into_body(), 65536)
                .await
                .unwrap(),
        )
        .to_string();
        assert!(cb_html.contains("Demo Account"));
        assert!(cb_html.contains("BroadcastChannel('monarr-youtube-oauth')"));
        assert!(cb_html.contains("monarr_yt_oauth_result"));
    }

    #[tokio::test]
    async fn wave2_web_security_enforces_mcp_token_csrf_media_auth_bind_and_search_redaction() {
        // 1. Fail-closed non-loopback bind check.
        let unauth_non_loop = WebConfig {
            bind_addr: "0.0.0.0:8787".into(),
            auth_token: None,
            allow_unauthenticated_non_loopback: false,
            ..Default::default()
        };
        assert!(validate_web_bind_security(&unauth_non_loop).is_err());
        let allowed_with_token = WebConfig {
            bind_addr: "0.0.0.0:8787".into(),
            auth_token: Some(SecretString::new("tok")),
            ..Default::default()
        };
        assert!(validate_web_bind_security(&allowed_with_token).is_ok());
        assert!(validate_web_bind_security(&WebConfig::default()).is_ok());

        // 2. Search URL caching & redaction preserves grab resolution.
        let mut search_payload = json!({
            "results": [{
                "id": "99001",
                "indexer_id": "btn-rpc",
                "title": "Severance.S02E01.1080p",
                "download_url": "https://broadcasthe.net/torrents.php?action=download&id=99001&authkey=ak_secret&torrent_pass=tp_secret"
            }]
        });
        cache_and_redact_search_urls(&mut search_payload);
        let red_str = search_payload.to_string();
        assert!(!red_str.contains("ak_secret"));
        assert!(!red_str.contains("tp_secret"));
        assert!(red_str.contains("REDACTED"));

        let mut grab_req = json!({
            "candidate": search_payload["results"][0].clone()
        });
        resolve_cached_search_url(&mut grab_req);
        assert!(grab_req["candidate"]["download_url"]
            .as_str()
            .unwrap()
            .contains("ak_secret"));

        // 3. Dedicated McpConfig::auth_token + CSRF + /media non-loopback auth.
        let mut monarr_cfg = MonarrConfig::default();
        monarr_cfg.web.auth_token = Some(SecretString::new("web-secret"));
        monarr_cfg.web.enable_mcp_http = true;
        monarr_cfg.mcp.auth_token = Some(SecretString::new("dedicated-mcp-secret"));
        let control = Arc::new(TestControl::with_cfg(monarr_cfg.clone()));
        let mcp = McpServer::with_config(
            Arc::clone(&control) as Arc<dyn ControlPlane>,
            monarr_cfg.mcp.clone(),
        );
        let state = WebAppState {
            cfg: monarr_cfg.web.clone(),
            control,
            mcp: Some(Arc::new(mcp)),
            events: EventBus::default(),
        };
        let media_router = Router::new().route("/test.mkv", get(|| async { "ok" }));
        let app = build_router(state, Some(media_router));

        // /mcp refuses web-secret when McpConfig::auth_token is configured, accepts dedicated token.
        let mcp_bad = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(header::AUTHORIZATION, "Bearer web-secret")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mcp_bad.status(), StatusCode::UNAUTHORIZED);

        let mcp_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(header::AUTHORIZATION, "Bearer dedicated-mcp-secret")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mcp_ok.status(), StatusCode::OK);

        // Cross-origin POST blocked by CSRF middleware.
        let csrf_bad = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/guardian/prune")
                    .header(header::HOST, "localhost:8787")
                    .header(header::ORIGIN, "https://evil.example")
                    .header(header::AUTHORIZATION, "Bearer web-secret")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(csrf_bad.status(), StatusCode::FORBIDDEN);

        // Non-loopback /media/* without auth is rejected (401); with Bearer token is allowed.
        let mut media_unauth_req = Request::builder()
            .uri("/media/test.mkv")
            .body(Body::empty())
            .unwrap();
        media_unauth_req
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 42], 5555))));
        let media_unauth = app.clone().oneshot(media_unauth_req).await.unwrap();
        assert_eq!(media_unauth.status(), StatusCode::UNAUTHORIZED);

        let mut media_auth_req = Request::builder()
            .uri("/media/test.mkv")
            .header(header::AUTHORIZATION, "Bearer web-secret")
            .body(Body::empty())
            .unwrap();
        media_auth_req
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 42], 5555))));
        let media_auth = app.oneshot(media_auth_req).await.unwrap();
        assert_eq!(media_auth.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn secrets_and_btn_guardian_routes_enforce_auth_and_never_echo_plaintext() {
        let mut cfg = MonarrConfig::default();
        cfg.web.auth_token = Some(SecretString::new("web-secret"));
        let tc = Arc::new(TestControl::with_cfg(cfg.clone()));

        let state = WebAppState {
            cfg: cfg.web.clone(),
            control: tc as Arc<dyn ControlPlane>,
            mcp: None,
            events: EventBus::default(),
        };
        let app = build_router(state, None);

        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/secrets")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let set_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/secrets/btn.api_key")
                    .header(header::AUTHORIZATION, "Bearer web-secret")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"value":"super_secret_btn_key_123456","verify":false}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(set_resp.status(), StatusCode::OK);
        let set_bytes = axum::body::to_bytes(set_resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let set_text = String::from_utf8_lossy(&set_bytes);
        assert!(set_text.contains("btn.api_key"));
        assert!(!set_text.contains("super_secret_btn_key"));

        let list_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/secrets")
                    .header(header::AUTHORIZATION, "Bearer web-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(list_resp.status(), StatusCode::OK);

        let test_secret = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/secrets/btn.api_key/test")
                    .header(header::AUTHORIZATION, "Bearer web-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(test_secret.status(), StatusCode::OK);
        let test_bytes = axum::body::to_bytes(test_secret.into_body(), 16 * 1024)
            .await
            .unwrap();
        let test_json: Value = serde_json::from_slice(&test_bytes).unwrap();
        assert_eq!(test_json["ok"], true);
        assert_eq!(test_json["key"], "btn.api_key");

        let hide_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/secrets/visibility")
                    .header(header::AUTHORIZATION, "Bearer web-secret")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"action":"hide","id":"hdbits"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(hide_resp.status(), StatusCode::OK);
        let hide_bytes = axum::body::to_bytes(hide_resp.into_body(), 16 * 1024)
            .await
            .unwrap();
        let hide_json: Value = serde_json::from_slice(&hide_bytes).unwrap();
        assert_eq!(hide_json["hidden_slots"], json!(["hdbits"]));

        let btn_acct = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/guardian/btn-account")
                    .header(header::AUTHORIZATION, "Bearer web-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(btn_acct.status(), StatusCode::OK);

        let btn_intel = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/guardian/btn-intel")
                    .header(header::AUTHORIZATION, "Bearer web-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(btn_intel.status(), StatusCode::OK);

        let xseed_hashes = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/crossseed/btn-hashes")
                    .header(header::AUTHORIZATION, "Bearer web-secret")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"hashes":["1111111111111111111111111111111111111111"]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(xseed_hashes.status(), StatusCode::OK);

        let raw_pk_url = "0123456789abcdef0123456789ab99zz";
        let raw_url = format!("https://landof.tv/{raw_pk_url}/announce");
        let extract_url = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/secrets/extract-passkey")
                    .header(header::AUTHORIZATION, "Bearer web-secret")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&json!({ "announce_url": raw_url })).unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(extract_url.status(), StatusCode::OK);
        let extract_url_body = String::from_utf8(
            axum::body::to_bytes(extract_url.into_body(), 64 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(!extract_url_body.contains(raw_pk_url));
        assert!(!extract_url_body.contains("landof.tv/"));
        assert!(extract_url_body.contains("btn.passkey"));
        assert!(extract_url_body.contains("••••99zz"));

        let raw_pk_tor = "fedcba9876543210fedcba987654xy12";
        let ann = format!("https://landof.tv/{raw_pk_tor}/announce");
        let mut torrent = Vec::new();
        torrent.push(b'd');
        torrent.extend_from_slice(b"8:announce");
        torrent.extend_from_slice(format!("{}:{}", ann.len(), ann).as_bytes());
        torrent.extend_from_slice(b"4:infod6:lengthi10e4:name4:test6:pieces2:\xff\x00ee");
        let b64 = monarr_core::encode_torrent_bytes_base64(&torrent).unwrap();
        let extract_tor = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/secrets/extract-passkey")
                    .header(header::AUTHORIZATION, "Bearer web-secret")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&json!({ "torrent_base64": b64.as_str() })).unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(extract_tor.status(), StatusCode::OK);
        let extract_tor_body = String::from_utf8(
            axum::body::to_bytes(extract_tor.into_body(), 64 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(!extract_tor_body.contains(raw_pk_tor));
        assert!(extract_tor_body.contains("btn.passkey"));
        assert!(extract_tor_body.contains("••••xy12"));
    }

    #[tokio::test]
    async fn native_indexers_routes_enforce_auth_lock_and_never_echo_credentials() {
        let mut cfg = MonarrConfig::default();
        cfg.web.auth_token = Some(SecretString::new("web-secret"));
        let tc = Arc::new(TestControl::with_cfg(cfg.clone()));

        let state = WebAppState {
            cfg: cfg.web.clone(),
            control: Arc::clone(&tc) as Arc<dyn ControlPlane>,
            mcp: None,
            events: EventBus::default(),
        };
        let app = build_router(state, None);

        // Unauthenticated requests are rejected with 401.
        for (method, uri) in [
            ("GET", "/api/v1/indexers/presets"),
            ("POST", "/api/v1/indexers"),
            ("DELETE", "/api/v1/indexers/ptp-native"),
        ] {
            let unauth = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED, "{method} {uri}");
        }

        // Authenticated GET /api/v1/indexers/presets returns groups and presets.
        let presets_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/indexers/presets")
                    .header(header::AUTHORIZATION, "Bearer web-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(presets_resp.status(), StatusCode::OK);
        let presets_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(presets_resp.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(
            presets_json["presets"]
                .as_array()
                .is_some_and(|a| a.iter().any(|p| p["id"] == "ptp")),
            "expected ptp preset in /api/v1/indexers/presets"
        );

        // Authenticated POST /api/v1/indexers saves indexer without echoing credentials.
        let secret_user = "ptp_super_secret_user_9988";
        let secret_key = "ptp_super_secret_apikey_7766";
        let upsert_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/indexers")
                    .header(header::AUTHORIZATION, "Bearer web-secret")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "preset_id": "ptp",
                            "name": "PassThePopcorn",
                            "kind": "ptp",
                            "url": "https://passthepopcorn.me",
                            "priority": 10,
                            "requests_per_minute": 12,
                            "categories": [2000],
                            "enabled": true,
                            "hunt_enabled": true,
                            "privacy": "private",
                            "credentials": {
                                "api_user": secret_user,
                                "api_key": secret_key
                            },
                            "extra_params": {},
                            "verify": true
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(upsert_resp.status(), StatusCode::OK);
        let upsert_text = String::from_utf8(
            axum::body::to_bytes(upsert_resp.into_body(), 64 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(!upsert_text.contains(secret_user));
        assert!(!upsert_text.contains(secret_key));
        assert!(upsert_text.contains("PassThePopcorn"));

        // Mutation lock blocks POST and DELETE with 403 FORBIDDEN.
        tc.cfg.write().await.general.lock_runtime_mutations = true;
        let locked_post = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/indexers")
                    .header(header::AUTHORIZATION, "Bearer web-secret")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"preset_id":"btn","name":"BTN","kind":"btn","url":"https://api.broadcasthe.net"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(locked_post.status(), StatusCode::FORBIDDEN);
        let locked_del = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/v1/indexers/ptp-native")
                    .header(header::AUTHORIZATION, "Bearer web-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(locked_del.status(), StatusCode::FORBIDDEN);
        tc.cfg.write().await.general.lock_runtime_mutations = false;

        // Authenticated DELETE /api/v1/indexers/{id} removes it, then returns 404 on repeat.
        let del_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/v1/indexers/ptp-native")
                    .header(header::AUTHORIZATION, "Bearer web-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_resp.status(), StatusCode::OK);

        let del_missing = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/v1/indexers/ptp-native")
                    .header(header::AUTHORIZATION, "Bearer web-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_missing.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn web_telemetry_enforces_auth_and_records_http_and_client_errors() {
        let control: Arc<dyn ControlPlane> =
            Arc::new(TestControl::with_cfg(MonarrConfig::default()));
        let state = WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("tel-secret")),
                ..Default::default()
            },
            control,
            mcp: None,
            events: EventBus::default(),
        };
        let app = build_router(state, None);

        // Unauthenticated GET & POST must be rejected (and still counted in HTTP telemetry).
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/web/telemetry")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let report_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/web/telemetry/client-error")
                    .header(header::AUTHORIZATION, "Bearer tel-secret")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "kind": "error",
                            "message": "ReferenceError: boom is not defined",
                            "source": "app.js",
                            "line": 42,
                            "col": 7,
                            "tab": "automation"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(report_resp.status(), StatusCode::OK);

        let tel_resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/web/telemetry")
                    .header(header::AUTHORIZATION, "Bearer tel-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(tel_resp.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(tel_resp.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["http"]["status_4xx"], 1);
        assert_eq!(body["http"]["in_flight"], 1);
        assert_eq!(body["client_error_count"], 1);
        assert_eq!(
            body["recent_client_errors"][0]["message"],
            "ReferenceError: boom is not defined"
        );
        assert_eq!(body["recent_client_errors"][0]["tab"], "automation");
    }

    #[tokio::test]
    async fn active_error_stack_captures_publishes_live_event_toggles_and_dismisses() {
        let control: Arc<dyn ControlPlane> =
            Arc::new(TestControl::with_cfg(MonarrConfig::default()));
        let events = EventBus::default();
        let mut rx = events.subscribe();
        let state = WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("err-secret")),
                ..Default::default()
            },
            control,
            mcp: None,
            events,
        };
        let app = build_router(state, None);

        // Disable auto-remediate so test does not hit assistant sidecar URL
        let cfg_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/web/errors/config")
                    .header(header::AUTHORIZATION, "Bearer err-secret")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&json!({ "auto_remediate_enabled": false })).unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cfg_resp.status(), StatusCode::OK);

        let report_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/web/telemetry/client-error")
                    .header(header::AUTHORIZATION, "Bearer err-secret")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "kind": "api_error",
                            "severity": "error",
                            "message": "TypeError: cannot read settings",
                            "source": "app.js",
                            "tab": "rules"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(report_resp.status(), StatusCode::OK);
        let report_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(report_resp.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let fp = report_json["fingerprint"].as_str().unwrap().to_string();

        // Live event must be emitted immediately on EventBus
        let ev = rx.recv().await.unwrap();
        assert!(matches!(
            ev,
            MonarrEvent::SiteErrorCaptured {
                ref fingerprint,
                ref route_or_tab,
                ..
            } if fingerprint == &fp && route_or_tab == "rules"
        ));

        let list_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/web/errors")
                    .header(header::AUTHORIZATION, "Bearer err-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(list_resp.status(), StatusCode::OK);
        let list_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(list_resp.into_body(), 32 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(list_json["active_count"], 1);
        assert_eq!(list_json["auto_remediate_enabled"], false);
        assert_eq!(list_json["items"][0]["fingerprint"], fp);

        // Dismiss removes it from active_count
        let dismiss_resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/v1/web/errors/{fp}/dismiss"))
                    .header(header::AUTHORIZATION, "Bearer err-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dismiss_resp.status(), StatusCode::OK);
        let dismiss_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(dismiss_resp.into_body(), 32 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(dismiss_json["active_count"], 0);
    }

    #[tokio::test]
    async fn assistant_incidents_and_auto_remediate_enforce_auth() {
        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("secret-token")),
                    ..Default::default()
                },
                control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        let r_inc = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/assistant/incidents")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_inc.status(), StatusCode::UNAUTHORIZED);

        let r_auto = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/assistant/auto-remediate")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "fingerprint": "test:1" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_auto.status(), StatusCode::UNAUTHORIZED);

        // Unauthenticated /api/v1/assistant/config must not flip auto_remediate_enabled
        let r_cfg_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/assistant/config")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "auto_triage_enabled": false }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_cfg_unauth.status(), StatusCode::UNAUTHORIZED);

        let r_err_list = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/web/errors")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let err_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(r_err_list.into_body(), 32 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(err_json["auto_remediate_enabled"], true);

        // Merge endpoint enforces auth and fail-closed config flag
        let r_merge_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/assistant/incidents/inc-1/merge")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "head_sha": "abc" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_merge_unauth.status(), StatusCode::UNAUTHORIZED);

        let r_merge_forbidden = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/assistant/incidents/inc-1/merge")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "head_sha": "abc" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_merge_forbidden.status(), StatusCode::FORBIDDEN);

        // Verification endpoint enforces auth and rejects path traversal / invalid ids
        let r_ver_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/assistant/incidents/inc-1/verification")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "head_sha": "abc", "status": "pass" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_ver_unauth.status(), StatusCode::UNAUTHORIZED);

        let r_ver_bad = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/assistant/incidents/inc%2E%2Ebad/verification")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "head_sha": "abc", "status": "pass" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_ver_bad.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn single_flight_cache_coalesces_concurrent_fetches_and_invalidates() {
        let cache = Arc::new(SingleFlightCache::<usize>::new(Duration::from_secs(30)));
        let calls = Arc::new(AtomicU64::new(0));

        let mut handles = Vec::new();
        for _ in 0..16 {
            let c = Arc::clone(&cache);
            let n = Arc::clone(&calls);
            handles.push(tokio::spawn(async move {
                c.get_or_fetch(|| async {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    let v = n.fetch_add(1, Ordering::SeqCst) + 1;
                    Ok(v as usize)
                })
                .await
                .unwrap()
            }));
        }
        for h in handles {
            let val = h.await.unwrap();
            assert_eq!(*val, 1);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        cache.invalidate().await;
        let next = cache
            .get_or_fetch(|| async {
                let v = calls.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(v as usize)
            })
            .await
            .unwrap();
        assert_eq!(*next, 2);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn ws_events_releases_active_guard_on_client_close_without_events() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let app = build_router(
            WebAppState {
                cfg: WebConfig::default(),
                control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET /ws/events HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
        );
        tcp.write_all(req.as_bytes()).await.unwrap();
        let mut buf = [0u8; 512];
        let n = tcp.read(&mut buf).await.unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).contains("101 Switching Protocols"));
        tokio::time::sleep(Duration::from_millis(50)).await;

        let tel_url = format!("http://{addr}/api/v1/web/telemetry");
        let client = reqwest::Client::new();
        let before: Value = client
            .get(&tel_url)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(before["websocket"]["ws_events_active"], 1);

        // Send masked RFC 6455 Close(1000) frame and verify clean Close echo (0x88) before TCP shutdown
        tcp.write_all(&[0x88, 0x82, 0x00, 0x00, 0x00, 0x00, 0x03, 0xe8])
            .await
            .unwrap();
        let mut close_buf = [0u8; 64];
        let close_n = tokio::time::timeout(Duration::from_secs(2), tcp.read(&mut close_buf))
            .await
            .expect("server should echo Close frame")
            .unwrap();
        assert!(
            close_n >= 2 && (close_buf[0] & 0x0f) == 0x08,
            "expected WS Close frame (0x88), got close_n={close_n}, bytes={:?}",
            &close_buf[..close_n]
        );

        let _ = tcp.shutdown().await;
        drop(tcp);

        let mut released = false;
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(25)).await;
            let after: Value = client
                .get(&tel_url)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if after["websocket"]["ws_events_active"] == 0 {
                released = true;
                break;
            }
        }
        server.abort();
        assert!(
            released,
            "ws_events_active should return to 0 on client close"
        );
    }

    #[tokio::test]
    async fn web_read_cache_prunes_expired_entries_and_ignores_fuzz_keys() {
        assert!(is_cacheable_unreleased_stage(None));
        assert!(is_cacheable_unreleased_stage(Some("in_cinemas")));
        assert!(!is_cacheable_unreleased_stage(Some("../etc/passwd")));
        assert!(is_cacheable_calendar_params(Some("2026-12-01"), None, None));
        assert!(!is_cacheable_calendar_params(
            Some("not a date with spaces"),
            None,
            None
        ));
        assert!(is_cacheable_globe_hash(Some(
            "0123456789abcdef0123456789abcdef01234567"
        )));
        assert!(!is_cacheable_globe_hash(Some("../../etc/passwd")));

        let cache = SingleFlightCache::<usize>::new(Duration::from_millis(5));
        let v1 = cache.get_or_fetch(|| async { Ok(42usize) }).await.unwrap();
        assert_eq!(*v1, 42);
        assert!(!cache.prune_if_expired(Duration::from_secs(5)).await);
        tokio::time::sleep(Duration::from_millis(15)).await;
        assert!(cache.prune_if_expired(Duration::from_millis(10)).await);
        let v2 = cache.get_or_fetch(|| async { Ok(99usize) }).await.unwrap();
        assert_eq!(*v2, 99);
    }

    #[tokio::test]
    async fn web_read_cache_library_enrichment_matches_and_wanted_full_skips_dom_cache() {
        struct CompactCacheMock {
            item: CatalogItem,
        }
        #[async_trait]
        impl ControlPlane for CompactCacheMock {
            async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
                Ok(())
            }
            async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
                Ok(())
            }
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: "m".into(),
                    description: "d".into(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn list_library(&self, _kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
                Ok(vec![self.item.clone()])
            }
            async fn wanted_missing(&self, _kind: Option<MediaKind>) -> Result<Value> {
                Ok(json!({ "count": 1, "items": [{ "id": "m1", "title": "Sample" }] }))
            }
        }

        let now = chrono::Utc::now();
        let item = CatalogItem {
            id: "m1".into(),
            kind: MediaKind::Movie,
            title: "Sample Film".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: std::path::PathBuf::from("/movies"),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let st = WebAppState {
            cfg: WebConfig::default(),
            control: Arc::new(CompactCacheMock { item: item.clone() }),
            mcp: None,
            events: EventBus::default(),
        };
        let cache = WebReadCache::new();
        let full_lib_bytes = cache.get_library_full_json(&st).await.unwrap();
        let parsed_lib: Value = serde_json::from_slice(&full_lib_bytes).unwrap();
        assert_eq!(parsed_lib["total"], 1);
        assert_eq!(
            parsed_lib["items"][0],
            enrich_library_item_value(&item, now)
        );

        let cache2 = Arc::new(WebReadCache::new());
        let resp = api_wanted_missing(
            State(st),
            Extension(Arc::clone(&cache2)),
            HeaderMap::new(),
            Query(WantedParams {
                kind: None,
                stage: None,
                q: None,
                offset: None,
                limit: None,
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(cache2.wanted_missing.lock().unwrap().is_empty());
        assert_eq!(cache2.wanted_full_json.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn plex_routes_shadow_guard_and_signed_artwork_proxy_work() {
        struct PlexWebMockControl {
            locked: bool,
        }
        #[async_trait]
        impl ControlPlane for PlexWebMockControl {
            async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
                Ok(())
            }
            async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
                Ok(())
            }
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: "p".into(),
                    description: "d".into(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn list_library(&self, _kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
                Ok(vec![CatalogItem {
                    id: "sonarr:10".into(),
                    kind: MediaKind::Tv,
                    title: "Local Kids Show".into(),
                    year: Some(2024),
                    external_id: None,
                    monitored: true,
                    quality_profile: "default".into(),
                    root_path: std::path::PathBuf::from("/tv/kids"),
                    status: "available".into(),
                    metadata_json: json!({}),
                    created_at: chrono::Utc::now(),
                    updated_at: chrono::Utc::now(),
                }])
            }
            async fn plex_status(&self) -> Result<Value> {
                Ok(json!({ "configured": true, "enabled": true }))
            }
            async fn plex_sessions(&self) -> Result<Value> {
                Ok(json!({ "count": 0, "sessions": [] }))
            }
            async fn plex_drift(&self) -> Result<Value> {
                Ok(json!({ "counts": { "missing_in_plex": 0 } }))
            }
            async fn plex_scan(&self, req: Value) -> Result<Value> {
                let dry = req.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
                if self.locked && !dry {
                    return Err(MonarrError::Policy("mutations locked".into()));
                }
                Ok(json!({ "section_key": "2", "dry_run": dry }))
            }
            async fn plex_artwork_signed(
                &self,
                item_id: &str,
                _exp: i64,
                sig: &str,
            ) -> Result<(Vec<u8>, String)> {
                if sig != "good-sig" {
                    return Err(MonarrError::Policy("invalid signature".into()));
                }
                Ok((
                    format!("img-{item_id}").into_bytes(),
                    "image/jpeg".to_string(),
                ))
            }
            async fn plex_library_enrichment(&self) -> Result<Value> {
                Ok(json!({
                    "artwork_mode": "fallback",
                    "items": {
                        "sonarr:10": {
                            "matched": true,
                            "view_count": 2,
                            "signed_artwork_url": "/api/v1/artwork/sonarr%3A10?exp=9999999999&sig=good-sig"
                        }
                    }
                }))
            }
        }

        let cfg = WebConfig {
            auth_token: Some(SecretString::new("plex-web-tok")),
            ..Default::default()
        };
        let app = build_router(
            WebAppState {
                cfg,
                control: Arc::new(PlexWebMockControl { locked: true }),
                mcp: None,
                events: monarr_core::EventBus::new(16),
            },
            None,
        );

        // 1. Authenticated GET /api/v1/plex/status & /api/v1/library enrichment
        let st_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/status")
                    .header(header::AUTHORIZATION, "Bearer plex-web-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(st_res.status(), StatusCode::OK);

        let lib_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/library?kind=tv")
                    .header(header::AUTHORIZATION, "Bearer plex-web-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(lib_res.status(), StatusCode::OK);
        let lib_bytes = axum::body::to_bytes(lib_res.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let lib_json: Value = serde_json::from_slice(&lib_bytes).unwrap();
        assert_eq!(
            lib_json["items"][0]["metadata_json"]["poster_url"],
            "/api/v1/artwork/sonarr%3A10?exp=9999999999&sig=good-sig"
        );
        assert_eq!(lib_json["items"][0]["plex"]["view_count"], 2);

        // 2. Shadow lock returns 403 on live POST /api/v1/plex/scan
        let scan_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/plex/scan")
                    .header(header::AUTHORIZATION, "Bearer plex-web-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"path":"/tv/kids"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(scan_res.status(), StatusCode::FORBIDDEN);

        // 3. Artwork proxy rejects bad signature with 403 and serves valid signature with 200 (no Bearer needed)
        let bad_art = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/artwork/sonarr:10?exp=9999999999&sig=bad")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_art.status(), StatusCode::FORBIDDEN);

        let good_art = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/artwork/sonarr:10?exp=9999999999&sig=good-sig")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(good_art.status(), StatusCode::OK);
        assert_eq!(
            good_art.headers().get("x-content-type-options").unwrap(),
            "nosniff"
        );
    }

    #[tokio::test]
    async fn native_metadata_routes_and_artwork_pin_work() {
        struct MetaWebMockControl;
        #[async_trait]
        impl ControlPlane for MetaWebMockControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: "m".into(),
                    description: "d".into(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn metadata_status(&self) -> Result<Value> {
                Ok(json!({
                    "tmdb_configured": true,
                    "coverage": { "total_items": 10, "missing_poster": 1, "missing_fanart": 2 }
                }))
            }
            async fn metadata_lookup(
                &self,
                kind: &str,
                query: &str,
                _year: Option<i32>,
            ) -> Result<Value> {
                Ok(json!({
                    "kind": kind,
                    "query": query,
                    "tmdb_configured": true,
                    "candidates": [{ "title": "Arrival", "year": 2016, "tmdb_id": 329865 }]
                }))
            }
            async fn metadata_refresh(&self, req: Value) -> Result<Value> {
                Ok(json!({ "processed": 2, "updated": 2, "req": req }))
            }
            async fn artwork_candidates(&self, item_id: &str, kind: &str) -> Result<Value> {
                Ok(json!({
                    "item_id": item_id,
                    "kind": kind,
                    "candidates": [{ "source": "tmdb", "kind": kind, "source_ref": "https://image.tmdb.org/t/p/w1280/a.jpg" }]
                }))
            }
            async fn artwork_pin(&self, item_id: &str, req: Value) -> Result<Value> {
                Ok(json!({ "status": "pinned", "item_id": item_id, "kind": req["kind"] }))
            }
            async fn artwork_signed(
                &self,
                item_id: &str,
                kind: &str,
                _season: i32,
                _source: Option<&str>,
                _exp: i64,
                sig: &str,
            ) -> Result<(Vec<u8>, String)> {
                if item_id == "mov:1" && kind == "fanart" && sig == "fanart-sig" {
                    return Ok((vec![0xFF, 0xD8, 0xFF, 0xE0], "image/jpeg".to_string()));
                }
                Err(MonarrError::Policy("bad sig".into()))
            }
        }

        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(monarr_core::SecretString::new("meta-tok")),
                    ..WebConfig::default()
                },
                control: Arc::new(MetaWebMockControl),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        let st = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/metadata/status")
                    .header(header::AUTHORIZATION, "Bearer meta-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(st.status(), StatusCode::OK);

        let lk = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/metadata/lookup?kind=movie&q=Arrival")
                    .header(header::AUTHORIZATION, "Bearer meta-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(lk.status(), StatusCode::OK);

        let rf = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/metadata/refresh")
                    .header(header::AUTHORIZATION, "Bearer meta-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rf.status(), StatusCode::OK);

        let cand = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/library/mov:1/artwork/candidates?kind=fanart")
                    .header(header::AUTHORIZATION, "Bearer meta-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cand.status(), StatusCode::OK);

        let pin = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/library/mov:1/artwork/pin")
                    .header(header::AUTHORIZATION, "Bearer meta-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"kind":"fanart","source":"tmdb","source_ref":"https://image.tmdb.org/t/p/w1280/a.jpg"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(pin.status(), StatusCode::OK);

        let fan = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/artwork/mov:1?kind=fanart&exp=9999999999&sig=fanart-sig")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(fan.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn cutover_readiness_enforces_auth_and_returns_checks() {
        struct CutoverMockControl;
        #[async_trait]
        impl ControlPlane for CutoverMockControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "status": "ok" }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                Vec::new()
            }
            async fn toggle_module(
                &self,
                _id: ModuleId,
                _enabled: bool,
            ) -> Result<ModuleDescriptor> {
                Err(MonarrError::Policy("not used".into()))
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn cutover_readiness(&self) -> Result<Value> {
                Ok(json!({
                    "mode": "canary_shadow",
                    "lock_runtime_mutations": true,
                    "allow_tv_mutations_in_shadow": true,
                    "allow_movie_mutations_in_shadow": false,
                    "tv_automation": { "enabled": true, "dry_run": false, "canary_count": 2 },
                    "movie_automation": { "enabled": false, "dry_run": true, "canary_count": 0 },
                    "qbittorrent": {
                        "configured": true,
                        "instance_count": 1,
                        "read_only": true,
                        "allowed_write_categories": ["tv-canary"]
                    },
                    "guardian": { "dry_run": true, "lock_dry_run": true },
                    "racer": { "listen_only": true },
                    "plex": {
                        "enabled": true,
                        "configured": true,
                        "media_plex_configured": true,
                        "path_mappings_count": 0
                    },
                    "rss_mib": 64.5,
                    "checks": [
                        { "id": "shadow_lock", "label": "Mutation Policy", "status": "ok", "detail": "canary_shadow" },
                        { "id": "qbittorrent", "label": "qBittorrent Write Scope", "status": "ok", "detail": "scoped" },
                        { "id": "plex_paths", "label": "Plex Integration & Path Mappings", "status": "ok", "detail": "media plex configured" },
                        { "id": "guardian", "label": "HnR Guardian Dry-Run Guard", "status": "ok", "detail": "dry_run=true" },
                        { "id": "bt_whitelist", "label": "qBittorrent External Client Whitelist", "status": "ok", "detail": "qBittorrent fleet instances configured: 1" },
                        { "id": "memory_headroom", "label": "Container RSS Headroom", "status": "ok", "detail": "64.5 MiB RSS" }
                    ]
                }))
            }
        }

        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("cutover-tok")),
                    ..WebConfig::default()
                },
                control: Arc::new(CutoverMockControl),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        let no_auth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/system/cutover-readiness")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(
            matches!(
                no_auth.status(),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
            ),
            "expected 401 or 403 without token, got {}",
            no_auth.status()
        );

        let bad_auth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/system/cutover-readiness")
                    .header(header::AUTHORIZATION, "Bearer wrong-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(
            matches!(
                bad_auth.status(),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
            ),
            "expected 401 or 403 with invalid token, got {}",
            bad_auth.status()
        );

        let ok_resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/system/cutover-readiness")
                    .header(header::AUTHORIZATION, "Bearer cutover-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_resp.status(), StatusCode::OK);
        let body_bytes = axum::body::to_bytes(ok_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&body_bytes).unwrap();
        assert_eq!(body["mode"], "canary_shadow");
        assert_eq!(body["plex"]["configured"], true);
        assert_eq!(body["plex"]["media_plex_configured"], true);
        let checks = body["checks"].as_array().unwrap();
        assert_eq!(checks.len(), 6);
        let ids: Vec<&str> = checks
            .iter()
            .filter_map(|c| c.get("id").and_then(Value::as_str))
            .collect();
        for expected in [
            "shadow_lock",
            "qbittorrent",
            "plex_paths",
            "guardian",
            "bt_whitelist",
            "memory_headroom",
        ] {
            assert!(ids.contains(&expected), "missing check id {expected}");
        }
    }

    #[test]
    fn normalize_route_path_and_assistant_telemetry_exemptions() {
        assert_eq!(
            normalize_route_path(
                "/api/v1/assistant/incidents/inc-1796351322265-b82d85/verification"
            ),
            "/api/v1/assistant/incidents/:id/verification"
        );
        assert_eq!(
            normalize_route_path("/api/v1/assistant/incidents/inc-1/merge"),
            "/api/v1/assistant/incidents/:id/merge"
        );
        assert_eq!(
            slow_threshold_ms_for_path("/api/v1/assistant/incidents/:id/verification"),
            60_000
        );
        assert_eq!(slow_threshold_ms_for_path("/api/v1/horizon/sync"), 180_000);
        assert_eq!(slow_threshold_ms_for_path("/api/v1/guardian/prune"), 35_000);
        assert_eq!(
            slow_threshold_ms_for_path("/api/v1/guardian/orphans/scan"),
            35_000
        );
        assert_eq!(slow_threshold_ms_for_path("/sonarr/api/v3/command"), 10_000);
        assert_eq!(slow_threshold_ms_for_path("/radarr/api/v3/command"), 10_000);
        assert_eq!(slow_threshold_ms_for_path("/api/v1/library"), 3_000);
        assert!(!should_capture_http_site_error(
            "/api/v1/assistant/incidents/:id/verification",
            200
        ));
        assert!(!should_capture_http_site_error(
            "/api/v1/assistant/incidents/:id/merge",
            200
        ));
        assert!(should_capture_http_site_error(
            "/api/v1/assistant/incidents/:id/verification",
            502
        ));
        assert!(!should_capture_http_site_error(
            "/api/v1/assistant/auth/start",
            500
        ));
        assert!(should_capture_http_site_error("/api/v1/library", 200));

        // Per-ID route normalization across artwork, library, tv, tv-alerts, errors, livetv, media
        assert_eq!(
            normalize_route_path("/api/v1/artwork/sonarr%3A371980"),
            "/api/v1/artwork/:id"
        );
        assert_eq!(
            normalize_route_path("/api/v1/artwork/radarr:123"),
            "/api/v1/artwork/:id"
        );
        assert_eq!(
            normalize_route_path("/api/v1/posters/col-2026"),
            "/api/v1/posters/:id"
        );
        assert_eq!(
            normalize_route_path("/api/v1/library/sonarr%3A10/nodes"),
            "/api/v1/library/:id/nodes"
        );
        assert_eq!(
            normalize_route_path("/api/v1/library/sonarr:10/artwork/candidates"),
            "/api/v1/library/:id/artwork/candidates"
        );
        assert_eq!(
            normalize_route_path("/api/v1/library/wall"),
            "/api/v1/library/wall"
        );
        assert_eq!(
            normalize_route_path("/api/v1/tv/sonarr:400/monitor"),
            "/api/v1/tv/:id/monitor"
        );
        assert_eq!(
            normalize_route_path("/api/v1/tv/release-metrics"),
            "/api/v1/tv/release-metrics"
        );
        assert_eq!(
            normalize_route_path("/api/v1/tv-alerts/alert-abc/clear"),
            "/api/v1/tv-alerts/:id/clear"
        );
        assert_eq!(
            normalize_route_path("/api/v1/tv-alerts/clear-all"),
            "/api/v1/tv-alerts/clear-all"
        );
        assert_eq!(
            normalize_route_path("/api/v1/web/errors/http-slow:get:1b682bd5/dismiss"),
            "/api/v1/web/errors/:id/dismiss"
        );
        assert_eq!(
            normalize_route_path("/api/v1/web/errors/config"),
            "/api/v1/web/errors/config"
        );
        assert_eq!(
            normalize_route_path("/api/v1/livetv/channels/page"),
            "/api/v1/livetv/channels/page"
        );
        assert_eq!(
            normalize_route_path("/api/v1/livetv/channels/ch-hbo-1"),
            "/api/v1/livetv/channels/:id"
        );
        assert_eq!(
            normalize_route_path("/media/Videos/file-123/stream"),
            "/media/Videos/:id/stream"
        );
        assert_eq!(
            normalize_route_path("/media/stream/file-123"),
            "/media/stream/:id"
        );
        assert_eq!(
            normalize_route_path("/media/LiveTv/Channels"),
            "/media/LiveTv/Channels"
        );
    }

    #[tokio::test]
    async fn web_telemetry_aggregates_artwork_routes_and_reports_host_rss() {
        let state = WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("tel-norm-secret")),
                ..Default::default()
            },
            control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
            mcp: None,
            events: EventBus::default(),
        };
        let app = build_router(state, None);

        // Hit 75 distinct artwork IDs; they must collapse to a single telemetry bucket
        // instead of saturating the 60-entry `routes` summary list.
        for i in 0..75 {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/api/v1/artwork/sonarr%3A{i}"))
                        .header(header::AUTHORIZATION, "Bearer tel-norm-secret")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        }

        let tel_resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/web/telemetry")
                    .header(header::AUTHORIZATION, "Bearer tel-norm-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(tel_resp.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(tel_resp.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();

        let routes = body["routes"].as_array().unwrap();
        let artwork_entries: Vec<&Value> = routes
            .iter()
            .filter(|r| r["route"] == "GET /api/v1/artwork/:id")
            .collect();
        assert_eq!(artwork_entries.len(), 1);
        assert_eq!(artwork_entries[0]["count"], 75);
        assert!(
            routes.iter().all(|r| r["route"] != "other"),
            "collapsed artwork routes must not overflow telemetry route slots"
        );

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let rss = body["process_rss_bytes"].as_u64().unwrap_or(0);
            assert!(rss > 0, "expected positive process_rss_bytes, got {rss}");
        }
    }

    #[tokio::test]
    async fn api_assistant_status_reflects_sidecar_health() {
        async fn spawn_mock_server(
            status: StatusCode,
            payload: Value,
        ) -> (SocketAddr, tokio::task::JoinHandle<()>) {
            let router = Router::new().fallback(move || {
                let p = payload.clone();
                async move { (status, Json(p)) }
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = tokio::spawn(async move {
                let _ = axum::serve(listener, router).await;
            });
            (addr, handle)
        }

        async fn fetch_status(
            assistant_url: String,
            tv_gateway_url: String,
        ) -> (StatusCode, Value) {
            let state = WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("asst-secret")),
                    assistant_url: Some(assistant_url),
                    tv_gateway_url: Some(tv_gateway_url),
                    ..Default::default()
                },
                control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
                mcp: None,
                events: EventBus::default(),
            };
            let app = build_router(state, None);
            let resp = app
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/assistant/status")
                        .header(header::AUTHORIZATION, "Bearer asst-secret")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let st = resp.status();
            let body: Value = serde_json::from_slice(
                &axum::body::to_bytes(resp.into_body(), 64 * 1024)
                    .await
                    .unwrap(),
            )
            .unwrap();
            (st, body)
        }

        // Bind-and-drop listeners to reserve unreachable ports without hitting a live daemon.
        let dead_l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_a = dead_l1.local_addr().unwrap();
        drop(dead_l1);
        let dead_l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_tv = dead_l2.local_addr().unwrap();
        drop(dead_l2);

        // 1. Both sidecars unreachable -> ok=false, degraded=true
        let (st1, b1) = fetch_status(format!("http://{dead_a}"), format!("http://{dead_tv}")).await;
        assert_eq!(st1, StatusCode::OK);
        assert_eq!(b1["ok"], false);
        assert_eq!(b1["degraded"], true);
        assert_eq!(b1["all_ok"], false);
        assert_eq!(b1["assistant_ok"], false);
        assert_eq!(b1["tv_alerts_ok"], false);
        assert_eq!(b1["assistant"]["ok"], false);
        assert_eq!(b1["tv_alerts"]["ok"], false);

        // 2. Assistant healthy, optional tv_alerts unreachable -> ok=true, degraded=true
        let (ok_a_addr, ok_a_srv) = spawn_mock_server(
            StatusCode::OK,
            json!({ "ok": true, "active_backend": "agy", "active_ready": true }),
        )
        .await;
        let (st2, b2) =
            fetch_status(format!("http://{ok_a_addr}"), format!("http://{dead_tv}")).await;
        assert_eq!(st2, StatusCode::OK);
        assert_eq!(b2["ok"], true);
        assert_eq!(b2["degraded"], true);
        assert_eq!(b2["all_ok"], false);
        assert_eq!(b2["assistant_ok"], true);
        assert_eq!(b2["tv_alerts_ok"], false);

        // 3. Assistant unhealthy (HTTP 503), tv_alerts healthy (HTTP 200 without `ok` key) -> ok=false
        let (bad_a_addr, bad_a_srv) =
            spawn_mock_server(StatusCode::SERVICE_UNAVAILABLE, json!({ "detail": "down" })).await;
        let (ok_tv_addr, ok_tv_srv) =
            spawn_mock_server(StatusCode::OK, json!({ "alerts": [], "count": 0 })).await;
        let (st3, b3) = fetch_status(
            format!("http://{bad_a_addr}"),
            format!("http://{ok_tv_addr}"),
        )
        .await;
        assert_eq!(st3, StatusCode::OK);
        assert_eq!(b3["ok"], false);
        assert_eq!(b3["degraded"], true);
        assert_eq!(b3["all_ok"], false);
        assert_eq!(b3["assistant_ok"], false);
        assert_eq!(b3["tv_alerts_ok"], true);

        // 4. Both sidecars healthy -> ok=true, degraded=false, all_ok=true
        let (st4, b4) = fetch_status(
            format!("http://{ok_a_addr}"),
            format!("http://{ok_tv_addr}"),
        )
        .await;
        assert_eq!(st4, StatusCode::OK);
        assert_eq!(b4["ok"], true);
        assert_eq!(b4["degraded"], false);
        assert_eq!(b4["all_ok"], true);
        assert_eq!(b4["assistant_ok"], true);
        assert_eq!(b4["tv_alerts_ok"], true);

        ok_a_srv.abort();
        bad_a_srv.abort();
        ok_tv_srv.abort();
    }

    #[tokio::test]
    async fn f009_status_cache_lru_eviction_queue_status_and_ws_semaphore() {
        struct CacheProbeControl {
            status_calls: AtomicU64,
            queue_calls: AtomicU64,
            transfers: Vec<TransferInfo>,
        }
        #[async_trait]
        impl ControlPlane for CacheProbeControl {
            async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
                Ok(())
            }
            async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
                Ok(())
            }
            async fn status_json(&self) -> Result<Value> {
                let n = self.status_calls.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(json!({ "ok": true, "call": n }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: "m".into(),
                    description: "d".into(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn secrets_set(&self, key: &str, _req: Value) -> Result<Value> {
                Ok(json!({ "key": key, "saved": true }))
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(self.transfers.clone())
            }
            async fn sonarr_compat_queue(&self) -> Result<Value> {
                self.queue_calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "totalRecords": 99 }))
            }
            async fn radarr_compat_queue(&self) -> Result<Value> {
                self.queue_calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "totalRecords": 99 }))
            }
        }

        let probe = Arc::new(CacheProbeControl {
            status_calls: AtomicU64::new(0),
            queue_calls: AtomicU64::new(0),
            transfers: vec![
                make_transfer(
                    "h1",
                    "Show.S01E01",
                    Some("tv-sonarr"),
                    &[],
                    "downloading",
                    None,
                ),
                make_transfer("h2", "Show.S01E02", Some("tv"), &[], "seeding", None),
                make_transfer("h3", "Movie.2025", Some("radarr"), &[], "error", None),
            ],
        });
        // Adjust h1 and h3 progress < 1.0 so they count as active queue items.
        let mut transfers = probe.transfers.clone();
        transfers[0].progress = 0.5;
        transfers[2].progress = 0.25;
        let probe = Arc::new(CacheProbeControl {
            status_calls: AtomicU64::new(0),
            queue_calls: AtomicU64::new(0),
            transfers,
        });

        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("f009-tok")),
                    enable_sonarr_compat: true,
                    enable_radarr_compat: true,
                    ..Default::default()
                },
                control: Arc::clone(&probe) as Arc<dyn ControlPlane>,
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        // Concurrent /api/v1/status polls share a single cached status_json() fetch.
        let r1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/status")
                    .header(header::AUTHORIZATION, "Bearer f009-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let r2 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/status")
                    .header(header::AUTHORIZATION, "Bearer f009-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r1.status(), StatusCode::OK);
        assert_eq!(r2.status(), StatusCode::OK);
        assert_eq!(probe.status_calls.load(Ordering::SeqCst), 1);

        // Module toggle invalidates status cache.
        let _ = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/modules/indexers/toggle")
                    .header(header::AUTHORIZATION, "Bearer f009-tok")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"enabled":true}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        let _ = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/status")
                    .header(header::AUTHORIZATION, "Bearer f009-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(probe.status_calls.load(Ordering::SeqCst), 2);

        // Config patch and vault mutation invalidate status cache.
        let _ = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/v1/config")
                    .header(header::AUTHORIZATION, "Bearer f009-tok")
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        let _ = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/status")
                    .header(header::AUTHORIZATION, "Bearer f009-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(probe.status_calls.load(Ordering::SeqCst), 3);

        let _ = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/secrets/tmdb.api_key")
                    .header(header::AUTHORIZATION, "Bearer f009-tok")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"value":"abc"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        let _ = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/status")
                    .header(header::AUTHORIZATION, "Bearer f009-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(probe.status_calls.load(Ordering::SeqCst), 4);

        // Single-entry LRU eviction preserves 31 existing entries when 33rd key is inserted.
        let cache = WebReadCache::new();
        for i in 0..33 {
            let k = format!("k{i}");
            let _ = WebReadCache::slot_for_key(&cache.wanted_missing, &k, Duration::from_secs(5));
        }
        {
            let guard = cache.wanted_missing.lock().unwrap();
            assert_eq!(guard.len(), 32);
            assert!(!guard.contains_key("k0"));
            assert!(guard.contains_key("k1"));
            assert!(guard.contains_key("k32"));
        }

        // Sonarr/Radarr queue/status uses lightweight transfers count without calling *_compat_queue.
        let sq = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/sonarr/api/v3/queue/status")
                    .header("X-Api-Key", "f009-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sq.status(), StatusCode::OK);
        let sq_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(sq.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(sq_json["totalCount"], 1);
        assert_eq!(sq_json["errors"], false);

        let rq = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/queue/status")
                    .header("X-Api-Key", "f009-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rq.status(), StatusCode::OK);
        let rq_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(rq.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(rq_json["totalCount"], 1);
        assert_eq!(rq_json["errors"], true);
        assert_eq!(probe.queue_calls.load(Ordering::SeqCst), 0);

        // WebSocket semaphore bounds concurrent connections and returns 503 when exhausted.
        let tel = Arc::new(WebTelemetryState::with_runtime(
            EventBus::default(),
            "http://127.0.0.1:8788".into(),
        ));
        let mut held = Vec::new();
        for _ in 0..MAX_CONCURRENT_WS_CONNECTIONS {
            held.push(tel.try_acquire_ws_permit().expect("permit available"));
        }
        assert!(tel.try_acquire_ws_permit().is_none());
        let limited_app = build_router_with_telemetry(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("f009-tok")),
                    ..Default::default()
                },
                control: probe,
                mcp: None,
                events: EventBus::default(),
            },
            None,
            Arc::clone(&tel),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, limited_app).await;
        });
        assert_eq!(
            send_ws_upgrade_status(addr, "/ws/events?token=f009-tok", None).await,
            503
        );
        drop(held);
        assert_eq!(
            send_ws_upgrade_status(addr, "/ws/events?token=f009-tok", None).await,
            101
        );
        srv.abort();
    }

    #[tokio::test]
    async fn f010_api_qa_query_validation_clamping_err_status_and_auth_order() {
        struct ErrorProbeControl;
        #[async_trait]
        impl ControlPlane for ErrorProbeControl {
            async fn status_json(&self) -> Result<Value> {
                Err(MonarrError::Policy("policy denied".into()))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(
                &self,
                _id: ModuleId,
                _enabled: bool,
            ) -> Result<ModuleDescriptor> {
                Err(MonarrError::Policy("denied".into()))
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Err(MonarrError::NotFound("no config".into()))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn list_indexers(&self) -> Result<Value> {
                Err(MonarrError::Config("bad indexer cfg".into()))
            }
            async fn search_indexers(&self, _q: SearchQuery) -> Result<Value> {
                Err(MonarrError::RateLimited {
                    retry_after_ms: 30_000,
                })
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Err(MonarrError::Policy("transfers denied".into()))
            }
            async fn list_library(&self, _kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
                Err(MonarrError::NotFound("library missing".into()))
            }
            async fn guardian_audit(&self) -> Result<Value> {
                Err(MonarrError::Parse("bad audit".into()))
            }
            async fn mediaserver_status(&self) -> Result<Value> {
                Err(MonarrError::NotFound("no media server".into()))
            }
            async fn activity_history(
                &self,
                _item_id: Option<&str>,
                limit: usize,
            ) -> Result<Value> {
                Ok(json!({ "limit": limit }))
            }
            async fn horizon_conflicts(
                &self,
                _status: Option<&str>,
                limit: usize,
            ) -> Result<Value> {
                Ok(json!({ "limit": limit }))
            }
            async fn horizon_audit(&self, limit: usize) -> Result<Value> {
                Ok(json!({ "limit": limit }))
            }
            async fn youtube_channels_list(&self, query: Value) -> Result<Value> {
                Ok(json!({ "limit": query["limit"] }))
            }
            async fn youtube_videos_list(&self, query: Value) -> Result<Value> {
                Ok(json!({ "limit": query["limit"] }))
            }
        }

        let err_app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("f010-tok")),
                    ..Default::default()
                },
                control: Arc::new(ErrorProbeControl),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        // /api/v1/health is open (no 401) and truthfully reflects ControlPlane health:
        // 503 when ControlPlane::status_json() fails, 200 when healthy.
        let health_err = err_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(health_err.status(), StatusCode::SERVICE_UNAVAILABLE);

        let healthy_app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("f010-tok")),
                    ..Default::default()
                },
                control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );
        let health_ok = healthy_app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(health_ok.status(), StatusCode::OK);

        // Unauth checks run BEFORE query extraction on scoring/explain, manual-import, metadata/lookup.
        for uri in [
            "/api/v1/scoring/explain",
            "/api/v1/manual-import",
            "/api/v1/metadata/lookup",
        ] {
            let unauth = err_app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED, "GET {uri}");

            let bad_q = err_app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header(header::AUTHORIZATION, "Bearer f010-tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(bad_q.status(), StatusCode::BAD_REQUEST, "authed GET {uri}");
            let body: Value = serde_json::from_slice(
                &axum::body::to_bytes(bad_q.into_body(), 16 * 1024)
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert!(body["error"].is_string());
        }

        // /api/v1/artwork/{id} remains signature-authed and returns JSON 400 when exp/sig missing.
        let art_bad = err_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/artwork/item1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(art_bad.status(), StatusCode::BAD_REQUEST);
        let art_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(art_bad.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(art_json["error"].is_string());

        // err_status mapping verified across all refactored routes.
        for (uri, expected_status) in [
            ("/api/v1/status", StatusCode::FORBIDDEN),
            ("/api/v1/config", StatusCode::NOT_FOUND),
            ("/api/v1/indexers", StatusCode::BAD_REQUEST),
            ("/api/v1/search?q=dune", StatusCode::TOO_MANY_REQUESTS),
            ("/api/v1/transfers", StatusCode::FORBIDDEN),
            ("/api/v1/library", StatusCode::NOT_FOUND),
            ("/api/v1/guardian/audit", StatusCode::BAD_REQUEST),
            ("/api/v1/mediaserver/status", StatusCode::NOT_FOUND),
        ] {
            let r = err_app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header(header::AUTHORIZATION, "Bearer f010-tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), expected_status, "err_status mismatch for {uri}");
        }

        // Limit clamping (1..=500) on history, horizon, youtube endpoints.
        for uri in [
            "/api/v1/activity/history?limit=9999",
            "/api/v1/horizon/conflicts?limit=9999",
            "/api/v1/horizon/audit?limit=9999",
            "/api/v1/youtube/channels?limit=9999",
            "/api/v1/youtube/videos?limit=9999",
        ] {
            let r = err_app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header(header::AUTHORIZATION, "Bearer f010-tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK, "{uri}");
            let v: Value = serde_json::from_slice(
                &axum::body::to_bytes(r.into_body(), 16 * 1024)
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(v["limit"], 500, "expected clamped limit 500 for {uri}");
        }

        // Library ?kind=bogus returns 400, and transfers/library omit limit when absent & clamp limit.
        let tc = Arc::new(TestControl::with_cfg(MonarrConfig::default()));
        *tc.transfers.write().await = vec![
            make_transfer("h1", "Alpha", None, &[], "seeding", None),
            make_transfer("h2", "Beta", None, &[], "seeding", None),
        ];
        let ok_app = build_router(
            WebAppState {
                cfg: WebConfig::default(),
                control: tc,
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );
        let bad_kind = ok_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/library?kind=bogus")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_kind.status(), StatusCode::BAD_REQUEST);

        for uri in ["/api/v1/transfers?offset=0", "/api/v1/library?offset=0"] {
            let r = ok_app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK);
            let v: Value = serde_json::from_slice(
                &axum::body::to_bytes(r.into_body(), 16 * 1024)
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert!(
                v.get("limit").is_none(),
                "{uri} must not serialize limit: null"
            );
        }

        for uri in [
            "/api/v1/transfers?offset=0&limit=9999",
            "/api/v1/library?offset=0&limit=9999",
        ] {
            let r = ok_app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK);
            let v: Value = serde_json::from_slice(
                &axum::body::to_bytes(r.into_body(), 16 * 1024)
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(v["limit"], 500, "{uri} must clamp limit to 500");
        }
    }

    #[tokio::test]
    async fn f011_arr_compat_hardening() {
        struct ArrHealthControl {
            created_tag_calls: AtomicU64,
        }
        #[async_trait]
        impl ControlPlane for ArrHealthControl {
            async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
                Ok(())
            }
            async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
                Ok(())
            }
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "runtime_mutations_locked": true }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(
                &self,
                _id: ModuleId,
                _enabled: bool,
            ) -> Result<ModuleDescriptor> {
                Err(MonarrError::Policy("unused".into()))
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn list_indexers(&self) -> Result<Value> {
                Ok(json!({
                    "indexers": [{
                        "id": "btn",
                        "name": "BTN",
                        "enabled": true,
                        "circuit_open_until": "2026-12-04T00:00:00Z",
                        "last_error": "timeout"
                    }]
                }))
            }
            async fn sonarr_compat_tags(&self) -> Result<Value> {
                Ok(json!([{ "id": 11, "label": "4k" }]))
            }
            async fn arr_compat_tags(&self, _domain: &str) -> Result<Value> {
                Ok(json!([{ "id": 11, "label": "4k" }]))
            }
            async fn arr_compat_tag_create(&self, _domain: &str, label: &str) -> Result<Value> {
                self.created_tag_calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "id": 12, "label": label }))
            }
            async fn arr_compat_tag_update(
                &self,
                _domain: &str,
                id: u64,
                label: &str,
            ) -> Result<Value> {
                if id == 11 {
                    Ok(json!({ "id": 11, "label": label }))
                } else {
                    Err(MonarrError::NotFound(format!("tag {id} not found")))
                }
            }
            async fn calendar_events(
                &self,
                _start: Option<&str>,
                _end: Option<&str>,
                _include_unmonitored: bool,
                _horizon_overlay: Option<&str>,
            ) -> Result<Value> {
                Ok(json!({
                    "count": 1,
                    "items": [{
                        "kind": "tv",
                        "catalog_item_id": "sonarr:15",
                        "node_id": "sonarr:101",
                        "series_title": "Andor",
                        "title": "Kassa",
                        "season": 1,
                        "episode": 1,
                        "monitored": true,
                        "has_file": false,
                        "release_date": "2026-12-01"
                    }]
                }))
            }
        }

        let ctrl = Arc::new(ArrHealthControl {
            created_tag_calls: AtomicU64::new(0),
        });
        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("main-tok")),
                    auth_bypass_local_lan: true,
                    enable_sonarr_compat: true,
                    sonarr_compat_api_key: Some(SecretString::new("dedicated-sonarr-key")),
                    enable_radarr_compat: true,
                    radarr_compat_api_key: Some(SecretString::new("dedicated-radarr-key")),
                    ..Default::default()
                },
                control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        // Dedicated compat key cannot be bypassed by LAN IP when auth_bypass_local_lan=true,
        // and returns {"message": "Unauthorized"}.
        let mut lan_unauth_req = Request::builder()
            .uri("/sonarr/api/v3/system/status")
            .body(Body::empty())
            .unwrap();
        lan_unauth_req
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([192, 168, 1, 50], 4444))));
        let lan_unauth = app.clone().oneshot(lan_unauth_req).await.unwrap();
        assert_eq!(lan_unauth.status(), StatusCode::UNAUTHORIZED);
        let unauth_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(lan_unauth.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(unauth_body["message"], "Unauthorized");

        // Invalid CSV numeric IDs return 400 Bad Request instead of unfiltered results.
        for uri in [
            "/sonarr/api/v3/episode?episodeIds=abc",
            "/sonarr/api/v3/episodefile?episodeFileIds=1,bad",
            "/radarr/api/v3/moviefile?movieFileIds=xyz",
        ] {
            let key = if uri.starts_with("/radarr") {
                "dedicated-radarr-key"
            } else {
                "dedicated-sonarr-key"
            };
            let r = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("X-Api-Key", key)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{uri}");
        }

        // PUT /tag/{id} stops creating duplicate tags.
        let put_match = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/sonarr/api/v3/tag/11")
                    .header("X-Api-Key", "dedicated-sonarr-key")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"id":11,"label":"4k"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(put_match.status(), StatusCode::OK);
        let put_missing = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/sonarr/api/v3/tag/999")
                    .header("X-Api-Key", "dedicated-sonarr-key")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"id":999,"label":"missing"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(put_missing.status(), StatusCode::NOT_FOUND);
        assert_eq!(ctrl.created_tag_calls.load(Ordering::SeqCst), 0);

        // /sonarr/api/v3/health populates real warnings from indexers & runtime lock.
        let health = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/sonarr/api/v3/health")
                    .header("X-Api-Key", "dedicated-sonarr-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(health.status(), StatusCode::OK);
        let health_arr: Value = serde_json::from_slice(
            &axum::body::to_bytes(health.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(health_arr.as_array().unwrap().len() >= 2);

        // /sonarr/api/v3/calendar returns TV episode array and system/status derives urlBase dynamically.
        let cal = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/sonarr/api/v3/calendar?includeSeries=true")
                    .header("X-Api-Key", "dedicated-sonarr-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cal.status(), StatusCode::OK);
        let cal_arr: Value = serde_json::from_slice(
            &axum::body::to_bytes(cal.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(cal_arr[0]["seriesId"], 15);
        assert_eq!(cal_arr[0]["series"]["title"], "Andor");

        let sys = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/sonarr/api/v3/system/status")
                    .header("X-Api-Key", "dedicated-sonarr-key")
                    .header("x-forwarded-prefix", "/proxy/sonarr")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let sys_v: Value = serde_json::from_slice(
            &axum::body::to_bytes(sys.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(sys_v["urlBase"], "/proxy/sonarr");
        assert_eq!(sys_v["authentication"], "forms");
    }

    #[tokio::test]
    async fn f012_ws_cswsh_origin_and_media_missing_peer_ip_hardening() {
        let media_router = Router::new().route("/test.mkv", get(|| async { "ok" }));
        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("f012-tok")),
                    auth_bypass_local_lan: true,
                    ..Default::default()
                },
                control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
                mcp: None,
                events: EventBus::default(),
            },
            Some(media_router),
        );

        // Mismatched Origin on GET WebSocket upgrade is blocked with 403 even with auth_bypass_local_lan=true.
        for ws_path in ["/ws/events", "/ws/globe"] {
            let mut req = Request::builder()
                .uri(ws_path)
                .header(header::HOST, "localhost:8787")
                .header(header::UPGRADE, "websocket")
                .header(header::CONNECTION, "Upgrade")
                .header(header::ORIGIN, "https://evil.example")
                .body(Body::empty())
                .unwrap();
            req.extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([192, 168, 1, 25], 12345))));
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "CSWSH {ws_path}");
        }

        // /media/* with peer_ip = None must NOT skip auth.
        let media_no_peer = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/media/test.mkv")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(media_no_peer.status(), StatusCode::UNAUTHORIZED);

        // /media/* with verified LAN ConnectInfo and auth_bypass_local_lan=true succeeds.
        let mut media_lan = Request::builder()
            .uri("/media/test.mkv")
            .body(Body::empty())
            .unwrap();
        media_lan
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([192, 168, 1, 25], 12345))));
        let media_lan_resp = app.oneshot(media_lan).await.unwrap();
        assert_eq!(media_lan_resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn f022_f026_f027_movie_patch_compat_deletes_tags_and_read_caching() {
        type MovieUpdateCall = (String, Option<bool>, Option<i64>);
        #[derive(Default)]
        struct Batch2WebMock {
            movie_update_calls: Mutex<Vec<MovieUpdateCall>>,
            series_list_calls: AtomicU64,
            movie_list_calls: AtomicU64,
            library_calls: AtomicU64,
            tag_list_domains: Mutex<Vec<String>>,
            tag_update_calls: Mutex<Vec<(String, u64, String)>>,
            tag_delete_calls: Mutex<Vec<(String, u64)>>,
            series_delete_calls: Mutex<Vec<(u64, bool, bool)>>,
            episode_file_delete_calls: Mutex<Vec<u64>>,
            movie_delete_calls: Mutex<Vec<(u64, bool, bool)>>,
        }

        #[async_trait]
        impl ControlPlane for Batch2WebMock {
            async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
                Ok(())
            }
            async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
                Ok(())
            }
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: "m".into(),
                    description: "d".into(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn list_library(&self, _kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
                self.library_calls.fetch_add(1, Ordering::SeqCst);
                Ok(vec![])
            }
            async fn add_library_item(&self, _req: Value) -> Result<CatalogItem> {
                Ok(CatalogItem {
                    id: "radarr:329865".into(),
                    kind: MediaKind::Movie,
                    title: "Arrival".into(),
                    year: Some(2016),
                    monitored: true,
                    quality_profile: "UHD-Remux".into(),
                    root_path: std::path::PathBuf::from("/movies/Arrival"),
                    external_id: Some("329865".into()),
                    status: "monitored".into(),
                    metadata_json: json!({}),
                    created_at: chrono::Utc::now(),
                    updated_at: chrono::Utc::now(),
                })
            }
            async fn movie_update(
                &self,
                item_id: &str,
                monitored: Option<bool>,
                quality_profile_id: Option<i64>,
            ) -> Result<Value> {
                self.movie_update_calls.lock().unwrap().push((
                    item_id.to_string(),
                    monitored,
                    quality_profile_id,
                ));
                Ok(json!({
                    "id": item_id,
                    "monitored": monitored,
                    "quality_profile_id": quality_profile_id,
                }))
            }
            async fn tv_apply_monitoring(&self, id: &str, monitor_type: &str) -> Result<Value> {
                Ok(json!({ "id": id, "monitor_type": monitor_type }))
            }
            async fn arr_compat_tags(&self, domain: &str) -> Result<Value> {
                self.tag_list_domains
                    .lock()
                    .unwrap()
                    .push(domain.to_string());
                Ok(json!([{ "id": 7, "label": "uhd", "domain": domain }]))
            }
            async fn arr_compat_tag_create(&self, domain: &str, label: &str) -> Result<Value> {
                Ok(json!({ "id": 8, "label": label, "domain": domain }))
            }
            async fn arr_compat_tag_update(
                &self,
                domain: &str,
                id: u64,
                label: &str,
            ) -> Result<Value> {
                self.tag_update_calls.lock().unwrap().push((
                    domain.to_string(),
                    id,
                    label.to_string(),
                ));
                Ok(json!({ "id": id, "label": label, "domain": domain }))
            }
            async fn arr_compat_tag_delete(&self, domain: &str, id: u64) -> Result<Value> {
                self.tag_delete_calls
                    .lock()
                    .unwrap()
                    .push((domain.to_string(), id));
                Ok(json!({ "deleted": true, "id": id, "domain": domain }))
            }
            async fn sonarr_compat_series_list(&self, tvdb_id: Option<u64>) -> Result<Value> {
                self.series_list_calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!([{ "id": 15, "title": "Severance", "tvdbId": tvdb_id.unwrap_or(371980) }]))
            }
            async fn sonarr_compat_series_add(&self, body: Value) -> Result<Value> {
                Ok(json!({ "id": 16, "title": body["title"] }))
            }
            async fn sonarr_compat_series_update(&self, id: u64, body: Value) -> Result<Value> {
                Ok(json!({ "id": id, "monitored": body["monitored"] }))
            }
            async fn sonarr_compat_series_delete(
                &self,
                id: u64,
                delete_files: bool,
                add_import_exclusion: bool,
            ) -> Result<Value> {
                self.series_delete_calls.lock().unwrap().push((
                    id,
                    delete_files,
                    add_import_exclusion,
                ));
                Ok(json!({ "deleted": true, "id": id }))
            }
            async fn sonarr_compat_episode_update(&self, id: u64, body: Value) -> Result<Value> {
                Ok(json!({ "id": id, "monitored": body["monitored"] }))
            }
            async fn sonarr_compat_episode_file_delete(&self, file_id: u64) -> Result<Value> {
                self.episode_file_delete_calls.lock().unwrap().push(file_id);
                Ok(json!({ "deleted": true, "id": file_id }))
            }
            async fn radarr_compat_movie_list(&self, tmdb_id: Option<u64>) -> Result<Value> {
                self.movie_list_calls.fetch_add(1, Ordering::SeqCst);
                Ok(
                    json!([{ "id": 329865, "title": "Arrival", "tmdbId": tmdb_id.unwrap_or(329865) }]),
                )
            }
            async fn radarr_compat_movie_add(&self, body: Value) -> Result<Value> {
                Ok(json!({ "id": 329866, "title": body["title"] }))
            }
            async fn radarr_compat_movie_update(&self, id: u64, body: Value) -> Result<Value> {
                Ok(json!({ "id": id, "monitored": body["monitored"] }))
            }
            async fn radarr_compat_movie_delete(
                &self,
                id: u64,
                delete_files: bool,
                add_import_exclusion: bool,
            ) -> Result<Value> {
                self.movie_delete_calls.lock().unwrap().push((
                    id,
                    delete_files,
                    add_import_exclusion,
                ));
                Ok(json!({ "deleted": true, "id": id }))
            }
            async fn radarr_compat_movie_file_delete(&self, file_id: u64) -> Result<Value> {
                Ok(json!({ "deleted": true, "id": file_id }))
            }
        }

        let ctrl = Arc::new(Batch2WebMock::default());
        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("b2-tok")),
                    enable_sonarr_compat: true,
                    sonarr_compat_api_key: Some(SecretString::new("sonarr-k")),
                    enable_radarr_compat: true,
                    radarr_compat_api_key: Some(SecretString::new("radarr-k")),
                    ..Default::default()
                },
                control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        // 1. F-022: PATCH /api/v1/movies/{id} auth, validation, delegation.
        let unauth_patch = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/v1/movies/radarr:329865")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"monitored":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth_patch.status(), StatusCode::UNAUTHORIZED);

        let empty_patch = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/v1/movies/radarr:329865")
                    .header(header::AUTHORIZATION, "Bearer b2-tok")
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(empty_patch.status(), StatusCode::BAD_REQUEST);

        let ok_patch = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/v1/movies/radarr:329865")
                    .header(header::AUTHORIZATION, "Bearer b2-tok")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"monitored":false,"quality_profile_id":6}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_patch.status(), StatusCode::OK);
        let patch_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(ok_patch.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(patch_body["id"], "radarr:329865");
        assert_eq!(patch_body["monitored"], false);
        assert_eq!(patch_body["quality_profile_id"], 6);
        assert_eq!(
            ctrl.movie_update_calls.lock().unwrap().as_slice(),
            &[("radarr:329865".to_string(), Some(false), Some(6))]
        );

        // 2. F-027: Tag list/update/delete across Sonarr & Radarr.
        for (prefix, key, domain) in [
            ("/sonarr", "sonarr-k", "sonarr"),
            ("/radarr", "radarr-k", "radarr"),
        ] {
            let get_tags = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("{prefix}/api/v3/tag"))
                        .header("X-Api-Key", key)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(get_tags.status(), StatusCode::OK);

            let bad_put = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("PUT")
                        .uri(format!("{prefix}/api/v3/tag/7"))
                        .header("X-Api-Key", key)
                        .header("content-type", "application/json")
                        .body(Body::from(r#"{"label":"   "}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(bad_put.status(), StatusCode::BAD_REQUEST);

            let put_tag = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("PUT")
                        .uri(format!("{prefix}/api/v3/tag/7"))
                        .header("X-Api-Key", key)
                        .header("content-type", "application/json")
                        .body(Body::from(r#"{"label":"4k-dolby"}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(put_tag.status(), StatusCode::OK);

            let del_tag = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("DELETE")
                        .uri(format!("{prefix}/api/v3/tag/7"))
                        .header("X-Api-Key", key)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(del_tag.status(), StatusCode::OK);
            let del_tag_unauth = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("DELETE")
                        .uri(format!("{prefix}/api/v3/tag/7"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(del_tag_unauth.status(), StatusCode::UNAUTHORIZED);
            let _ = domain;
        }
        assert_eq!(
            ctrl.tag_list_domains.lock().unwrap().as_slice(),
            &["sonarr".to_string(), "radarr".to_string()]
        );
        assert_eq!(
            ctrl.tag_update_calls.lock().unwrap().as_slice(),
            &[
                ("sonarr".to_string(), 7, "4k-dolby".to_string()),
                ("radarr".to_string(), 7, "4k-dolby".to_string()),
            ]
        );
        assert_eq!(
            ctrl.tag_delete_calls.lock().unwrap().as_slice(),
            &[("sonarr".to_string(), 7), ("radarr".to_string(), 7)]
        );

        // 3. F-027: Sonarr DELETE series/{id} and episodefile/{id} / episodeFile/{id} + Radarr DELETE movie/{id}.
        let del_series = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/sonarr/api/v3/series/15?deleteFiles=true&addImportListExclusion=true")
                    .header("X-Api-Key", "sonarr-k")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_series.status(), StatusCode::OK);
        assert_eq!(
            ctrl.series_delete_calls.lock().unwrap().as_slice(),
            &[(15, true, true)]
        );

        for ep_path in [
            "/sonarr/api/v3/episodefile/999",
            "/sonarr/api/v3/episodeFile/1000",
        ] {
            let del_ep = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("DELETE")
                        .uri(ep_path)
                        .header("X-Api-Key", "sonarr-k")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(del_ep.status(), StatusCode::OK);
        }
        assert_eq!(
            ctrl.episode_file_delete_calls.lock().unwrap().as_slice(),
            &[999, 1000]
        );

        let del_movie = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/radarr/api/v3/movie/329865?deleteFiles=true&addImportExclusion=false")
                    .header("X-Api-Key", "radarr-k")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_movie.status(), StatusCode::OK);
        assert_eq!(
            ctrl.movie_delete_calls.lock().unwrap().as_slice(),
            &[(329865, true, false)]
        );

        // 4. F-026: series_list & movie_list read caching and invalidation.
        for _ in 0..3 {
            let r = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/sonarr/api/v3/series")
                        .header("X-Api-Key", "sonarr-k")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK);
        }
        assert_eq!(ctrl.series_list_calls.load(Ordering::SeqCst), 1);

        // Filtered query bypasses unfiltered cache.
        let r_filtered_s = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/sonarr/api/v3/series?tvdbId=371980")
                    .header("X-Api-Key", "sonarr-k")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_filtered_s.status(), StatusCode::OK);
        assert_eq!(ctrl.series_list_calls.load(Ordering::SeqCst), 2);

        for _ in 0..3 {
            let r = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/radarr/api/v3/movie")
                        .header("X-Api-Key", "radarr-k")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK);
        }
        assert_eq!(ctrl.movie_list_calls.load(Ordering::SeqCst), 1);

        let r_filtered_m = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/movie?tmdbId=329865")
                    .header("X-Api-Key", "radarr-k")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_filtered_m.status(), StatusCode::OK);
        assert_eq!(ctrl.movie_list_calls.load(Ordering::SeqCst), 2);

        // Invalidate via Sonarr writes & /api/v1/tv/{id}/monitor.
        let sonarr_writes: Vec<(&str, &str, &str, Body)> = vec![
            (
                "POST",
                "/sonarr/api/v3/series",
                "sonarr-k",
                Body::from(r#"{"title":"New","tvdbId":1}"#),
            ),
            (
                "PUT",
                "/sonarr/api/v3/series/15",
                "sonarr-k",
                Body::from(r#"{"monitored":true}"#),
            ),
            (
                "DELETE",
                "/sonarr/api/v3/series/15",
                "sonarr-k",
                Body::empty(),
            ),
            (
                "PUT",
                "/sonarr/api/v3/episode/101",
                "sonarr-k",
                Body::from(r#"{"monitored":false}"#),
            ),
            (
                "DELETE",
                "/sonarr/api/v3/episodefile/999",
                "sonarr-k",
                Body::empty(),
            ),
            (
                "POST",
                "/sonarr/api/v3/tag",
                "sonarr-k",
                Body::from(r#"{"label":"t1"}"#),
            ),
            (
                "PUT",
                "/sonarr/api/v3/tag/7",
                "sonarr-k",
                Body::from(r#"{"label":"t2"}"#),
            ),
            ("DELETE", "/sonarr/api/v3/tag/7", "sonarr-k", Body::empty()),
        ];
        let mut expected_series_calls = 2;
        for (method, uri, key, body) in sonarr_writes {
            let mut rb = Request::builder()
                .method(method)
                .uri(uri)
                .header("X-Api-Key", key);
            if matches!(method, "POST" | "PUT") {
                rb = rb.header("content-type", "application/json");
            }
            let w = app.clone().oneshot(rb.body(body).unwrap()).await.unwrap();
            assert!(w.status().is_success(), "{method} {uri}");
            let r = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/sonarr/api/v3/series")
                        .header("X-Api-Key", "sonarr-k")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK);
            expected_series_calls += 1;
            assert_eq!(
                ctrl.series_list_calls.load(Ordering::SeqCst),
                expected_series_calls,
                "cache not invalidated by {method} {uri}"
            );
        }

        // Invalidate via Radarr writes & /api/v1/movies/{id}, /api/v1/tv/*, /api/v1/library.
        let radarr_writes: Vec<(&str, &str, &str, Body)> = vec![
            (
                "POST",
                "/radarr/api/v3/movie",
                "radarr-k",
                Body::from(r#"{"title":"New","tmdbId":1}"#),
            ),
            (
                "PUT",
                "/radarr/api/v3/movie/329865",
                "radarr-k",
                Body::from(r#"{"monitored":true}"#),
            ),
            (
                "DELETE",
                "/radarr/api/v3/movie/329865",
                "radarr-k",
                Body::empty(),
            ),
            (
                "DELETE",
                "/radarr/api/v3/moviefile/888",
                "radarr-k",
                Body::empty(),
            ),
            (
                "POST",
                "/radarr/api/v3/tag",
                "radarr-k",
                Body::from(r#"{"label":"r1"}"#),
            ),
            (
                "PUT",
                "/radarr/api/v3/tag/7",
                "radarr-k",
                Body::from(r#"{"label":"r2"}"#),
            ),
            ("DELETE", "/radarr/api/v3/tag/7", "radarr-k", Body::empty()),
        ];
        let mut expected_movie_calls = 2;
        for (method, uri, key, body) in radarr_writes {
            let mut rb = Request::builder()
                .method(method)
                .uri(uri)
                .header("X-Api-Key", key);
            if matches!(method, "POST" | "PUT") {
                rb = rb.header("content-type", "application/json");
            }
            let w = app.clone().oneshot(rb.body(body).unwrap()).await.unwrap();
            assert!(w.status().is_success(), "{method} {uri}");
            let r = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/radarr/api/v3/movie")
                        .header("X-Api-Key", "radarr-k")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK);
            expected_movie_calls += 1;
            assert_eq!(
                ctrl.movie_list_calls.load(Ordering::SeqCst),
                expected_movie_calls,
                "cache not invalidated by {method} {uri}"
            );
        }

        // Native /api/v1/movies/{id}, /api/v1/tv/{id}/monitor, and /api/v1/library invalidate compat caches too.
        for (method, uri, body) in [
            (
                "PATCH",
                "/api/v1/movies/radarr:329865",
                r#"{"monitored":true}"#,
            ),
            (
                "POST",
                "/api/v1/tv/sonarr:15/monitor",
                r#"{"monitor_type":"all"}"#,
            ),
            (
                "POST",
                "/api/v1/library",
                r#"{"kind":"movie","title":"Arrival"}"#,
            ),
        ] {
            let w = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header(header::AUTHORIZATION, "Bearer b2-tok")
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert!(w.status().is_success(), "{method} {uri}");

            let sr = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/sonarr/api/v3/series")
                        .header("X-Api-Key", "sonarr-k")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(sr.status(), StatusCode::OK);
            expected_series_calls += 1;
            assert_eq!(
                ctrl.series_list_calls.load(Ordering::SeqCst),
                expected_series_calls,
                "series cache not invalidated by {method} {uri}"
            );

            let mr = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/radarr/api/v3/movie")
                        .header("X-Api-Key", "radarr-k")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(mr.status(), StatusCode::OK);
            expected_movie_calls += 1;
            assert_eq!(
                ctrl.movie_list_calls.load(Ordering::SeqCst),
                expected_movie_calls,
                "movie cache not invalidated by {method} {uri}"
            );
        }
    }

    #[tokio::test]
    async fn f029_unsigned_artwork_urls_are_sanitized_across_handlers() {
        struct ArtworkSafetyMock;
        #[async_trait]
        impl ControlPlane for ArtworkSafetyMock {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: "m".into(),
                    description: "d".into(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn list_library(&self, _kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
                Ok(vec![CatalogItem {
                    id: "mov:1".into(),
                    kind: MediaKind::Movie,
                    title: "UnsafePoster".into(),
                    year: Some(2025),
                    monitored: true,
                    quality_profile: "default".into(),
                    root_path: std::path::PathBuf::from("/movies/UnsafePoster"),
                    external_id: Some("1".into()),
                    status: "monitored".into(),
                    metadata_json: json!({
                        "poster_url": "/api/v1/artwork/mov%3A1",
                        "fanart_url": "/api/v1/artwork/mov%3A1?kind=fanart&exp=1999999999&sig=",
                    }),
                    created_at: chrono::Utc::now(),
                    updated_at: chrono::Utc::now(),
                }])
            }
            async fn library_artwork_enrichment(&self) -> Result<Value> {
                Ok(json!({
                    "artwork_mode": "prefer_plex",
                    "items": {
                        "mov:1": {
                            "signed_poster_url": "/api/v1/artwork/mov%3A1?exp=1999999999",
                            "signed_fanart_url": "/api/v1/artwork/mov%3A1?kind=fanart&exp=1999999999&sig=valid-sig",
                        }
                    }
                }))
            }
            async fn calendar_events(
                &self,
                _start: Option<&str>,
                _end: Option<&str>,
                _include_unmonitored: bool,
                _horizon_overlay: Option<&str>,
            ) -> Result<Value> {
                Ok(json!({
                    "count": 2,
                    "items": [
                        {
                            "id": "mov:1",
                            "poster_url": "/api/v1/artwork/mov%3A1",
                        },
                        {
                            "id": "mov:2",
                            "poster_url": "/api/v1/artwork/mov%3A2?exp=1999999999&sig=good-sig",
                        }
                    ]
                }))
            }
            async fn movie_detail(&self, item_id: &str) -> Result<Value> {
                Ok(json!({
                    "item": {
                        "id": item_id,
                        "metadata_json": {
                            "poster_url": "/api/v1/artwork/mov%3A1",
                            "fanart_url": "https://image.tmdb.org/t/p/w1280/ok.jpg",
                        }
                    }
                }))
            }
            async fn artwork_candidates(&self, _item_id: &str, _kind: &str) -> Result<Value> {
                Ok(json!({
                    "candidates": [
                        { "source": "local", "url": "/api/v1/artwork/mov%3A1" },
                        { "source": "plex", "url": "/api/v1/artwork/mov%3A1?exp=1999999999&sig=cand-sig" }
                    ]
                }))
            }
        }

        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("art-tok")),
                    ..Default::default()
                },
                control: Arc::new(ArtworkSafetyMock),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        // /api/v1/library omits unsigned poster_url & empty-sig signed_poster_url, keeps valid signed fanart_url.
        let lib_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/library")
                    .header(header::AUTHORIZATION, "Bearer art-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(lib_resp.status(), StatusCode::OK);
        let lib_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(lib_resp.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(lib_json["items"][0]["metadata_json"]
            .get("poster_url")
            .is_none());
        assert_eq!(
            lib_json["items"][0]["metadata_json"]["fanart_url"],
            "/api/v1/artwork/mov%3A1?kind=fanart&exp=1999999999&sig=valid-sig"
        );

        // /api/v1/calendar omits unsigned poster_url, preserves signed poster_url.
        let cal_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/calendar")
                    .header(header::AUTHORIZATION, "Bearer art-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cal_resp.status(), StatusCode::OK);
        let cal_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(cal_resp.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(cal_json["items"][0].get("poster_url").is_none());
        assert_eq!(
            cal_json["items"][1]["poster_url"],
            "/api/v1/artwork/mov%3A2?exp=1999999999&sig=good-sig"
        );

        // /api/v1/movies/{id} and /api/v1/library/{id}/artwork/candidates sanitize unsigned URLs.
        let det_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/movies/mov:1")
                    .header(header::AUTHORIZATION, "Bearer art-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(det_resp.status(), StatusCode::OK);
        let det_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(det_resp.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(det_json["item"]["metadata_json"]
            .get("poster_url")
            .is_none());
        assert_eq!(
            det_json["item"]["metadata_json"]["fanart_url"],
            "https://image.tmdb.org/t/p/w1280/ok.jpg"
        );

        let cand_resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/library/mov:1/artwork/candidates")
                    .header(header::AUTHORIZATION, "Bearer art-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cand_resp.status(), StatusCode::OK);
        let cand_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(cand_resp.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(cand_json["candidates"][0].get("url").is_none());
        assert_eq!(
            cand_json["candidates"][1]["url"],
            "/api/v1/artwork/mov%3A1?exp=1999999999&sig=cand-sig"
        );
    }

    #[tokio::test]
    async fn api_indexer_test_returns_structured_ok_false_for_credential_and_indexer_errors() {
        struct IndexerTestControl;

        #[async_trait]
        impl ControlPlane for IndexerTestControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: id.as_str().into(),
                    description: String::new(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(vec![])
            }
            async fn list_library(&self, _kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
                Ok(vec![])
            }
            async fn test_indexer(&self, id: &str) -> Result<String> {
                match id {
                    "btn-rpc" => Ok("BTN JSON-RPC v1 OK".to_string()),
                    "ptp-native" => Err(MonarrError::Config(
                        "PTP indexer 'ptp-native' has identical ApiUser and ApiKey".to_string(),
                    )),
                    "hdbits-native" => Err(MonarrError::Indexer {
                        indexer: "hdbits-native".to_string(),
                        message: "HTTP 401 unauthorized".to_string(),
                    }),
                    _ => Err(MonarrError::NotFound(format!("indexer '{id}' not found"))),
                }
            }
        }

        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("idx-tok")),
                    ..Default::default()
                },
                control: Arc::new(IndexerTestControl),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        let ok_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/indexers/btn-rpc/test")
                    .header(header::AUTHORIZATION, "Bearer idx-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_resp.status(), StatusCode::OK);
        let ok_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(ok_resp.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(ok_json["ok"], true);
        assert_eq!(ok_json["message"], "BTN JSON-RPC v1 OK");

        for (id, expected_substr) in [
            ("ptp-native", "identical ApiUser and ApiKey"),
            ("hdbits-native", "HTTP 401 unauthorized"),
        ] {
            let err_resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(format!("/api/v1/indexers/{id}/test"))
                        .header(header::AUTHORIZATION, "Bearer idx-tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(err_resp.status(), StatusCode::OK);
            let err_json: Value = serde_json::from_slice(
                &axum::body::to_bytes(err_resp.into_body(), 16 * 1024)
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(err_json["ok"], false);
            assert!(
                err_json["error"]
                    .as_str()
                    .unwrap_or_default()
                    .contains(expected_substr),
                "expected error for {id} to contain {expected_substr:?}, got {err_json}"
            );
        }

        let missing_resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/indexers/unknown-idx/test")
                    .header(header::AUTHORIZATION, "Bearer idx-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn f068_queue_caching_coalesces_and_compat_auth_fail_closed_behavior() {
        struct QueueProbeControl {
            sonarr_q_calls: AtomicU64,
            radarr_q_calls: AtomicU64,
            activity_q_calls: AtomicU64,
            transfers_calls: AtomicU64,
        }
        #[async_trait]
        impl ControlPlane for QueueProbeControl {
            async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
                Ok(())
            }
            async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
                Ok(())
            }
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: "m".into(),
                    description: "d".into(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                self.transfers_calls.fetch_add(1, Ordering::SeqCst);
                Ok(vec![make_transfer(
                    "q1",
                    "Show.S01E01",
                    Some("tv-sonarr"),
                    &[],
                    "downloading",
                    None,
                )])
            }
            async fn sonarr_compat_queue(&self) -> Result<Value> {
                self.sonarr_q_calls.fetch_add(1, Ordering::SeqCst);
                Ok(
                    json!({ "page": 1, "pageSize": 20, "totalRecords": 1, "records": [{ "id": 1, "title": "Show.S01E01" }] }),
                )
            }
            async fn radarr_compat_queue(&self) -> Result<Value> {
                self.radarr_q_calls.fetch_add(1, Ordering::SeqCst);
                Ok(
                    json!({ "page": 1, "pageSize": 20, "totalRecords": 1, "records": [{ "id": 2, "title": "Movie.2025" }] }),
                )
            }
            async fn activity_queue(&self) -> Result<Value> {
                self.activity_q_calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "count": 1, "items": [{ "id": "q1" }] }))
            }
        }

        let probe = Arc::new(QueueProbeControl {
            sonarr_q_calls: AtomicU64::new(0),
            radarr_q_calls: AtomicU64::new(0),
            activity_q_calls: AtomicU64::new(0),
            transfers_calls: AtomicU64::new(0),
        });
        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("main-tok")),
                    auth_bypass_local_lan: true,
                    enable_sonarr_compat: true,
                    sonarr_compat_api_key: Some(SecretString::new("sonarr-only-key")),
                    enable_radarr_compat: true,
                    radarr_compat_api_key: Some(SecretString::new("")),
                    ..Default::default()
                },
                control: Arc::clone(&probe) as Arc<dyn ControlPlane>,
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        // Concurrent/repeated queue polls coalesce onto 1 backend call per 3s cache slot.
        for _ in 0..3 {
            let sr = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/sonarr/api/v3/queue")
                        .header("X-Api-Key", "sonarr-only-key")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(sr.status(), StatusCode::OK);

            let rr = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/radarr/api/v3/queue")
                        .header("X-Api-Key", "main-tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(rr.status(), StatusCode::OK);

            let ar = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/activity/queue")
                        .header(header::AUTHORIZATION, "Bearer main-tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(ar.status(), StatusCode::OK);

            let qr = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/transfers")
                        .header(header::AUTHORIZATION, "Bearer main-tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(qr.status(), StatusCode::OK);
        }
        assert_eq!(probe.sonarr_q_calls.load(Ordering::SeqCst), 1);
        assert_eq!(probe.radarr_q_calls.load(Ordering::SeqCst), 1);
        assert_eq!(probe.activity_q_calls.load(Ordering::SeqCst), 1);
        assert_eq!(probe.transfers_calls.load(Ordering::SeqCst), 1);

        // Reproduce live NAS deployment behavior: sonarr_compat_api_key configured -> 401 on LAN without key,
        // radarr_compat_api_key empty + auth_bypass_local_lan=true -> 200 on direct LAN, 401 when proxied.
        let mut lan_sonarr = Request::builder()
            .uri("/sonarr/api/v3/system/status")
            .body(Body::empty())
            .unwrap();
        lan_sonarr
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([192, 168, 10, 50], 1234))));
        assert_eq!(
            app.clone().oneshot(lan_sonarr).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );

        let mut lan_radarr = Request::builder()
            .uri("/radarr/api/v3/system/status")
            .body(Body::empty())
            .unwrap();
        lan_radarr
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([192, 168, 10, 50], 1234))));
        assert_eq!(
            app.clone().oneshot(lan_radarr).await.unwrap().status(),
            StatusCode::OK
        );

        let mut proxied_radarr = Request::builder()
            .uri("/radarr/api/v3/system/status")
            .header("X-Forwarded-For", "192.168.1.50")
            .body(Body::empty())
            .unwrap();
        proxied_radarr
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([192, 168, 10, 50], 1234))));
        assert_eq!(
            app.oneshot(proxied_radarr).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn api_and_mcp_hardening_enforces_host_guard_rate_limit_headers_and_payload_limits() {
        let control: Arc<dyn ControlPlane> =
            Arc::new(TestControl::with_cfg(MonarrConfig::default()));
        let mcp = McpServer::new(Arc::clone(&control));
        let state = WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("hardened-token")),
                enable_ui: false,
                enable_mcp_http: true,
                allowed_hosts: vec!["monarr.home.arpa".to_string()],
                auth_max_failures: 3,
                auth_ban_secs: 60,
                ..Default::default()
            },
            control,
            mcp: Some(Arc::new(mcp)),
            events: EventBus::default(),
        };
        let app = build_router(state, None);

        // 1. DNS-rebinding Host guard rejects unknown external Hostnames (403) and allows localhost / allowed_hosts.
        let evil_host = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/status")
                    .header(header::HOST, "evil.attacker.com:8787")
                    .header(header::AUTHORIZATION, "Bearer hardened-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(evil_host.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            evil_host
                .headers()
                .get(header::X_CONTENT_TYPE_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );

        let allowed_host = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/status")
                    .header(header::HOST, "monarr.home.arpa:8787")
                    .header(header::AUTHORIZATION, "Bearer hardened-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(allowed_host.status(), StatusCode::OK);
        assert_eq!(
            allowed_host
                .headers()
                .get(header::X_FRAME_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("DENY")
        );
        assert_eq!(
            allowed_host
                .headers()
                .get(header::REFERRER_POLICY)
                .and_then(|v| v.to_str().ok()),
            Some("no-referrer")
        );
        assert_eq!(
            allowed_host
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        // 2. HTTP /mcp enforces Content-Type: application/json (415) and MAX_MCP_MESSAGE_BYTES (413).
        let wrong_ct = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(header::HOST, "localhost:8787")
                    .header(header::AUTHORIZATION, "Bearer hardened-token")
                    .header(header::CONTENT_TYPE, "text/plain")
                    .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wrong_ct.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

        let too_large_body = vec![b' '; monarr_mcp::MAX_MCP_MESSAGE_BYTES + 16];
        let too_large = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(header::HOST, "localhost:8787")
                    .header(header::AUTHORIZATION, "Bearer hardened-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(too_large_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(too_large.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // 3. AuthRateLimiter locks out repeated bad tokens with 429 + Retry-After.
        let attacker_ip = SocketAddr::from(([198, 51, 100, 9], 44444));
        for _ in 0..3 {
            let mut bad_req = Request::builder()
                .uri("/api/v1/status")
                .header(header::HOST, "localhost:8787")
                .header(header::AUTHORIZATION, "Bearer wrong-token")
                .body(Body::empty())
                .unwrap();
            bad_req.extensions_mut().insert(ConnectInfo(attacker_ip));
            let resp = app.clone().oneshot(bad_req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }
        let mut locked_req = Request::builder()
            .uri("/api/v1/status")
            .header(header::HOST, "localhost:8787")
            .header(header::AUTHORIZATION, "Bearer hardened-token")
            .body(Body::empty())
            .unwrap();
        locked_req.extensions_mut().insert(ConnectInfo(attacker_ip));
        let locked_resp = app.oneshot(locked_req).await.unwrap();
        assert_eq!(locked_resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(locked_resp.headers().contains_key(header::RETRY_AFTER));
    }

    #[tokio::test]
    async fn mcp_http_returns_503_with_unavailable_header_when_bridge_absent() {
        let control: Arc<dyn ControlPlane> =
            Arc::new(TestControl::with_cfg(MonarrConfig::default()));
        let state = WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("secret-token")),
                enable_ui: false,
                enable_mcp_http: true,
                ..Default::default()
            },
            control,
            mcp: None,
            events: EventBus::default(),
        };
        let app = build_router(state, None);

        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let unavail = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unavail.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            unavail
                .headers()
                .get("x-monarr-module-unavailable")
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );
        assert_eq!(
            unavail
                .headers()
                .get("x-monarr-module-state")
                .and_then(|v| v.to_str().ok()),
            Some("not_compiled")
        );
    }

    #[tokio::test]
    async fn guardian_prune_selected_and_history_endpoints_forward_hashes_and_limit() {
        struct GuardianControl;
        #[async_trait]
        impl ControlPlane for GuardianControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(
                &self,
                _id: ModuleId,
                _enabled: bool,
            ) -> Result<ModuleDescriptor> {
                Err(MonarrError::Policy("not used".into()))
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn guardian_prune_selected(
                &self,
                dry_run: Option<bool>,
                policy: Option<DeletePolicy>,
                info_hashes: Option<Vec<String>>,
            ) -> Result<Value> {
                Ok(json!({
                    "dry_run": dry_run.unwrap_or(true),
                    "policy_used": policy.unwrap_or(DeletePolicy::SafeHardlink),
                    "pruned": info_hashes.unwrap_or_default(),
                    "items": [],
                }))
            }
            async fn guardian_history(&self, limit: usize) -> Result<Value> {
                Ok(json!({
                    "limit": limit,
                    "entries": [
                        {
                            "id": "log-1",
                            "info_hash": "abc123",
                            "classification": "Unregistered",
                            "action": "pruned",
                            "dry_run": false,
                            "reason": "tracker reported unregistered",
                            "created_at": "2026-12-04T18:00:00Z"
                        }
                    ]
                }))
            }
        }

        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("g-tok")),
                    ..Default::default()
                },
                control: Arc::new(GuardianControl),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        let prune_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/guardian/prune")
                    .header(header::AUTHORIZATION, "Bearer g-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"dry_run":false,"delete_policy":"torrent_only","info_hashes":["abc123"]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(prune_resp.status(), StatusCode::OK);
        let prune_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(prune_resp.into_body(), 16384)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(prune_body["dry_run"], false);
        assert_eq!(prune_body["policy_used"], "torrent_only");
        assert_eq!(prune_body["pruned"], json!(["abc123"]));

        let hist_resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/guardian/history?limit=999")
                    .header(header::AUTHORIZATION, "Bearer g-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(hist_resp.status(), StatusCode::OK);
        let hist_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(hist_resp.into_body(), 16384)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(hist_body["limit"], 200);
        assert_eq!(hist_body["entries"][0]["action"], "pruned");
    }

    #[test]
    fn prune_body_deserializes_canonical_legacy_aliases_and_additive_fields() {
        let canonical: PruneBody = serde_json::from_str(
            r#"{"dry_run":false,"delete_policy":"torrent_only","info_hashes":["h1","h2"],"future_field":true}"#,
        )
        .unwrap();
        assert_eq!(canonical.dry_run, Some(false));
        assert_eq!(canonical.delete_policy.as_deref(), Some("torrent_only"));
        assert_eq!(
            canonical.info_hashes,
            Some(vec!["h1".to_string(), "h2".to_string()])
        );

        let aliased: PruneBody = serde_json::from_str(
            r#"{"dry_run":false,"policy":"torrent_only","hashes":["legacy1"]}"#,
        )
        .unwrap();
        assert_eq!(aliased.dry_run, Some(false));
        assert_eq!(aliased.delete_policy.as_deref(), Some("torrent_only"));
        assert_eq!(aliased.info_hashes, Some(vec!["legacy1".to_string()]));

        let empty_sel: PruneBody =
            serde_json::from_str(r#"{"dry_run":false,"info_hashes":[]}"#).unwrap();
        assert_eq!(empty_sel.info_hashes, Some(vec![]));
    }

    #[tokio::test]
    async fn guardian_prune_accepts_legacy_aliases_and_rejects_empty_selection() {
        struct GuardianAliasControl;
        #[async_trait]
        impl ControlPlane for GuardianAliasControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(
                &self,
                _id: ModuleId,
                _enabled: bool,
            ) -> Result<ModuleDescriptor> {
                Err(MonarrError::Policy("not used".into()))
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn guardian_prune_selected(
                &self,
                dry_run: Option<bool>,
                policy: Option<DeletePolicy>,
                info_hashes: Option<Vec<String>>,
            ) -> Result<Value> {
                Ok(json!({
                    "dry_run": dry_run.unwrap_or(true),
                    "policy_used": policy.unwrap_or(DeletePolicy::SafeHardlink),
                    "pruned": info_hashes,
                }))
            }
        }

        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("g-tok")),
                    ..Default::default()
                },
                control: Arc::new(GuardianAliasControl),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        // Legacy aliases `hashes` + `policy` are accepted additively.
        let alias_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/guardian/prune")
                    .header(header::AUTHORIZATION, "Bearer g-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"dry_run":false,"policy":"torrent_only","hashes":["legacy1"]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(alias_resp.status(), StatusCode::OK);
        let alias_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(alias_resp.into_body(), 16384)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(alias_body["dry_run"], false);
        assert_eq!(alias_body["policy_used"], "torrent_only");
        assert_eq!(alias_body["pruned"], json!(["legacy1"]));

        // Explicit empty `info_hashes: []` must fail closed with HTTP 400.
        for bad_payload in [
            r#"{"dry_run":false,"delete_policy":"torrent_only","info_hashes":[]}"#,
            r#"{"dry_run":false,"policy":"torrent_only","hashes":[]}"#,
            r#"{"dry_run":false,"delete_policy":"torrent_only","info_hashes":["   "]}"#,
        ] {
            let empty_resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/v1/guardian/prune")
                        .header(header::AUTHORIZATION, "Bearer g-tok")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(bad_payload))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                empty_resp.status(),
                StatusCode::BAD_REQUEST,
                "expected 400 for payload {bad_payload}"
            );
        }

        // Omitted `info_hashes` remains valid for full live prune.
        let all_resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/guardian/prune")
                    .header(header::AUTHORIZATION, "Bearer g-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"dry_run":false,"delete_policy":"torrent_only"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(all_resp.status(), StatusCode::OK);
        let all_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(all_resp.into_body(), 16384)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(all_body["policy_used"], "torrent_only");
        assert!(all_body["pruned"].is_null());
    }

    #[tokio::test]
    async fn api_transfer_bindings_and_node_priority_enforce_auth_and_validate_inputs() {
        struct ProvenanceControl;
        #[async_trait]
        impl ControlPlane for ProvenanceControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(
                &self,
                _id: ModuleId,
                _enabled: bool,
            ) -> Result<ModuleDescriptor> {
                Err(MonarrError::Policy("not used".into()))
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn bind_transfer_files(&self, info_hash: &str, req: Value) -> Result<Value> {
                Ok(
                    json!({ "info_hash": info_hash, "bindings_received": req["bindings"].as_array().map(|a| a.len()).unwrap_or(0) }),
                )
            }
            async fn set_library_node_priority(
                &self,
                item_id: &str,
                node_id: &str,
                priority: u8,
            ) -> Result<Value> {
                Ok(json!({
                    "catalog_item_id": item_id,
                    "catalog_node_id": node_id,
                    "priority": priority
                }))
            }
        }

        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("p-tok")),
                    ..Default::default()
                },
                control: Arc::new(ProvenanceControl),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/v1/transfers/abc123/bindings")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"bindings":[{"file_index":0,"catalog_item_id":"i1"}]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let bind_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/v1/transfers/abc123/bindings")
                    .header(header::AUTHORIZATION, "Bearer p-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"bindings":[{"file_index":0,"catalog_item_id":"item-1","catalog_node_id":"ep-1"}]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bind_ok.status(), StatusCode::OK);
        let bind_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(bind_ok.into_body(), 16384)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(bind_body["info_hash"], "abc123");
        assert_eq!(bind_body["bindings_received"], 1);

        let bad_prio = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/library/item-1/nodes/ep-1/priority")
                    .header(header::AUTHORIZATION, "Bearer p-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"priority":"ultra"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_prio.status(), StatusCode::BAD_REQUEST);

        let prio_ok = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/library/item-1/nodes/ep-1/priority")
                    .header(header::AUTHORIZATION, "Bearer p-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"priority":"high"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(prio_ok.status(), StatusCode::OK);
        let prio_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(prio_ok.into_body(), 16384)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(prio_body["priority"], 6);
    }

    #[tokio::test]
    async fn f072_arr_v3_discovery_pagination_grab_and_episode_monitor() {
        struct ArrDiscoveryControl {
            locked: AtomicBool,
            naming_tv: tokio::sync::RwLock<Value>,
            resumed: tokio::sync::RwLock<Vec<String>>,
            ep_updates: tokio::sync::RwLock<Vec<u64>>,
        }
        #[async_trait]
        impl ControlPlane for ArrDiscoveryControl {
            async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
                Ok(())
            }
            async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
                Ok(())
            }
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({
                    "runtime_mutations_locked": self.locked.load(Ordering::SeqCst),
                    "clients": [
                        { "kind": "qbittorrent", "name": "seedbox-qb", "reachable": true },
                        { "kind": "usenet", "name": "Monarr Usenet", "reachable": true }
                    ]
                }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: "m".into(),
                    description: "d".into(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                let mut cfg = MonarrConfig::default();
                cfg.clients.qbittorrent = Some(monarr_core::config::QbittorrentConfig {
                    id: Some("seedbox-qb".into()),
                    url: "https://qb.example.com:8443".into(),
                    username: "alice".into(),
                    password: SecretString::new("super-secret-qb-pass"),
                    default_category: Some("tv-sonarr".into()),
                    read_only: false,
                    allowed_write_categories: vec![],
                    audit_concurrency: 4,
                    ..Default::default()
                });
                cfg.arr.notifications.channels =
                    vec![monarr_core::config::NotificationChannelConfig {
                        name: "Discord".into(),
                        kind: "webhook".into(),
                        target: "https://discord.com/api/webhooks/123?token=secret_tok".into(),
                        webhook_secret: Some(SecretString::new("wh-secret")),
                        enabled: true,
                        allow_local: false,
                    }];
                cfg.to_redacted_json()
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn naming_config_get(&self, kind: MediaKind) -> Result<Value> {
                if kind == MediaKind::Tv {
                    Ok(self.naming_tv.read().await.clone())
                } else {
                    Err(MonarrError::ModuleUnavailable("media".into()))
                }
            }
            async fn naming_config_set(&self, _kind: MediaKind, req: Value) -> Result<Value> {
                *self.naming_tv.write().await = req.clone();
                Ok(req)
            }
            async fn sonarr_compat_queue(&self) -> Result<Value> {
                Ok(json!({
                    "page": 1,
                    "pageSize": 20,
                    "totalRecords": 3,
                    "records": [
                        { "id": 10, "seriesId": 1, "episodeId": 101, "downloadId": "HASH10", "title": "Ep1" },
                        { "id": 20, "seriesId": 1, "episodeId": 102, "downloadId": "HASH20", "title": "Ep2" },
                        { "id": 30, "seriesId": 2, "episodeId": 201, "downloadId": "HASH30", "title": "Ep3" }
                    ]
                }))
            }
            async fn radarr_compat_queue(&self) -> Result<Value> {
                Ok(json!({
                    "page": 1,
                    "pageSize": 20,
                    "totalRecords": 2,
                    "records": [
                        { "id": 11, "movieId": 55, "downloadId": "MHASH1", "title": "Movie1" },
                        { "id": 12, "movieId": 77, "downloadId": "MHASH2", "title": "Movie2" }
                    ]
                }))
            }
            async fn sonarr_compat_history(&self, _page_size: usize) -> Result<Value> {
                let recs: Vec<Value> = (1..=5)
                    .map(|i| json!({ "id": i, "sourceTitle": format!("Hist{i}") }))
                    .collect();
                Ok(json!({ "page": 1, "pageSize": 50, "totalRecords": 5, "records": recs }))
            }
            async fn sonarr_compat_wanted(
                &self,
                _cutoff: bool,
                _page_size: usize,
            ) -> Result<Value> {
                let recs: Vec<Value> = (1..=5)
                    .map(|i| json!({ "id": i, "title": format!("Want{i}") }))
                    .collect();
                Ok(json!({ "page": 1, "pageSize": 50, "totalRecords": 5, "records": recs }))
            }
            async fn radarr_compat_wanted(
                &self,
                _cutoff: bool,
                _page_size: usize,
            ) -> Result<Value> {
                let recs: Vec<Value> = (1..=5)
                    .map(|i| json!({ "id": i, "title": format!("Cutoff{i}") }))
                    .collect();
                Ok(json!({ "page": 1, "pageSize": 50, "totalRecords": 5, "records": recs }))
            }
            async fn control_transfer(
                &self,
                info_hash: &str,
                _action: TransferAction,
                _delete_policy: DeletePolicy,
            ) -> Result<()> {
                if self.locked.load(Ordering::SeqCst) {
                    return Err(MonarrError::Policy("locked".into()));
                }
                self.resumed.write().await.push(info_hash.to_string());
                Ok(())
            }
            async fn sonarr_compat_episode_update(&self, id: u64, body: Value) -> Result<Value> {
                if id == 999 {
                    return Err(MonarrError::NotFound("episode 999 not found".into()));
                }
                self.ep_updates.write().await.push(id);
                Ok(json!({ "id": id, "monitored": body["monitored"] }))
            }
        }

        let ctrl = Arc::new(ArrDiscoveryControl {
            locked: AtomicBool::new(false),
            naming_tv: tokio::sync::RwLock::new(
                serde_json::to_value(monarr_scoring::SonarrNamingConfig::default()).unwrap(),
            ),
            resumed: tokio::sync::RwLock::new(Vec::new()),
            ep_updates: tokio::sync::RwLock::new(Vec::new()),
        });
        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    enable_sonarr_compat: true,
                    sonarr_compat_api_key: Some(SecretString::new("sk")),
                    enable_radarr_compat: true,
                    radarr_compat_api_key: Some(SecretString::new("rk")),
                    ..Default::default()
                },
                control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        // /api/system/status alias and derive_url_base
        for (uri, key, exp_base) in [
            ("/sonarr/api/system/status", "sk", "/sonarr"),
            ("/radarr/api/system/status", "rk", "/radarr"),
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("X-Api-Key", key)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let v: Value = serde_json::from_slice(
                &axum::body::to_bytes(resp.into_body(), 16 * 1024)
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(v["urlBase"], exp_base);
        }

        // Unauthenticated requests to new endpoints fail closed with 401.
        for uri in [
            "/sonarr/api/v3/config/naming",
            "/sonarr/api/v3/config/host",
            "/sonarr/api/v3/config/mediamanagement",
            "/sonarr/api/v3/downloadclient",
            "/sonarr/api/v3/notification",
            "/sonarr/api/v3/system/backup",
            "/sonarr/api/v3/queue/details",
            "/radarr/api/v3/config/naming",
            "/radarr/api/v3/downloadclient",
        ] {
            let r = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{uri}");
        }

        // /config/naming GET/PUT + /config/host + /config/mediamanagement + /downloadclient + /notification + /system/backup
        let naming_put = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/sonarr/api/v3/config/naming")
                    .header("X-Api-Key", "sk")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "renameEpisodes": false, "seriesFolderFormat": "{Series Title}" })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(naming_put.status(), StatusCode::OK);
        let naming_v: Value = serde_json::from_slice(
            &axum::body::to_bytes(naming_put.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(naming_v["renameEpisodes"], false);

        // Radarr naming falls back cleanly on ModuleUnavailable
        let r_naming = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/config/naming")
                    .header("X-Api-Key", "rk")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_naming.status(), StatusCode::OK);

        let dc_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/sonarr/api/v3/downloadclient")
                    .header("X-Api-Key", "sk")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dc_resp.status(), StatusCode::OK);
        let dc_txt = String::from_utf8(
            axum::body::to_bytes(dc_resp.into_body(), 64 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(!dc_txt.contains("super-secret-qb-pass"));
        assert!(dc_txt.contains("seedbox-qb"));
        assert!(!dc_txt.contains("MonarrNativeBt"));

        let notif_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/sonarr/api/v3/notification")
                    .header("X-Api-Key", "sk")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(notif_resp.status(), StatusCode::OK);
        let notif_txt = String::from_utf8(
            axum::body::to_bytes(notif_resp.into_body(), 64 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(!notif_txt.contains("secret_tok"));
        assert!(!notif_txt.contains("wh-secret"));

        // /queue/details filtering + bad CSV -> 400
        let qd_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/sonarr/api/v3/queue/details?seriesId=1&episodeIds=102")
                    .header("X-Api-Key", "sk")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(qd_ok.status(), StatusCode::OK);
        let qd_arr: Value = serde_json::from_slice(
            &axum::body::to_bytes(qd_ok.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(qd_arr.as_array().unwrap().len(), 1);
        assert_eq!(qd_arr[0]["id"], 20);

        let qd_bad = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/sonarr/api/v3/queue/details?episodeIds=bad")
                    .header("X-Api-Key", "sk")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(qd_bad.status(), StatusCode::BAD_REQUEST);

        // Real (page - 1) * pageSize slicing on queue, history, wanted/missing, wanted/cutoff
        for uri in [
            "/sonarr/api/v3/queue?page=2&pageSize=2",
            "/sonarr/api/v3/history?page=2&pageSize=2",
            "/sonarr/api/v3/wanted/missing?page=2&pageSize=2",
            "/radarr/api/v3/wanted/cutoff?page=2&pageSize=2",
        ] {
            let key = if uri.starts_with("/radarr") {
                "rk"
            } else {
                "sk"
            };
            let r = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("X-Api-Key", key)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK, "{uri}");
            let v: Value = serde_json::from_slice(
                &axum::body::to_bytes(r.into_body(), 16 * 1024)
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(v["page"], 2, "{uri}");
            assert_eq!(v["pageSize"], 2, "{uri}");
            let expected_len = if uri.contains("/queue") { 1 } else { 2 };
            assert_eq!(
                v["records"].as_array().unwrap().len(),
                expected_len,
                "{uri}"
            );
        }

        // POST /queue/grab/{id}
        let grab_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/sonarr/api/v3/queue/grab/10")
                    .header("X-Api-Key", "sk")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(grab_ok.status(), StatusCode::OK);
        assert_eq!(ctrl.resumed.read().await.as_slice(), &["HASH10"]);

        let grab_404 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/sonarr/api/v3/queue/grab/999")
                    .header("X-Api-Key", "sk")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(grab_404.status(), StatusCode::NOT_FOUND);

        ctrl.locked.store(true, Ordering::SeqCst);
        let grab_403 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/sonarr/api/v3/queue/grab/10")
                    .header("X-Api-Key", "sk")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(grab_403.status(), StatusCode::FORBIDDEN);

        // PUT /episode/monitor clean error handling
        for bad_body in [
            json!({ "episodeIds": [], "monitored": true }),
            json!({ "episodeIds": [101] }),
            json!({ "episodeIds": ["abc"], "monitored": true }),
        ] {
            let r = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("PUT")
                        .uri("/sonarr/api/v3/episode/monitor")
                        .header("X-Api-Key", "sk")
                        .header("content-type", "application/json")
                        .body(Body::from(bad_body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        }

        let ep_404 = app
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/sonarr/api/v3/episode/monitor")
                    .header("X-Api-Key", "sk")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "episodeIds": [999], "monitored": false }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ep_404.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn f067_f077_ssrf_redaction_telemetry_budget_and_youtube_oauth() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Start a mock assistant HTTP server to inspect outbound redacted JSON payloads.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured_bodies = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
        let captured_clone = Arc::clone(&captured_bodies);
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let cb = Arc::clone(&captured_clone);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 32768];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let raw = String::from_utf8_lossy(&buf[..n]).to_string();
                    if let Some((_, body)) = raw.split_once("\r\n\r\n") {
                        cb.lock().await.push(body.to_string());
                    }
                    let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\n\r\n{\"ok\":true}";
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        struct OauthAssistantTestControl;
        #[async_trait]
        impl ControlPlane for OauthAssistantTestControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: "m".into(),
                    description: "d".into(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, patch: Value) -> Result<Value> {
                Ok(patch)
            }
            async fn youtube_oauth_web_start(&self, redirect_uri: Option<&str>) -> Result<Value> {
                Ok(json!({ "redirect_uri": redirect_uri }))
            }
        }

        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("sec-tok")),
                    assistant_url: Some(format!("http://{addr}")),
                    ..Default::default()
                },
                control: Arc::new(OauthAssistantTestControl),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        // SSRF / scheme checks on assistant_url and tv_gateway_url in PATCH /api/v1/config
        for bad_url in [
            "http://169.254.169.254/latest/meta-data",
            "ftp://127.0.0.1:8788",
            "http://0.0.0.0:8788",
            "http://[::ffff:169.254.169.254]/",
            "http://metadata.google.internal/",
        ] {
            let r = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("PATCH")
                        .uri("/api/v1/config")
                        .header(header::AUTHORIZATION, "Bearer sec-tok")
                        .header("content-type", "application/json")
                        .body(Body::from(
                            json!({ "web": { "assistant_url": bad_url } }).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{bad_url}");

            let r2 = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("PATCH")
                        .uri("/api/v1/config")
                        .header(header::AUTHORIZATION, "Bearer sec-tok")
                        .header("content-type", "application/json")
                        .body(Body::from(
                            json!({ "web": { "tv_gateway_url": bad_url } }).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r2.status(), StatusCode::BAD_REQUEST, "{bad_url}");
        }

        // Unauthenticated 404/401/403 probe traffic must NOT capture site errors.
        for uri in [
            "/nonexistent-probe",
            "/api/v1/status",
            "/sonarr/api/v3/system/status",
        ] {
            let _ = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
        }
        let errs_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/web/errors")
                    .header(header::AUTHORIZATION, "Bearer sec-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let errs_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(errs_resp.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(errs_json["total_count"], 0);
        assert_eq!(errs_json["items"].as_array().unwrap().len(), 0);
        assert!(!should_capture_http_site_error("/api/v1/library", 404));
        assert!(!should_capture_http_site_error("/api/v1/status", 401));
        assert!(!should_capture_http_site_error("/api/v1/status", 403));

        // Disabled optional modules return 503 with x-monarr-module-unavailable and do NOT trigger auto-triage site errors.
        let mod_err = json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "module 'notifications' is disabled or unavailable",
        );
        assert_eq!(mod_err.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            mod_err
                .headers()
                .get("x-monarr-module-unavailable")
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );
        let notif_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/notifications/channels")
                    .header(header::AUTHORIZATION, "Bearer sec-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(notif_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            notif_resp
                .headers()
                .get("x-monarr-module-unavailable")
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );
        let errs_after = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/web/errors")
                    .header(header::AUTHORIZATION, "Bearer sec-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let errs_after_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(errs_after.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(errs_after_json["total_count"], 0);

        let ce_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/web/telemetry/client-error")
                    .header(header::AUTHORIZATION, "Bearer sec-tok")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "kind": "wasm_ui_error",
                            "message": "HTTP 503: module 'postprocess' is disabled or unavailable",
                            "tab": "/api/v1/postprocess/jobs"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ce_resp.status(), StatusCode::OK);
        let ce_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(ce_resp.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(ce_json["ignored"], "module_unavailable");
        let errs_after_ce = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/web/errors")
                    .header(header::AUTHORIZATION, "Bearer sec-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let errs_after_ce_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(errs_after_ce.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(errs_after_ce_json["total_count"], 0);

        // Outbound assistant diagnose & auto-remediate payloads redact secret keys and URLs.
        let diag = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/assistant/diagnose")
                    .header(header::AUTHORIZATION, "Bearer sec-tok")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "prompt": "check",
                            "passkey": "secret-pk-999",
                            "url": "https://tracker.test/dl?authkey=ak999&torrent_pass=tp999"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(diag.status(), StatusCode::OK);

        let rem = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/assistant/auto-remediate")
                    .header(header::AUTHORIZATION, "Bearer sec-tok")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "api_key": "secret-api-888",
                            "password": "secret-pw-777"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rem.status(), StatusCode::OK);

        let bodies = captured_bodies.lock().await;
        assert_eq!(bodies.len(), 2);
        let joined = bodies.join("\n");
        assert!(!joined.contains("secret-pk-999"));
        assert!(!joined.contains("ak999"));
        assert!(!joined.contains("tp999"));
        assert!(!joined.contains("secret-api-888"));
        assert!(!joined.contains("secret-pw-777"));

        // YouTube OAuth web start: Host validation, X-Forwarded-Proto, and redirect_uri validation
        let bad_host = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/youtube/oauth/start")
                    .header(header::AUTHORIZATION, "Bearer sec-tok")
                    .header(header::HOST, "evil.com/foo")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(
            matches!(
                bad_host.status(),
                StatusCode::FORBIDDEN | StatusCode::BAD_REQUEST
            ),
            "unexpected status for malformed/untrusted Host header: {}",
            bad_host.status()
        );

        let bad_redir = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/youtube/oauth/start")
                    .header(header::AUTHORIZATION, "Bearer sec-tok")
                    .header(header::HOST, "monarr.local:8787")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "redirect_uri": "https://attacker.example/api/v1/youtube/oauth/callback" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_redir.status(), StatusCode::BAD_REQUEST);

        let bad_path = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/youtube/oauth/start")
                    .header(header::AUTHORIZATION, "Bearer sec-tok")
                    .header(header::HOST, "monarr.local:8787")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "redirect_uri": "http://127.0.0.1:8787/wrong/path" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_path.status(), StatusCode::BAD_REQUEST);

        let ok_xfp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/youtube/oauth/start")
                    .header(header::AUTHORIZATION, "Bearer sec-tok")
                    .header(header::HOST, "monarr.local")
                    .header("x-forwarded-proto", "https")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_xfp.status(), StatusCode::OK);
        let ok_xfp_v: Value = serde_json::from_slice(
            &axum::body::to_bytes(ok_xfp.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            ok_xfp_v["redirect_uri"],
            "https://monarr.local/api/v1/youtube/oauth/callback"
        );

        let ok_loopback = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/youtube/oauth/start")
                    .header(header::AUTHORIZATION, "Bearer sec-tok")
                    .header(header::HOST, "monarr.local")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "redirect_uri": "http://127.0.0.1:8787/api/v1/youtube/oauth/callback" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_loopback.status(), StatusCode::OK);

        srv.abort();
    }

    #[tokio::test]
    async fn precompressed_assets_and_security_headers_work() {
        let control: Arc<dyn ControlPlane> =
            Arc::new(TestControl::with_cfg(MonarrConfig::default()));
        let state = WebAppState {
            cfg: WebConfig {
                enable_ui: true,
                ..Default::default()
            },
            control,
            mcp: None,
            events: EventBus::default(),
        };
        let app = build_router(state, None);

        // 1. /healthz sets strict security headers.
        let hz = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(hz.status(), StatusCode::OK);
        assert_eq!(
            hz.headers()
                .get(header::X_CONTENT_TYPE_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        assert_eq!(
            hz.headers()
                .get(header::X_FRAME_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("DENY")
        );
        assert_eq!(
            hz.headers()
                .get(header::REFERRER_POLICY)
                .and_then(|v| v.to_str().ok()),
            Some("no-referrer")
        );
        let csp = hz
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(csp.contains("default-src 'self'"));
        assert!(csp.contains("frame-ancestors 'none'"));

        // 2. Dashboard / serves pre-compressed gzip when Accept-Encoding: gzip, plus ETag + security headers.
        let gz_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header(header::ACCEPT_ENCODING, "gzip, deflate")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(gz_resp.status(), StatusCode::OK);
        assert_eq!(
            gz_resp
                .headers()
                .get(header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("gzip")
        );
        let etag = gz_resp
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .unwrap()
            .to_string();
        assert_eq!(etag, assets::DASHBOARD_HTML_ETAG);

        // 3. If-None-Match returns 304 Not Modified with empty body.
        let not_mod = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header(header::IF_NONE_MATCH, &etag)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(not_mod.status(), StatusCode::NOT_MODIFIED);

        // 4. Identity fallback without Accept-Encoding decodes cleanly.
        let plain_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/assets/globe.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(plain_resp.status(), StatusCode::OK);
        assert!(plain_resp.headers().get(header::CONTENT_ENCODING).is_none());
        let body = axum::body::to_bytes(plain_resp.into_body(), 2 * 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), globe::UI_GLOBE_JS.as_bytes());
    }

    #[tokio::test]
    async fn cached_transfers_shares_single_fetch_across_json_and_typed() {
        struct CountingTransferControl {
            calls: AtomicU64,
        }
        #[async_trait]
        impl ControlPlane for CountingTransferControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: "m".into(),
                    description: "d".into(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(vec![])
            }
        }

        let ctrl = Arc::new(CountingTransferControl {
            calls: AtomicU64::new(0),
        });
        let st = WebAppState {
            cfg: WebConfig::default(),
            control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
            mcp: None,
            events: EventBus::default(),
        };
        let cache = WebReadCache::new();
        let raw = cache.get_transfers_full_json(&st).await.unwrap();
        let typed = cache.get_transfers(&st).await.unwrap();
        assert_eq!(typed.len(), 0);
        assert!(raw.starts_with(b"{"));
        assert_eq!(
            ctrl.calls.load(Ordering::SeqCst),
            1,
            "typed list and pre-serialized JSON must share one ControlPlane fetch"
        );
    }

    #[tokio::test]
    async fn monarr_err_response_emits_typed_headers_and_json_contract() {
        use axum::body::to_bytes;

        let disabled_resp = monarr_err_response(&MonarrError::ModuleDisabled(ModuleId::Horizon));
        assert_eq!(disabled_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            disabled_resp
                .headers()
                .get("x-monarr-module-unavailable")
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );
        assert_eq!(
            disabled_resp
                .headers()
                .get("x-monarr-module-state")
                .and_then(|v| v.to_str().ok()),
            Some("disabled")
        );
        let body = to_bytes(disabled_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["code"], json!("module_disabled"));
        assert_eq!(v["module"], json!("horizon"));
        assert_eq!(v["state"], json!("disabled"));
        assert!(v["error"].as_str().unwrap().contains("is disabled"));

        let not_compiled_resp =
            monarr_err_response(&MonarrError::ModuleNotCompiled(ModuleId::MediaServer));
        assert_eq!(not_compiled_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            not_compiled_resp
                .headers()
                .get("x-monarr-module-unavailable")
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );
        assert_eq!(
            not_compiled_resp
                .headers()
                .get("x-monarr-module-state")
                .and_then(|v| v.to_str().ok()),
            Some("not_compiled")
        );
        let body = to_bytes(not_compiled_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["code"], json!("module_not_compiled"));
        assert_eq!(v["module"], json!("media-server"));
        assert_eq!(v["state"], json!("not_compiled"));

        // Fallback json_err also recognizes "is disabled" for 503 responses.
        let fallback_resp = json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "module 'cross-seed' is disabled",
        );
        assert_eq!(
            fallback_resp
                .headers()
                .get("x-monarr-module-unavailable")
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );
        assert_eq!(
            fallback_resp
                .headers()
                .get("x-monarr-module-state")
                .and_then(|v| v.to_str().ok()),
            Some("disabled")
        );

        let policy_resp = monarr_err_response(&MonarrError::Policy("cannot disable web".into()));
        assert_eq!(policy_resp.status(), StatusCode::FORBIDDEN);
        assert!(policy_resp
            .headers()
            .get("x-monarr-module-unavailable")
            .is_none());
    }

    #[tokio::test]
    async fn compat_shims_and_keys_toggle_dynamically_across_cutover_and_rollback() {
        struct DynamicCompatControl {
            live_cfg: Arc<tokio::sync::RwLock<WebConfig>>,
        }

        #[async_trait]
        impl ControlPlane for DynamicCompatControl {
            async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
                Ok(())
            }
            async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
                Ok(())
            }
            async fn status_json(&self) -> Result<Value> {
                let w = self.live_cfg.read().await;
                Ok(json!({
                    "instance_name": "monarr-compat-test",
                    "compat_shims": {
                        "enable_sonarr_compat": w.enable_sonarr_compat,
                        "enable_radarr_compat": w.enable_radarr_compat,
                        "enable_torznab_proxy": w.enable_torznab_proxy,
                    }
                }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: id.as_str().into(),
                    description: String::new(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn torznab_proxy_request(
                &self,
                _indexer_id: Option<&str>,
                _params: std::collections::BTreeMap<String, String>,
            ) -> Result<Value> {
                Ok(json!({
                    "status_code": 200,
                    "content_type": "application/xml; charset=utf-8",
                    "body": "<caps/>"
                }))
            }
        }

        let boot_cfg = WebConfig {
            auth_token: Some(SecretString::new("main-admin-token")),
            enable_sonarr_compat: false,
            enable_radarr_compat: false,
            enable_torznab_proxy: false,
            ..Default::default()
        };
        let live_web_cfg = Arc::new(tokio::sync::RwLock::new(boot_cfg.clone()));
        let ctrl = Arc::new(DynamicCompatControl {
            live_cfg: Arc::clone(&live_web_cfg),
        });
        let app = build_router_with_live_config(
            WebAppState {
                cfg: boot_cfg,
                control: ctrl,
                mcp: None,
                events: EventBus::default(),
            },
            None,
            Arc::clone(&live_web_cfg),
        );

        // 1. Pre-cutover (all compat shims disabled) -> all return 404
        for uri in [
            "/sonarr/api/v3/system/status",
            "/radarr/api/v3/system/status",
            "/qbit/api/v2/app/version",
            "/torznab/all/api?t=caps",
        ] {
            let r = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                r.status(),
                StatusCode::NOT_FOUND,
                "{uri} must 404 before cutover"
            );
        }

        // 2. Cutover enables all shims + dedicated compat API keys WITHOUT rebuilding router
        {
            let mut w = live_web_cfg.write().await;
            w.enable_sonarr_compat = true;
            w.enable_radarr_compat = true;
            w.enable_torznab_proxy = true;
            w.sonarr_compat_api_key = Some(SecretString::new("live-sonarr-key"));
            w.radarr_compat_api_key = Some(SecretString::new("live-radarr-key"));
            w.torznab_api_key = Some(SecretString::new("live-torznab-key"));
        }

        // Main auth token must NOT satisfy dedicated live Sonarr/Radarr/Torznab keys
        let bad_sonarr = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/sonarr/api/v3/system/status")
                    .header("X-Api-Key", "main-admin-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_sonarr.status(), StatusCode::UNAUTHORIZED);

        let ok_sonarr = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/sonarr/api/v3/system/status")
                    .header("X-Api-Key", "live-sonarr-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_sonarr.status(), StatusCode::OK);

        let ok_radarr = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/system/status")
                    .header("X-Api-Key", "live-radarr-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_radarr.status(), StatusCode::OK);

        let bad_tz = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/torznab/all/api?t=caps&apikey=wrong")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_tz.status(), StatusCode::UNAUTHORIZED);

        let ok_tz = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/torznab/all/api?t=caps&apikey=live-torznab-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_tz.status(), StatusCode::OK);

        // 3. Rollback disables all shims immediately WITHOUT router rebuild -> all return 404
        {
            let mut w = live_web_cfg.write().await;
            w.enable_sonarr_compat = false;
            w.enable_radarr_compat = false;
            w.enable_torznab_proxy = false;
        }
        for (uri, hdr_name, hdr_val) in [
            (
                "/sonarr/api/v3/system/status",
                "X-Api-Key",
                "live-sonarr-key",
            ),
            (
                "/radarr/api/v3/system/status",
                "X-Api-Key",
                "live-radarr-key",
            ),
            (
                "/torznab/all/api?t=caps&apikey=live-torznab-key",
                "X-Api-Key",
                "live-torznab-key",
            ),
        ] {
            let r = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header(hdr_name, hdr_val)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                r.status(),
                StatusCode::NOT_FOUND,
                "{uri} must 404 immediately after rollback"
            );
        }
    }

    #[test]
    fn livetv_normalize_route_path_and_slow_exemptions() {
        let cases = [
            ("/livetv/m3u/ltv_secretToken123456", "/livetv/m3u/:token"),
            (
                "/livetv/epg/ltv_secretToken123456.xml.gz",
                "/livetv/epg/:token",
            ),
            (
                "/livetv/stream/ltv_secretToken123456/ch-espn-1",
                "/livetv/stream/:token/:id",
            ),
            (
                "/livetv/logo/deadbeef0123456789abcdef01234567/logo-42",
                "/livetv/logo/:sig/:id",
            ),
            (
                "/xc/live/alice_user/super_secret_pass/101.ts",
                "/xc/live/:user/:pass/:id",
            ),
            (
                "/xc/movie/alice_user/super_secret_pass/501.mp4",
                "/xc/movie/:user/:pass/:id",
            ),
            (
                "/xc/series/alice_user/super_secret_pass/701.mkv",
                "/xc/series/:user/:pass/:id",
            ),
            (
                "/xc/timeshift/alice_user/super_secret_pass/60/2026-12-05:12-00/101.ts",
                "/xc/timeshift/:user/:pass/:id",
            ),
            (
                "/xc/alice_user/super_secret_pass/101",
                "/xc/:user/:pass/:id",
            ),
            ("/xc/player_api.php", "/xc/player_api.php"),
            ("/xc/get.php", "/xc/get.php"),
            ("/xc/xmltv.php", "/xc/xmltv.php"),
            (
                "/hdhr/ltv_secretToken123456/discover.json",
                "/hdhr/:token/discover.json",
            ),
            (
                "/hdhr/ltv_secretToken123456/auto/v101.1",
                "/hdhr/:token/auto/:id",
            ),
            ("/hdhr/discover.json", "/hdhr/discover.json"),
            ("/hdhr/auto/v101", "/hdhr/auto/:id"),
        ];

        for (raw, expected) in cases {
            let norm = normalize_route_path(raw);
            assert_eq!(norm, expected, "normalize_route_path({raw})");
            assert!(
                !norm.contains("ltv_secretToken")
                    && !norm.contains("alice_user")
                    && !norm.contains("super_secret_pass")
                    && !norm.contains("deadbeef"),
                "secret leaked in normalized path for {raw}: {norm}"
            );
        }

        // Streaming & SSE routes must be exempt from 3s slow-response warnings.
        for path in [
            "/livetv/stream/:token/:id",
            "/hdhr/:token/auto/:id",
            "/hdhr/auto/:id",
            "/xc/live/:user/:pass/:id",
            "/xc/movie/:user/:pass/:id",
            "/xc/series/:user/:pass/:id",
            "/xc/timeshift/:user/:pass/:id",
            "/xc/:user/:pass/:id",
            "/api/v1/livetv/telemetry/stream",
        ] {
            assert_eq!(
                slow_threshold_ms_for_path(path),
                u64::MAX,
                "expected slow-response exemption for {path}"
            );
        }
        assert_eq!(slow_threshold_ms_for_path("/api/v1/livetv/sources"), 3_000);
    }

    #[tokio::test]
    async fn livetv_router_mount_non_admin_cookie_passthrough_and_xc_rate_limit() {
        struct NonAdminUserControl {
            livetv_enabled: std::sync::atomic::AtomicBool,
        }
        #[async_trait]
        impl ControlPlane for NonAdminUserControl {
            async fn require_module_enabled(&self, id: ModuleId) -> Result<()> {
                if id == ModuleId::LiveTv {
                    if self
                        .livetv_enabled
                        .load(std::sync::atomic::Ordering::SeqCst)
                    {
                        Ok(())
                    } else {
                        Err(MonarrError::ModuleDisabled(ModuleId::LiveTv))
                    }
                } else {
                    Err(MonarrError::ModuleNotCompiled(id))
                }
            }
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: "m".into(),
                    description: "d".into(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn seerr_auth_check(&self) -> Result<Value> {
                Ok(json!({ "users_total": 1, "setup_required": false }))
            }
            async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
                if token == "non-admin-session" {
                    Ok(json!({
                        "valid": true,
                        "user": {
                            "id": "u-viewer",
                            "username": "viewer",
                            "role": "user",
                            "is_admin": false
                        }
                    }))
                } else {
                    Ok(json!({ "valid": false }))
                }
            }
            async fn livetv_list_sources(&self) -> Result<Value> {
                Ok(json!({ "sources": [] }))
            }
        }

        // Mock protocol router:
        // - /hdhr/tok/discover.json returns 200
        // - /livetv/m3u/tok returns 200
        // - /xc/player_api.php returns 200 with {"user_info":{"auth":0}} and x-monarr-auth-failed: 1
        // - /xc/spoof-check echoes whether incoming request still contained x-monarr-auth-failed
        let mock_livetv_router = Router::new()
            .route(
                "/hdhr/{token}/discover.json",
                get(|| async { Json(json!({ "DeviceID": "AABBCCDD" })) }),
            )
            .route(
                "/livetv/m3u/{token}",
                get(|| async { (StatusCode::OK, "#EXTM3U\n") }),
            )
            .route(
                "/xc/player_api.php",
                get(|| async {
                    let mut resp = Json(json!({ "user_info": { "auth": 0 } })).into_response();
                    resp.headers_mut().insert(
                        header::HeaderName::from_static(INTERNAL_AUTH_FAILED_HEADER),
                        HeaderValue::from_static("1"),
                    );
                    resp
                }),
            )
            .route(
                "/xc/spoof-check",
                get(|headers: HeaderMap| async move {
                    let saw = headers.contains_key(INTERNAL_AUTH_FAILED_HEADER);
                    Json(json!({ "saw_spoofed_header": saw }))
                }),
            );

        let ctrl = Arc::new(NonAdminUserControl {
            livetv_enabled: std::sync::atomic::AtomicBool::new(true),
        });
        let state = WebAppState {
            cfg: WebConfig {
                auth_token: None,
                auth_max_failures: 3,
                auth_ban_secs: 60,
                ..Default::default()
            },
            control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
            mcp: None,
            events: EventBus::default(),
        };

        // Verify WebServerModule::new + with_livetv_router builder preserves ::new verbatim.
        let module = WebServerModule::new(state.clone(), None)
            .with_livetv_router(Some(mock_livetv_router.clone()));
        assert!(module.livetv_router.is_some());

        let app = build_router_with_livetv(state, None, Some(mock_livetv_router));
        let peer: SocketAddr = "203.0.113.10:55555".parse().unwrap();

        // 1. Non-admin session cookie must pass through to self-authed external routes (/hdhr/, /livetv/, /xc/)
        //    instead of getting 403 from session_rbac_middleware.
        for uri in ["/hdhr/ltv_abc/discover.json", "/livetv/m3u/ltv_abc"] {
            let mut req = Request::builder()
                .uri(uri)
                .header(header::COOKIE, "monarr_session=non-admin-session")
                .body(Body::empty())
                .unwrap();
            req.extensions_mut().insert(ConnectInfo(peer));
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::OK,
                "non-admin cookie should pass through to {uri}"
            );
        }

        // 2. Non-admin session cookie MUST still get 403 on admin /api/v1/livetv/sources.
        {
            let mut req = Request::builder()
                .uri("/api/v1/livetv/sources")
                .header(header::COOKIE, "monarr_session=non-admin-session")
                .body(Body::empty())
                .unwrap();
            req.extensions_mut().insert(ConnectInfo(peer));
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        }

        // 3. Anti-spoof: client-supplied x-monarr-auth-failed header is stripped on ingress.
        {
            let mut req = Request::builder()
                .uri("/xc/spoof-check")
                .header(INTERNAL_AUTH_FAILED_HEADER, "1")
                .body(Body::empty())
                .unwrap();
            req.extensions_mut().insert(ConnectInfo(peer));
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let body = axum::body::to_bytes(resp.into_body(), 1024 * 64)
                .await
                .unwrap();
            let v: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(v["saw_spoofed_header"], false);
        }

        // 4. Failed XC auth (HTTP 200 with x-monarr-auth-failed: 1) strips the internal header
        //    from the client response AND triggers AuthRateLimiter 429 lockout after 3 failures.
        let attacker: SocketAddr = "198.51.100.77:41234".parse().unwrap();
        for attempt in 1..=3 {
            let mut req = Request::builder()
                .uri("/xc/player_api.php?username=bad&password=wrong")
                .body(Body::empty())
                .unwrap();
            req.extensions_mut().insert(ConnectInfo(attacker));
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::OK,
                "XC bad auth attempt {attempt} returns wire-compat 200"
            );
            assert!(
                resp.headers().get(INTERNAL_AUTH_FAILED_HEADER).is_none(),
                "internal x-monarr-auth-failed header must be stripped before reaching client"
            );
        }
        // 4th request from same IP must be locked out with 429 Too Many Requests!
        {
            let mut req = Request::builder()
                .uri("/xc/player_api.php?username=bad&password=wrong")
                .body(Body::empty())
                .unwrap();
            req.extensions_mut().insert(ConnectInfo(attacker));
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
            assert!(resp.headers().get(header::RETRY_AFTER).is_some());
        }

        // 5. Disabling ModuleId::LiveTv at runtime fails closed on /hdhr/*, /livetv/*, /xc/*
        //    while leaving unrelated routes (/healthz) operational.
        ctrl.livetv_enabled
            .store(false, std::sync::atomic::Ordering::SeqCst);
        for uri in [
            "/hdhr/ltv_abc/discover.json",
            "/livetv/m3u/ltv_abc",
            "/xc/player_api.php",
        ] {
            let mut req = Request::builder().uri(uri).body(Body::empty()).unwrap();
            req.extensions_mut().insert(ConnectInfo(peer));
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "{uri} must fail closed (503) when ModuleId::LiveTv is disabled"
            );
        }
        {
            let mut req = Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap();
            req.extensions_mut().insert(ConnectInfo(peer));
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
        }
    }

    #[tokio::test]
    async fn livetv_legacy_and_additive_admin_routes_delegate_to_control_plane() {
        struct FullLiveTvMockControl;
        #[async_trait]
        impl ControlPlane for FullLiveTvMockControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: "m".into(),
                    description: "d".into(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            // Legacy 5
            async fn list_live_channels(&self) -> Result<Value> {
                Ok(json!({ "channels": [{ "id": "legacy-1" }] }))
            }
            async fn upsert_live_channel(&self, req: Value) -> Result<Value> {
                Ok(json!({ "legacy_upsert": req }))
            }
            async fn livetv_import_m3u(&self, m3u: &str) -> Result<Value> {
                Ok(json!({ "imported_len": m3u.len() }))
            }
            async fn livetv_m3u(&self) -> Result<String> {
                Ok("#EXTM3U\n".into())
            }
            async fn livetv_xmltv(&self) -> Result<String> {
                Ok("<tv/>".into())
            }
            // Additive
            async fn livetv_status(&self) -> Result<Value> {
                Ok(json!({ "route": "status" }))
            }
            async fn livetv_list_sources(&self) -> Result<Value> {
                Ok(json!({ "route": "sources" }))
            }
            async fn livetv_upsert_source(&self, req: Value) -> Result<Value> {
                Ok(json!({ "route": "upsert_source", "req": req }))
            }
            async fn livetv_delete_source(&self, id: &str) -> Result<Value> {
                Ok(json!({ "route": "delete_source", "id": id }))
            }
            async fn livetv_sync_source(&self, id: &str) -> Result<Value> {
                Ok(json!({ "route": "sync_source", "id": id }))
            }
            async fn livetv_list_stream_profiles(&self) -> Result<Value> {
                Ok(json!({ "route": "stream_profiles" }))
            }
            async fn livetv_upsert_stream_profile(&self, req: Value) -> Result<Value> {
                Ok(json!({ "route": "upsert_stream_profile", "req": req }))
            }
            async fn livetv_delete_stream_profile(&self, id: &str) -> Result<Value> {
                Ok(json!({ "route": "delete_stream_profile", "id": id }))
            }
            async fn livetv_list_groups(
                &self,
                include_adult: bool,
                include_hidden: bool,
            ) -> Result<Value> {
                Ok(json!({
                    "route": "groups",
                    "include_adult": include_adult,
                    "include_hidden": include_hidden
                }))
            }
            async fn livetv_upsert_group(&self, req: Value) -> Result<Value> {
                Ok(json!({ "route": "upsert_group", "req": req }))
            }
            async fn livetv_delete_group(&self, id: &str) -> Result<Value> {
                Ok(json!({ "route": "delete_group", "id": id }))
            }
            async fn livetv_list_channels_page(&self, query: Value) -> Result<Value> {
                Ok(json!({ "route": "channels_page", "query": query }))
            }
            async fn livetv_get_channel(&self, id: &str) -> Result<Value> {
                Ok(json!({ "route": "get_channel", "id": id }))
            }
            async fn livetv_upsert_channel(&self, req: Value) -> Result<Value> {
                Ok(json!({ "route": "upsert_channel", "req": req }))
            }
            async fn livetv_delete_channel(&self, id: &str) -> Result<Value> {
                Ok(json!({ "route": "delete_channel", "id": id }))
            }
            async fn livetv_get_channel_streams(&self, channel_id: &str) -> Result<Value> {
                Ok(json!({ "route": "get_channel_streams", "channel_id": channel_id }))
            }
            async fn livetv_set_channel_streams(
                &self,
                channel_id: &str,
                req: Value,
            ) -> Result<Value> {
                Ok(json!({ "route": "set_channel_streams", "channel_id": channel_id, "req": req }))
            }
            async fn livetv_list_streams_page(&self, query: Value) -> Result<Value> {
                Ok(json!({ "route": "streams_page", "query": query }))
            }
            async fn livetv_list_channel_profiles(&self) -> Result<Value> {
                Ok(json!({ "route": "profiles" }))
            }
            async fn livetv_upsert_channel_profile(&self, req: Value) -> Result<Value> {
                Ok(json!({ "route": "upsert_profile", "req": req }))
            }
            async fn livetv_delete_channel_profile(&self, id: &str) -> Result<Value> {
                Ok(json!({ "route": "delete_profile", "id": id }))
            }
            async fn livetv_set_channel_profile_items(
                &self,
                profile_id: &str,
                req: Value,
            ) -> Result<Value> {
                Ok(json!({ "route": "set_profile_items", "profile_id": profile_id, "req": req }))
            }
            async fn livetv_list_rules(&self) -> Result<Value> {
                Ok(json!({ "route": "rules" }))
            }
            async fn livetv_upsert_rule(&self, req: Value) -> Result<Value> {
                Ok(json!({ "route": "upsert_rule", "req": req }))
            }
            async fn livetv_delete_rule(&self, id: &str) -> Result<Value> {
                Ok(json!({ "route": "delete_rule", "id": id }))
            }
            async fn livetv_rules_preview(&self, req: Value) -> Result<Value> {
                Ok(json!({ "route": "rules_preview", "req": req }))
            }
            async fn livetv_rules_apply(&self, req: Value) -> Result<Value> {
                Ok(json!({ "route": "rules_apply", "req": req }))
            }
            async fn livetv_list_epg_sources(&self) -> Result<Value> {
                Ok(json!({ "route": "epg_sources" }))
            }
            async fn livetv_upsert_epg_source(&self, req: Value) -> Result<Value> {
                Ok(json!({ "route": "upsert_epg_source", "req": req }))
            }
            async fn livetv_delete_epg_source(&self, id: &str) -> Result<Value> {
                Ok(json!({ "route": "delete_epg_source", "id": id }))
            }
            async fn livetv_sync_epg_source(&self, id: &str) -> Result<Value> {
                Ok(json!({ "route": "sync_epg_source", "id": id }))
            }
            async fn livetv_epg_guide(&self, query: Value) -> Result<Value> {
                Ok(json!({ "route": "epg_guide", "query": query }))
            }
            async fn livetv_epg_now(&self, query: Value) -> Result<Value> {
                Ok(json!({ "route": "epg_now", "query": query }))
            }
            async fn livetv_epg_automatch_preview(&self, req: Value) -> Result<Value> {
                Ok(json!({ "route": "epg_automatch_preview", "req": req }))
            }
            async fn livetv_epg_automatch_apply(&self, req: Value) -> Result<Value> {
                Ok(json!({ "route": "epg_automatch_apply", "req": req }))
            }
            async fn livetv_list_clients(&self) -> Result<Value> {
                Ok(json!({ "route": "clients" }))
            }
            async fn livetv_upsert_client(&self, req: Value) -> Result<Value> {
                Ok(json!({ "route": "upsert_client", "req": req }))
            }
            async fn livetv_rotate_client(&self, id: &str) -> Result<Value> {
                Ok(json!({ "route": "rotate_client", "id": id }))
            }
            async fn livetv_revoke_client(&self, id: &str) -> Result<Value> {
                Ok(json!({ "route": "revoke_client", "id": id }))
            }
            async fn livetv_delete_client(&self, id: &str) -> Result<Value> {
                Ok(json!({ "route": "delete_client", "id": id }))
            }
            async fn livetv_endpoints_preview(
                &self,
                client_id: Option<&str>,
                base_url: Option<&str>,
            ) -> Result<Value> {
                Ok(json!({
                    "route": "endpoints_preview",
                    "client_id": client_id,
                    "base_url": base_url
                }))
            }
            async fn livetv_list_sessions(&self) -> Result<Value> {
                Ok(json!({ "route": "sessions" }))
            }
            async fn livetv_session_kick(&self, session_id: &str) -> Result<Value> {
                Ok(json!({ "route": "kick_session", "id": session_id }))
            }
            async fn livetv_session_failover(&self, channel_id: &str) -> Result<Value> {
                Ok(json!({ "route": "failover", "channel_id": channel_id }))
            }
            async fn livetv_session_reconnect(&self, channel_id: &str) -> Result<Value> {
                Ok(json!({ "route": "reconnect", "channel_id": channel_id }))
            }
            async fn livetv_telemetry_snapshot(&self) -> Result<Value> {
                Ok(json!({ "active_channels": 2, "active_clients": 5 }))
            }
            async fn livetv_telemetry_subscribe(
                &self,
            ) -> Result<tokio::sync::broadcast::Receiver<Value>> {
                let (tx, rx) = tokio::sync::broadcast::channel(4);
                let _ = tx.send(json!({ "active_channels": 2 }));
                Ok(rx)
            }
            async fn livetv_vod_mappings(&self, query: Value) -> Result<Value> {
                Ok(json!({ "route": "vod_mappings", "query": query }))
            }
            async fn livetv_vod_sync(&self, req: Value) -> Result<Value> {
                Ok(json!({ "route": "vod_sync", "req": req }))
            }
        }

        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("admin-secret")),
                    ..Default::default()
                },
                control: Arc::new(FullLiveTvMockControl),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        let call = |method: &str, uri: &str, body: Option<Value>| {
            let app = app.clone();
            let method = method.to_string();
            let uri = uri.to_string();
            async move {
                let mut builder = Request::builder()
                    .method(method.as_str())
                    .uri(&uri)
                    .header(header::AUTHORIZATION, "Bearer admin-secret");
                let req = if let Some(b) = body {
                    builder = builder.header(header::CONTENT_TYPE, "application/json");
                    builder.body(Body::from(b.to_string())).unwrap()
                } else {
                    builder.body(Body::empty()).unwrap()
                };
                app.oneshot(req).await.unwrap()
            }
        };

        // Legacy 5 routes preserved verbatim
        assert_eq!(
            call("GET", "/api/v1/livetv/channels", None).await.status(),
            StatusCode::OK
        );
        assert_eq!(
            call(
                "POST",
                "/api/v1/livetv/channels",
                Some(json!({"name":"CNN"}))
            )
            .await
            .status(),
            StatusCode::OK
        );
        assert_eq!(
            call(
                "POST",
                "/api/v1/livetv/import-m3u",
                Some(json!({"m3u":"#EXTM3U"}))
            )
            .await
            .status(),
            StatusCode::OK
        );
        assert_eq!(
            call("GET", "/api/v1/livetv/playlist.m3u", None)
                .await
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            call("GET", "/api/v1/livetv/epg.xml", None).await.status(),
            StatusCode::OK
        );

        // Unauthorized check on additive route
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/livetv/sources")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // All additive routes
        let checks: Vec<(&str, &str, Option<Value>, &str)> = vec![
            ("GET", "/api/v1/livetv/status", None, "status"),
            ("GET", "/api/v1/livetv/sources", None, "sources"),
            (
                "POST",
                "/api/v1/livetv/sources",
                Some(json!({"name":"p1"})),
                "upsert_source",
            ),
            (
                "PUT",
                "/api/v1/livetv/sources/src-1",
                Some(json!({"name":"p1"})),
                "upsert_source",
            ),
            (
                "DELETE",
                "/api/v1/livetv/sources/src-1",
                None,
                "delete_source",
            ),
            (
                "POST",
                "/api/v1/livetv/sources/src-1/sync",
                None,
                "sync_source",
            ),
            (
                "GET",
                "/api/v1/livetv/stream-profiles",
                None,
                "stream_profiles",
            ),
            (
                "POST",
                "/api/v1/livetv/stream-profiles",
                Some(json!({"name":"hd"})),
                "upsert_stream_profile",
            ),
            (
                "PUT",
                "/api/v1/livetv/stream-profiles/sp-1",
                Some(json!({"name":"hd"})),
                "upsert_stream_profile",
            ),
            (
                "DELETE",
                "/api/v1/livetv/stream-profiles/sp-1",
                None,
                "delete_stream_profile",
            ),
            (
                "GET",
                "/api/v1/livetv/groups?include_adult=true&include_hidden=false",
                None,
                "groups",
            ),
            (
                "POST",
                "/api/v1/livetv/groups",
                Some(json!({"name":"News"})),
                "upsert_group",
            ),
            (
                "PUT",
                "/api/v1/livetv/groups/g-1",
                Some(json!({"name":"News"})),
                "upsert_group",
            ),
            ("DELETE", "/api/v1/livetv/groups/g-1", None, "delete_group"),
            (
                "GET",
                "/api/v1/livetv/channels/page?limit=50&offset=10&search=espn",
                None,
                "channels_page",
            ),
            ("GET", "/api/v1/livetv/channels/ch-1", None, "get_channel"),
            (
                "PUT",
                "/api/v1/livetv/channels/ch-1",
                Some(json!({"name":"ESPN"})),
                "upsert_channel",
            ),
            (
                "DELETE",
                "/api/v1/livetv/channels/ch-1",
                None,
                "delete_channel",
            ),
            (
                "GET",
                "/api/v1/livetv/channels/ch-1/streams",
                None,
                "get_channel_streams",
            ),
            (
                "PUT",
                "/api/v1/livetv/channels/ch-1/streams",
                Some(json!({"streams":[]})),
                "set_channel_streams",
            ),
            (
                "POST",
                "/api/v1/livetv/channels/ch-1/failover",
                None,
                "failover",
            ),
            (
                "POST",
                "/api/v1/livetv/channels/ch-1/reconnect",
                None,
                "reconnect",
            ),
            (
                "GET",
                "/api/v1/livetv/streams?source_id=src-1&limit=25",
                None,
                "streams_page",
            ),
            ("GET", "/api/v1/livetv/profiles", None, "profiles"),
            (
                "POST",
                "/api/v1/livetv/profiles",
                Some(json!({"name":"Plex"})),
                "upsert_profile",
            ),
            (
                "PUT",
                "/api/v1/livetv/profiles/p-1",
                Some(json!({"name":"Plex"})),
                "upsert_profile",
            ),
            (
                "DELETE",
                "/api/v1/livetv/profiles/p-1",
                None,
                "delete_profile",
            ),
            (
                "PUT",
                "/api/v1/livetv/profiles/p-1/channels",
                Some(json!({"channels":[]})),
                "set_profile_items",
            ),
            ("GET", "/api/v1/livetv/rules", None, "rules"),
            (
                "POST",
                "/api/v1/livetv/rules",
                Some(json!({"name":"r1"})),
                "upsert_rule",
            ),
            (
                "PUT",
                "/api/v1/livetv/rules/r-1",
                Some(json!({"name":"r1"})),
                "upsert_rule",
            ),
            ("DELETE", "/api/v1/livetv/rules/r-1", None, "delete_rule"),
            (
                "POST",
                "/api/v1/livetv/rules/preview",
                None,
                "rules_preview",
            ),
            (
                "POST",
                "/api/v1/livetv/rules/apply",
                Some(json!({"plan_hash":"abc"})),
                "rules_apply",
            ),
            ("GET", "/api/v1/livetv/epg/sources", None, "epg_sources"),
            (
                "POST",
                "/api/v1/livetv/epg/sources",
                Some(json!({"name":"xmltv"})),
                "upsert_epg_source",
            ),
            (
                "PUT",
                "/api/v1/livetv/epg/sources/e-1",
                Some(json!({"name":"xmltv"})),
                "upsert_epg_source",
            ),
            (
                "DELETE",
                "/api/v1/livetv/epg/sources/e-1",
                None,
                "delete_epg_source",
            ),
            (
                "POST",
                "/api/v1/livetv/epg/sources/e-1/sync",
                None,
                "sync_epg_source",
            ),
            ("GET", "/api/v1/livetv/epg/guide?hours=6", None, "epg_guide"),
            ("GET", "/api/v1/livetv/epg/now?limit=20", None, "epg_now"),
            (
                "POST",
                "/api/v1/livetv/epg/auto-match/preview",
                None,
                "epg_automatch_preview",
            ),
            (
                "POST",
                "/api/v1/livetv/epg/auto-match/apply",
                Some(json!({"matches":[]})),
                "epg_automatch_apply",
            ),
            ("GET", "/api/v1/livetv/clients", None, "clients"),
            (
                "POST",
                "/api/v1/livetv/clients",
                Some(json!({"name":"TiviMate"})),
                "upsert_client",
            ),
            (
                "PUT",
                "/api/v1/livetv/clients/c-1",
                Some(json!({"name":"TiviMate"})),
                "upsert_client",
            ),
            (
                "DELETE",
                "/api/v1/livetv/clients/c-1",
                None,
                "delete_client",
            ),
            (
                "POST",
                "/api/v1/livetv/clients/c-1/rotate",
                None,
                "rotate_client",
            ),
            (
                "POST",
                "/api/v1/livetv/clients/c-1/revoke",
                None,
                "revoke_client",
            ),
            (
                "GET",
                "/api/v1/livetv/endpoints/preview?client_id=c-1",
                None,
                "endpoints_preview",
            ),
            ("GET", "/api/v1/livetv/sessions", None, "sessions"),
            (
                "POST",
                "/api/v1/livetv/sessions/s-1/kick",
                None,
                "kick_session",
            ),
            (
                "GET",
                "/api/v1/livetv/vod/mappings?limit=10",
                None,
                "vod_mappings",
            ),
            ("POST", "/api/v1/livetv/vod/sync", None, "vod_sync"),
        ];

        for (method, uri, body, expected_route) in checks {
            let resp = call(method, uri, body).await;
            assert_eq!(resp.status(), StatusCode::OK, "{method} {uri} failed");
            let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
                .await
                .unwrap();
            let v: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                v["route"].as_str(),
                Some(expected_route),
                "{method} {uri} returned unexpected payload: {v}"
            );
        }

        // Verify telemetry snapshot + SSE stream
        let tel_resp = call("GET", "/api/v1/livetv/telemetry", None).await;
        assert_eq!(tel_resp.status(), StatusCode::OK);
        let sse_resp = call("GET", "/api/v1/livetv/telemetry/stream", None).await;
        assert_eq!(sse_resp.status(), StatusCode::OK);
        assert!(
            sse_resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| ct.starts_with("text/event-stream")),
            "expected text/event-stream content-type"
        );
    }

    #[tokio::test]
    async fn pwa_manifest_serves_without_auth_with_security_headers_and_html_link() {
        struct UsersConfiguredControl;
        #[async_trait]
        impl ControlPlane for UsersConfiguredControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: "m".into(),
                    description: "d".into(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn seerr_auth_check(&self) -> Result<Value> {
                Ok(json!({ "users_total": 1, "setup_required": false }))
            }
            async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
                if token == "requester-session" {
                    Ok(json!({
                        "valid": true,
                        "user": {
                            "id": "u-req",
                            "username": "requester",
                            "role": "user",
                            "is_admin": false
                        }
                    }))
                } else {
                    Ok(json!({ "valid": false }))
                }
            }
        }

        let token_app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("secret-token")),
                    enable_ui: true,
                    ..Default::default()
                },
                control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        let users_app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: None,
                    enable_ui: true,
                    ..Default::default()
                },
                control: Arc::new(UsersConfiguredControl),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        let check_manifest_resp = |resp: Response| async move {
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(
                resp.headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok()),
                Some("application/manifest+json; charset=utf-8")
            );
            assert_eq!(
                resp.headers()
                    .get(header::X_CONTENT_TYPE_OPTIONS)
                    .and_then(|v| v.to_str().ok()),
                Some("nosniff")
            );
            assert_eq!(
                resp.headers()
                    .get(header::X_FRAME_OPTIONS)
                    .and_then(|v| v.to_str().ok()),
                Some("DENY")
            );
            assert_eq!(
                resp.headers()
                    .get(header::REFERRER_POLICY)
                    .and_then(|v| v.to_str().ok()),
                Some("no-referrer")
            );
            let csp = resp
                .headers()
                .get(header::CONTENT_SECURITY_POLICY)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert!(csp.contains("default-src 'self'"));
            assert!(csp.contains("manifest-src 'self'"));
            assert!(csp.contains("frame-ancestors 'none'"));

            let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
                .await
                .unwrap();
            let manifest: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(manifest["name"], "Monarr");
            assert_eq!(manifest["short_name"], "Monarr");
            assert_eq!(manifest["start_url"], "/requests");
            assert_eq!(manifest["scope"], "/");
            assert_eq!(manifest["display"], "standalone");
            assert_eq!(manifest["theme_color"], "#0f141e");
            assert_eq!(manifest["background_color"], "#0f141e");
            let icons = manifest["icons"].as_array().expect("manifest icons array");
            assert_eq!(icons.len(), 1);
            assert_eq!(icons[0]["src"], "/favicon.ico");
            assert_eq!(icons[0]["sizes"], "any");
            assert_eq!(icons[0]["type"], "image/svg+xml");
        };

        // 1. Unauthenticated request with configured auth_token succeeds.
        let r_token = token_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/manifest.webmanifest")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        check_manifest_resp(r_token).await;

        // 2. Unauthenticated request when DB users exist succeeds.
        let r_unauth = users_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/manifest.webmanifest")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        check_manifest_resp(r_unauth).await;

        // 3. Authenticated non-admin requester session succeeds.
        let r_requester = users_app
            .oneshot(
                Request::builder()
                    .uri("/manifest.webmanifest")
                    .header(header::COOKIE, "monarr_session=requester-session")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        check_manifest_resp(r_requester).await;

        // 4. GET / and GET /requests HTML shells include rel="manifest".
        for route in ["/", "/requests"] {
            let resp = token_app
                .clone()
                .oneshot(Request::builder().uri(route).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "route={route}");
            let csp = resp
                .headers()
                .get(header::CONTENT_SECURITY_POLICY)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert!(csp.contains("manifest-src 'self'"), "route={route}");
            let bytes = axum::body::to_bytes(resp.into_body(), 128 * 1024)
                .await
                .unwrap();
            let html = String::from_utf8(bytes.to_vec()).unwrap();
            assert!(
                html.contains(r#"<link rel="manifest" href="/manifest.webmanifest" />"#),
                "missing manifest link on {route}"
            );
        }
    }

    #[tokio::test]
    async fn b025_module_unavailable_503_excluded_from_5xx_telemetry_while_real_500_is_recorded() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct TelemetryRegressionControl {
            fail_internal: AtomicBool,
        }
        #[async_trait]
        impl ControlPlane for TelemetryRegressionControl {
            async fn require_module_enabled(&self, id: ModuleId) -> Result<()> {
                if id == ModuleId::LiveTv {
                    return Err(MonarrError::ModuleUnavailable(
                        "module disabled: livetv".into(),
                    ));
                }
                Ok(())
            }
            async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
                Ok(())
            }
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: "m".into(),
                    description: "d".into(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn guardian_audit(&self) -> Result<Value> {
                if self.fail_internal.load(Ordering::Relaxed) {
                    Err(MonarrError::Internal("simulated guardian panic".into()))
                } else {
                    Ok(json!({ "ok": true }))
                }
            }
        }

        let control = Arc::new(TelemetryRegressionControl {
            fail_internal: AtomicBool::new(true),
        });
        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("b025-secret")),
                    ..Default::default()
                },
                control,
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        // Disabled/unavailable module route returns 503 with x-monarr-module-unavailable
        // and must NOT count toward status_5xx, errors_5xx, or recent_http_errors.
        for path in ["/api/v1/livetv/channels", "/api/v1/storage/stats"] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(path)
                        .header(header::AUTHORIZATION, "Bearer b025-secret")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
            assert!(
                resp.headers().contains_key("x-monarr-module-unavailable"),
                "expected module unavailable header for {path}"
            );
        }

        let tel_before = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/web/telemetry")
                    .header(header::AUTHORIZATION, "Bearer b025-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(tel_before.status(), StatusCode::OK);
        let body_before: Value = serde_json::from_slice(
            &axum::body::to_bytes(tel_before.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body_before["http"]["status_5xx"], 0);
        assert_eq!(body_before["http"]["status_503_module_unavailable"], 2);
        assert!(body_before["recent_http_errors"]
            .as_array()
            .unwrap()
            .is_empty());
        let routes_before = body_before["routes"].as_array().unwrap();
        assert!(!routes_before.iter().any(|r| r["route"] == "other"));
        let storage_route = routes_before
            .iter()
            .find(|r| r["route"] == "GET /api/v1/storage/stats")
            .unwrap();
        assert_eq!(storage_route["errors_5xx"], 0);

        // A genuine unexpected 500 MUST still increment status_5xx, route errors_5xx,
        // and recent_http_errors.
        let err_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/guardian/audit")
                    .header(header::AUTHORIZATION, "Bearer b025-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(err_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);

        let tel_after = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/web/telemetry")
                    .header(header::AUTHORIZATION, "Bearer b025-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(tel_after.status(), StatusCode::OK);
        let body_after: Value = serde_json::from_slice(
            &axum::body::to_bytes(tel_after.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body_after["http"]["status_5xx"], 1);
        assert_eq!(body_after["http"]["status_503_module_unavailable"], 2);
        let recent = body_after["recent_http_errors"].as_array().unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0]["status"], 500);
        assert_eq!(recent[0]["path"], "/api/v1/guardian/audit");
        let guardian_route = body_after["routes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["route"] == "GET /api/v1/guardian/audit")
            .unwrap();
        assert_eq!(guardian_route["errors_5xx"], 1);
    }

    #[tokio::test]
    async fn b016_and_b005_plex_drift_and_sonarr_episode_routes_use_read_cache_and_invalidate() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CacheHitControl {
            drift_calls: AtomicUsize,
            episode_calls: AtomicUsize,
            episode_file_calls: AtomicUsize,
        }
        #[async_trait]
        impl ControlPlane for CacheHitControl {
            async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
                Ok(())
            }
            async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
                Ok(())
            }
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: "c".into(),
                    description: "d".into(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn plex_drift(&self) -> Result<Value> {
                let n = self.drift_calls.fetch_add(1, Ordering::Relaxed) + 1;
                Ok(json!({ "call": n, "counts": { "missing_in_plex": 0 } }))
            }
            async fn plex_sync(&self) -> Result<Value> {
                Ok(json!({ "synced": 1 }))
            }
            async fn sonarr_compat_episodes(
                &self,
                _series_id: Option<u64>,
                _episode_ids: Option<Vec<u64>>,
                _episode_file_id: Option<u64>,
                include_episode_file: bool,
            ) -> Result<Value> {
                let n = self.episode_calls.fetch_add(1, Ordering::Relaxed) + 1;
                Ok(json!([{ "id": 101, "call": n, "withFile": include_episode_file }]))
            }
            async fn sonarr_compat_episode_files(
                &self,
                _series_id: Option<u64>,
                _file_ids: Option<Vec<u64>>,
            ) -> Result<Value> {
                let n = self.episode_file_calls.fetch_add(1, Ordering::Relaxed) + 1;
                Ok(json!([{ "id": 999, "call": n }]))
            }
        }

        let control = Arc::new(CacheHitControl {
            drift_calls: AtomicUsize::new(0),
            episode_calls: AtomicUsize::new(0),
            episode_file_calls: AtomicUsize::new(0),
        });
        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("cache-secret")),
                    enable_sonarr_compat: true,
                    ..Default::default()
                },
                control: control.clone(),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        // Two consecutive /api/v1/plex/drift calls hit ControlPlane once.
        for _ in 0..2 {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/plex/drift")
                        .header(header::AUTHORIZATION, "Bearer cache-secret")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
        }
        assert_eq!(control.drift_calls.load(Ordering::Relaxed), 1);

        // Unfiltered Sonarr episode & episodefile routes stream directly without WebReadCache
        // (avoiding 150-220 MiB DOM + cache OOM pressure on 256 MiB containers).
        for path in [
            "/sonarr/api/v3/episode",
            "/sonarr/api/v3/episode",
            "/sonarr/api/v3/episode?includeEpisodeFile=true",
            "/sonarr/api/v3/episode?includeEpisodeFile=true",
            "/sonarr/api/v3/episodefile",
            "/sonarr/api/v3/episodefile",
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(path)
                        .header("X-Api-Key", "cache-secret")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
        }
        assert_eq!(control.episode_calls.load(Ordering::Relaxed), 4);
        assert_eq!(control.episode_file_calls.load(Ordering::Relaxed), 2);

        // POST /api/v1/plex/sync invalidates plex drift and library/arr compat caches.
        let sync_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/plex/sync")
                    .header(header::AUTHORIZATION, "Bearer cache-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sync_resp.status(), StatusCode::OK);

        let drift_after = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/drift")
                    .header(header::AUTHORIZATION, "Bearer cache-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(drift_after.status(), StatusCode::OK);
        assert_eq!(control.drift_calls.load(Ordering::Relaxed), 2);

        let ep_after = app
            .oneshot(
                Request::builder()
                    .uri("/sonarr/api/v3/episode")
                    .header("X-Api-Key", "cache-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ep_after.status(), StatusCode::OK);
        assert_eq!(control.episode_calls.load(Ordering::Relaxed), 5);
    }

    struct TransferObsTestControl {
        torrent_count: usize,
    }

    impl TransferObsTestControl {
        fn new(torrent_count: usize) -> Self {
            Self { torrent_count }
        }
    }

    #[async_trait]
    impl ControlPlane for TransferObsTestControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "status": "ok" }))
        }
        async fn list_modules(&self) -> Vec<monarr_core::ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(
            &self,
            id: ModuleId,
            enabled: bool,
        ) -> Result<monarr_core::ModuleDescriptor> {
            Ok(monarr_core::ModuleDescriptor {
                id,
                display_name: id.as_str().into(),
                description: String::new(),
                compiled: true,
                enabled,
                state: monarr_core::ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            let mut out = Vec::with_capacity(self.torrent_count);
            for i in 0..self.torrent_count {
                out.push(make_transfer(
                    &format!("{i:040x}"),
                    &format!("Torrent.{i:04}"),
                    Some("tv"),
                    &[],
                    if i % 3 == 0 { "downloading" } else { "seeding" },
                    Some("tracker.example"),
                ));
            }
            Ok(out)
        }
        async fn diagnose_transfer(&self, info_hash: &str) -> Result<Value> {
            Ok(json!({
                "info_hash": info_hash,
                "cause": "zero_peers",
                "summary": "Transfer has zero connected peers while attempting to download."
            }))
        }
    }

    fn parse_and_validate_openmetrics(body: &str) -> usize {
        let mut series_count = 0usize;
        let mut saw_help = std::collections::HashSet::new();
        let mut saw_type = std::collections::HashSet::new();
        let mut saw_eof = false;

        for raw_line in body.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            if line == "# EOF" {
                saw_eof = true;
                continue;
            }
            if let Some(rest) = line.strip_prefix("# HELP ") {
                let name = rest.split_whitespace().next().unwrap_or("");
                assert!(!name.is_empty(), "empty HELP metric name");
                saw_help.insert(name.to_string());
                continue;
            }
            if let Some(rest) = line.strip_prefix("# TYPE ") {
                let mut parts = rest.split_whitespace();
                let name = parts.next().unwrap_or("");
                let kind = parts.next().unwrap_or("");
                assert!(
                    matches!(kind, "gauge" | "counter"),
                    "invalid TYPE '{kind}' for {name}"
                );
                saw_type.insert(name.to_string());
                continue;
            }
            assert!(!line.starts_with('#'), "unexpected comment line: {line}");
            let mut parts = line.split_whitespace();
            let sample_id = parts.next().expect("metric sample name");
            let val_str = parts.next().expect("metric sample value");
            assert!(parts.next().is_none(), "unexpected trailing token: {line}");
            assert!(
                val_str.parse::<f64>().is_ok_and(|v| v.is_finite()),
                "non-finite metric value '{val_str}' in {line}"
            );
            let metric_name = sample_id.split('{').next().unwrap_or(sample_id);
            assert!(
                saw_help.contains(metric_name) && saw_type.contains(metric_name),
                "metric '{metric_name}' missing # HELP or # TYPE"
            );
            assert!(
                metric_name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':'),
                "invalid metric name '{metric_name}'"
            );
            assert!(
                !sample_id.contains("info_hash=") && !sample_id.contains("peer_ip="),
                "high-cardinality label leaked into OpenMetrics: {sample_id}"
            );
            series_count += 1;
        }
        assert!(saw_eof, "OpenMetrics output must end with # EOF");
        series_count
    }

    #[tokio::test]
    async fn api_transfer_diagnose_legacy_bt_gone_and_bounded_openmetrics() {
        let ctrl_small = Arc::new(TransferObsTestControl::new(5));
        let cfg = WebConfig {
            auth_token: Some(SecretString::new("metrics-secret")),
            ..Default::default()
        };
        let app_small = build_router(
            WebAppState {
                cfg: cfg.clone(),
                control: ctrl_small,
                mcp: None,
                events: EventBus::new(16),
            },
            None,
        );

        // 1. Legacy /api/v1/transfers/bt-* routes return 410 Gone with structured message (and 401 unauth).
        let unauth_gone = app_small
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/transfers/bt-telemetry")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth_gone.status(), StatusCode::UNAUTHORIZED);

        for (method, uri) in [
            ("GET", "/api/v1/transfers/bt-telemetry"),
            ("GET", "/api/v1/transfers/bt-telemetry/windows"),
            ("GET", "/api/v1/transfers/bt-diagnose"),
            ("POST", "/api/v1/transfers/bt-rl"),
            ("GET", "/api/v1/transfers/bt-dials"),
            ("POST", "/api/v1/transfers/bt-strict-mode"),
            ("GET", "/api/v1/transfers/bt-unknown-legacy"),
        ] {
            let resp = app_small
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header(header::AUTHORIZATION, "Bearer metrics-secret")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::GONE, "{method} {uri} must 410");
            let body: Value = serde_json::from_slice(
                &axum::body::to_bytes(resp.into_body(), 64 * 1024)
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(body["error"], transfer_ops::NATIVE_BT_GONE_MESSAGE);
        }

        // 2. GET /api/v1/transfers/{hash}/diagnose still works via ControlPlane::diagnose_transfer
        let tdiag_resp = app_small
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/transfers/0000000000000000000000000000000000000000/diagnose")
                    .header(header::AUTHORIZATION, "Bearer metrics-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(tdiag_resp.status(), StatusCode::OK);
        let tdiag_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(tdiag_resp.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(tdiag_body["cause"], "zero_peers");

        // 3. GET /api/v1/metrics requires auth
        let unauth = app_small
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // 4. GET /api/v1/metrics returns valid OpenMetrics & bounded series (zero monarr_bt_*)
        let m_small = app_small
            .oneshot(
                Request::builder()
                    .uri("/api/v1/metrics")
                    .header(header::AUTHORIZATION, "Bearer metrics-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(m_small.status(), StatusCode::OK);
        assert_eq!(
            m_small
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/plain; version=0.0.4; charset=utf-8")
        );
        let small_text = String::from_utf8(
            axum::body::to_bytes(m_small.into_body(), 1024 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(!small_text.contains("monarr_bt_"));
        let small_series = parse_and_validate_openmetrics(&small_text);
        assert!((10..=64).contains(&small_series), "series={small_series}");

        // Repeat with 1,000 torrents and verify exact same bounded series count!
        let ctrl_big = Arc::new(TransferObsTestControl::new(1000));
        let app_big = build_router(
            WebAppState {
                cfg,
                control: ctrl_big,
                mcp: None,
                events: EventBus::new(16),
            },
            None,
        );
        let m_big = app_big
            .oneshot(
                Request::builder()
                    .uri("/api/v1/metrics")
                    .header(header::AUTHORIZATION, "Bearer metrics-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(m_big.status(), StatusCode::OK);
        let big_text = String::from_utf8(
            axum::body::to_bytes(m_big.into_body(), 1024 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        let big_series = parse_and_validate_openmetrics(&big_text);
        assert_eq!(
            small_series, big_series,
            "OpenMetrics cardinality must remain invariant across 5 vs 1,000 torrents"
        );
        assert!(big_text.contains("monarr_transfers_count{state=\"downloading\"} 334"));
    }

    #[tokio::test]
    async fn discover_detail_enriches_library_status_and_validates_kind() {
        let ctrl = Arc::new(TestControl::with_cfg(MonarrConfig::default()));
        let now = chrono::Utc::now();
        ctrl.library.write().await.push(monarr_core::CatalogItem {
            id: "cat-fight-club".to_string(),
            kind: MediaKind::Movie,
            title: "Fight Club".to_string(),
            year: Some(1999),
            external_id: Some("tmdb:550".to_string()),
            monitored: true,
            quality_profile: "HD-1080p".to_string(),
            root_path: std::path::PathBuf::from("/movies/Fight Club (1999)"),
            status: "available".to_string(),
            metadata_json: json!({ "tmdb_id": 550 }),
            created_at: now,
            updated_at: now,
        });
        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("disc-secret")),
                    ..Default::default()
                },
                control: ctrl,
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/discover/movie/550")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let bad_kind = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/discover/invalid_kind/550")
                    .header(header::AUTHORIZATION, "Bearer disc-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_kind.status(), StatusCode::BAD_REQUEST);

        let ok = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/discover/movie/550")
                    .header(header::AUTHORIZATION, "Bearer disc-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&axum::body::to_bytes(ok.into_body(), 65536).await.unwrap())
                .unwrap();
        assert_eq!(body["tmdb_id"], 550);
        assert_eq!(body["title"], "Fight Club");
        assert_eq!(body["in_library"], true);
        assert_eq!(body["catalog_item_id"], "cat-fight-club");
        assert_eq!(body["availability_status"], "available");
        assert_eq!(body["imdb_id"], "tt0137523");
    }

    #[tokio::test]
    async fn mcp_audit_endpoint_enforces_auth_and_clamps_limit() {
        struct AuditControl {
            seen_limits: std::sync::Mutex<Vec<usize>>,
        }
        #[async_trait::async_trait]
        impl ControlPlane for AuditControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "status": "ok" }))
            }
            async fn list_modules(&self) -> Vec<monarr_core::ModuleDescriptor> {
                Vec::new()
            }
            async fn toggle_module(
                &self,
                id: ModuleId,
                _enabled: bool,
            ) -> Result<monarr_core::ModuleDescriptor> {
                Err(MonarrError::ModuleNotCompiled(id))
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn mcp_audit_list(&self, limit: usize) -> Result<Value> {
                self.seen_limits.lock().unwrap().push(limit);
                Ok(json!({
                    "items": [{
                        "id": 1,
                        "tool": "monarr_library_search",
                        "action": "search",
                        "dry_run": true,
                        "confirmed": false,
                        "outcome": "ok",
                        "detail": "limit checked"
                    }]
                }))
            }
        }

        let ctrl = Arc::new(AuditControl {
            seen_limits: std::sync::Mutex::new(Vec::new()),
        });
        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("audit-secret")),
                    ..Default::default()
                },
                control: ctrl.clone(),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/mcp/audit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let def_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/mcp/audit")
                    .header(header::AUTHORIZATION, "Bearer audit-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(def_resp.status(), StatusCode::OK);
        let def_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(def_resp.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(def_json["items"][0]["tool"], "monarr_library_search");

        let clamped_resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/mcp/audit?limit=999")
                    .header(header::AUTHORIZATION, "Bearer audit-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(clamped_resp.status(), StatusCode::OK);
        assert_eq!(*ctrl.seen_limits.lock().unwrap(), vec![50, 200]);
    }

    #[tokio::test]
    async fn indexer_post_patch_and_flaresolverr_policy_errors_map_cleanly() {
        struct IndexerPolicyMock;
        #[async_trait::async_trait]
        impl ControlPlane for IndexerPolicyMock {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "status": "ok" }))
            }
            async fn list_modules(&self) -> Vec<monarr_core::ModuleDescriptor> {
                Vec::new()
            }
            async fn toggle_module(
                &self,
                id: ModuleId,
                _enabled: bool,
            ) -> Result<monarr_core::ModuleDescriptor> {
                Err(MonarrError::ModuleNotCompiled(id))
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn upsert_native_indexer(&self, req: Value) -> Result<Value> {
                let kind = req.get("kind").and_then(Value::as_str).unwrap_or("");
                let fs = req
                    .get("flaresolverr_enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if fs && matches!(kind, "btn_json_rpc" | "ptp") {
                    return Err(MonarrError::Policy(
                        "FlareSolverr forbidden on BTN/PTP".into(),
                    ));
                }
                Ok(json!({ "ok": true, "indexer": req }))
            }
            async fn patch_runtime_indexer(&self, id: &str, patch: Value) -> Result<Value> {
                Ok(json!({ "id": id, "patched": patch }))
            }
        }

        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("idx-pol-secret")),
                    ..Default::default()
                },
                control: Arc::new(IndexerPolicyMock),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        let rejected = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/indexers")
                    .header(header::AUTHORIZATION, "Bearer idx-pol-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"preset_id":"ptp","kind":"ptp","url":"https://passthepopcorn.me","flaresolverr_enabled":true}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::FORBIDDEN);

        let ok_post = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/indexers")
                    .header(header::AUTHORIZATION, "Bearer idx-pol-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"name":"Generic","kind":"torznab","url":"https://example.org/api","seed_ratio":2.0,"seed_time_mins":1440,"flaresolverr_enabled":true,"credentials":{"api_key":"secret-1"}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_post.status(), StatusCode::OK);

        let ok_patch = app
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/v1/indexers/generic")
                    .header(header::AUTHORIZATION, "Bearer idx-pol-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"burst":8,"seed_ratio":3.0,"flaresolverr_enabled":false}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_patch.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn w3c_crossseed_requester_rbac_returns_403_and_no_auth_with_users_fails_closed_401() {
        struct CrossSeedRbacControl {
            has_webhook_secret: bool,
        }
        #[async_trait]
        impl ControlPlane for CrossSeedRbacControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: id.as_str().into(),
                    description: String::new(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                if self.has_webhook_secret {
                    Ok(json!({ "crossseed": { "webhook_secret": "[REDACTED]" } }))
                } else {
                    Ok(json!({ "crossseed": { "webhook_secret": null } }))
                }
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn seerr_auth_check(&self) -> Result<Value> {
                Ok(json!({ "users_total": 2, "setup_required": false }))
            }
            async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
                match token {
                    "req-sess" => Ok(json!({
                        "valid": true,
                        "user": { "id": "u-req", "username": "alice", "role": "requester", "is_admin": false }
                    })),
                    "adm-sess" => Ok(json!({
                        "valid": true,
                        "user": { "id": "u-adm", "username": "admin", "role": "admin", "is_admin": true }
                    })),
                    _ => Ok(json!({ "valid": false })),
                }
            }
            async fn list_requests(&self) -> Result<Value> {
                Ok(json!([]))
            }
            async fn crossseed_webhook(&self, payload: Value) -> Result<Value> {
                if payload.get("_auth_token").and_then(Value::as_str) == Some("wrong-secret") {
                    return Err(MonarrError::Policy("unauthorized webhook secret".into()));
                }
                Ok(json!({ "webhook_ok": true, "payload": payload }))
            }
            async fn crossseed_announce(&self, payload: Value) -> Result<Value> {
                if payload.get("_auth_token").and_then(Value::as_str) == Some("wrong-secret") {
                    return Err(MonarrError::Policy("unauthorized webhook secret".into()));
                }
                Ok(json!({ "announce_ok": true, "payload": payload }))
            }
        }

        // 1. Configured auth_token, no webhook_secret: requester session must get 403 (never 200).
        let app_tok = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("adm-tok")),
                    ..Default::default()
                },
                control: Arc::new(CrossSeedRbacControl {
                    has_webhook_secret: false,
                }),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );
        for uri in ["/api/v1/crossseed/webhook", "/api/v1/crossseed/announce"] {
            let req_resp = app_tok
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header(header::COOKIE, "monarr_session=req-sess")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(r#"{"name":"Release.Test"}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                req_resp.status(),
                StatusCode::FORBIDDEN,
                "requester session must be 403 on {uri}"
            );

            let adm_resp = app_tok
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header(header::COOKIE, "monarr_session=adm-sess")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(r#"{"name":"Release.Test"}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                adm_resp.status(),
                StatusCode::OK,
                "admin session should be 200 on {uri}"
            );
        }

        // Requester session still works on portal routes (/api/v1/requests).
        let portal_ok = app_tok
            .oneshot(
                Request::builder()
                    .uri("/api/v1/requests")
                    .header(header::COOKIE, "monarr_session=req-sess")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(portal_ok.status(), StatusCode::OK);

        // 2. No auth_token, no webhook_secret, DB users exist: unauthenticated -> 401, requester -> 403, admin -> 200.
        let app_users_no_tok = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: None,
                    ..Default::default()
                },
                control: Arc::new(CrossSeedRbacControl {
                    has_webhook_secret: false,
                }),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );
        for uri in ["/api/v1/crossseed/webhook", "/api/v1/crossseed/announce"] {
            let unauth = app_users_no_tok
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(r#"{"name":"Release.Test"}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                unauth.status(),
                StatusCode::UNAUTHORIZED,
                "unauthenticated must fail closed 401 when DB users exist on {uri}"
            );

            let req_resp = app_users_no_tok
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header(header::COOKIE, "monarr_session=req-sess")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(r#"{"name":"Release.Test"}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(req_resp.status(), StatusCode::FORBIDDEN);

            let adm_resp = app_users_no_tok
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header(header::COOKIE, "monarr_session=adm-sess")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(r#"{"name":"Release.Test"}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(adm_resp.status(), StatusCode::OK);
        }

        // 3. Webhook secret configured: requester without secret -> 403, requester with valid secret -> 200.
        let app_wh = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("adm-tok")),
                    ..Default::default()
                },
                control: Arc::new(CrossSeedRbacControl {
                    has_webhook_secret: true,
                }),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );
        let req_no_sec = app_wh
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/crossseed/webhook")
                    .header(header::COOKIE, "monarr_session=req-sess")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"name":"Release.Test"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(req_no_sec.status(), StatusCode::FORBIDDEN);

        let req_with_sec = app_wh
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/crossseed/webhook?apikey=wh-secret-ok")
                    .header(header::COOKIE, "monarr_session=req-sess")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"name":"Release.Test"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(req_with_sec.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn w3c_auth_ip_rate_limit_blocks_plex_pin_without_xff_and_handles_trusted_hops() {
        struct PinControl;
        #[async_trait]
        impl ControlPlane for PinControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: id.as_str().into(),
                    description: String::new(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn plex_auth_pin_create(&self) -> Result<Value> {
                Ok(json!({ "id": 42, "code": "ABCD" }))
            }
        }

        // 1. /auth/plex/pin x25 with NO XFF and NO ConnectInfo -> sentinel 0.0.0.0 locks at 429.
        let app_no_ci = build_router(
            WebAppState {
                cfg: WebConfig::default(),
                control: Arc::new(PinControl),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );
        let mut saw_429 = false;
        for _ in 0..25 {
            let resp = app_no_ci
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/v1/auth/plex/pin")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            if resp.status() == StatusCode::TOO_MANY_REQUESTS {
                saw_429 = true;
                break;
            }
            assert_eq!(resp.status(), StatusCode::OK);
        }
        assert!(
            saw_429,
            "/api/v1/auth/plex/pin x25 without XFF must trigger 429"
        );

        // 2. trusted_proxy_hops=0 ignores rotating spoofed X-Forwarded-For headers.
        let app_hops0 = build_router(
            WebAppState {
                cfg: WebConfig {
                    trusted_proxy_hops: 0,
                    ..Default::default()
                },
                control: Arc::new(PinControl),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );
        let peer_addr: SocketAddr = "203.0.113.55:4444".parse().unwrap();
        let mut spoof_429 = false;
        for idx in 0..15 {
            let mut req = Request::builder()
                .method("POST")
                .uri("/api/v1/auth/plex/pin")
                .header("x-forwarded-for", format!("198.51.100.{}", idx + 1))
                .body(Body::empty())
                .unwrap();
            req.extensions_mut().insert(ConnectInfo(peer_addr));
            let resp = app_hops0.clone().oneshot(req).await.unwrap();
            if resp.status() == StatusCode::TOO_MANY_REQUESTS {
                spoof_429 = true;
                break;
            }
        }
        assert!(
            spoof_429,
            "spoofed XFF rotation with trusted_proxy_hops=0 must still trigger 429"
        );

        // 3. trusted_proxy_hops=1 on loopback parses right-to-left XFF (ignoring client-prepended left hops).
        let app_hops1 = build_router(
            WebAppState {
                cfg: WebConfig {
                    trusted_proxy_hops: 1,
                    auth_token: Some(SecretString::new("tok")),
                    auth_max_failures: 3,
                    auth_ban_secs: 60,
                    ..Default::default()
                },
                control: Arc::new(PinControl),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );
        let loopback: SocketAddr = "127.0.0.1:41000".parse().unwrap();
        for idx in 0..10 {
            let mut req = Request::builder()
                .method("POST")
                .uri("/api/v1/auth/plex/pin")
                .header(
                    "x-forwarded-for",
                    format!("10.0.0.{}, 198.51.100.10", idx + 1),
                )
                .body(Body::empty())
                .unwrap();
            req.extensions_mut().insert(ConnectInfo(loopback));
            let resp = app_hops1.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
        }
        let mut locked_xff = Request::builder()
            .method("POST")
            .uri("/api/v1/auth/plex/pin")
            .header("x-forwarded-for", "9.9.9.9, 198.51.100.10")
            .body(Body::empty())
            .unwrap();
        locked_xff.extensions_mut().insert(ConnectInfo(loopback));
        let locked_resp = app_hops1.clone().oneshot(locked_xff).await.unwrap();
        assert_eq!(locked_resp.status(), StatusCode::TOO_MANY_REQUESTS);

        // Distinct rightmost client IP behind trusted loopback proxy is not locked out.
        let mut other_xff = Request::builder()
            .method("POST")
            .uri("/api/v1/auth/plex/pin")
            .header("x-forwarded-for", "198.51.100.11")
            .body(Body::empty())
            .unwrap();
        other_xff.extensions_mut().insert(ConnectInfo(loopback));
        assert_eq!(
            app_hops1.clone().oneshot(other_xff).await.unwrap().status(),
            StatusCode::OK
        );

        // Non-loopback peer ignores XFF even when trusted_proxy_hops=1.
        let non_loopback: SocketAddr = "203.0.113.88:5555".parse().unwrap();
        let mut non_lb_429 = false;
        for idx in 0..15 {
            let mut req = Request::builder()
                .method("POST")
                .uri("/api/v1/auth/plex/pin")
                .header("x-forwarded-for", format!("198.51.100.{}", idx + 50))
                .body(Body::empty())
                .unwrap();
            req.extensions_mut().insert(ConnectInfo(non_loopback));
            if app_hops1.clone().oneshot(req).await.unwrap().status()
                == StatusCode::TOO_MANY_REQUESTS
            {
                non_lb_429 = true;
                break;
            }
        }
        assert!(non_lb_429, "non-loopback ConnectInfo must never trust XFF");

        // AuthRateLimiter in local_lan_auth_middleware also respects right-to-left XFF on trusted loopback.
        for idx in 0..3 {
            let mut bad_auth = Request::builder()
                .uri("/api/v1/status")
                .header(
                    "x-forwarded-for",
                    format!("1.2.3.{}, 198.51.100.77", idx + 1),
                )
                .header(header::AUTHORIZATION, "Bearer wrong")
                .body(Body::empty())
                .unwrap();
            bad_auth.extensions_mut().insert(ConnectInfo(loopback));
            assert_eq!(
                app_hops1.clone().oneshot(bad_auth).await.unwrap().status(),
                StatusCode::UNAUTHORIZED
            );
        }
        let mut banned_client = Request::builder()
            .uri("/api/v1/status")
            .header("x-forwarded-for", "8.8.8.8, 198.51.100.77")
            .header(header::AUTHORIZATION, "Bearer tok")
            .body(Body::empty())
            .unwrap();
        banned_client.extensions_mut().insert(ConnectInfo(loopback));
        assert_eq!(
            app_hops1
                .clone()
                .oneshot(banned_client)
                .await
                .unwrap()
                .status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        let mut clean_client = Request::builder()
            .uri("/api/v1/status")
            .header("x-forwarded-for", "198.51.100.78")
            .header(header::AUTHORIZATION, "Bearer tok")
            .body(Body::empty())
            .unwrap();
        clean_client.extensions_mut().insert(ConnectInfo(loopback));
        assert_eq!(
            app_hops1.oneshot(clean_client).await.unwrap().status(),
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn w3c_torznab_fails_closed_without_keys_unless_explicit_opt_out_or_direct_loopback_zero_users(
    ) {
        struct TorznabControl {
            users_total: u64,
        }
        #[async_trait]
        impl ControlPlane for TorznabControl {
            async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
                Ok(())
            }
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: id.as_str().into(),
                    description: String::new(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn seerr_auth_check(&self) -> Result<Value> {
                Ok(json!({
                    "users_total": self.users_total,
                    "setup_required": self.users_total == 0
                }))
            }
            async fn torznab_proxy_request(
                &self,
                _indexer_id: Option<&str>,
                _params: std::collections::BTreeMap<String, String>,
            ) -> Result<Value> {
                Ok(json!({
                    "status_code": 200,
                    "content_type": "application/xml; charset=utf-8",
                    "body": "<rss/>"
                }))
            }
        }

        let app_zero_users = build_router(
            WebAppState {
                cfg: WebConfig {
                    enable_torznab_proxy: true,
                    torznab_api_key: None,
                    auth_token: None,
                    ..Default::default()
                },
                control: Arc::new(TorznabControl { users_total: 0 }),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        // Missing ConnectInfo -> fail closed 401.
        let no_ci = app_zero_users
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/torznab/all/api?t=caps")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(no_ci.status(), StatusCode::UNAUTHORIZED);

        // Non-loopback ConnectInfo -> fail closed 401.
        let mut remote_req = Request::builder()
            .uri("/torznab/all/api?t=caps")
            .body(Body::empty())
            .unwrap();
        remote_req
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 10], 5555))));
        assert_eq!(
            app_zero_users
                .clone()
                .oneshot(remote_req)
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );

        // Proxied loopback ConnectInfo -> fail closed 401.
        let mut proxied_lb = Request::builder()
            .uri("/torznab/all/api?t=caps")
            .header("x-forwarded-for", "198.51.100.2")
            .body(Body::empty())
            .unwrap();
        proxied_lb
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5555))));
        assert_eq!(
            app_zero_users
                .clone()
                .oneshot(proxied_lb)
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );

        // Direct non-proxied loopback with zero DB users -> 200 OK.
        let mut direct_lb = Request::builder()
            .uri("/torznab/all/api?t=caps")
            .body(Body::empty())
            .unwrap();
        direct_lb
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5555))));
        assert_eq!(
            app_zero_users.oneshot(direct_lb).await.unwrap().status(),
            StatusCode::OK
        );

        // Direct non-proxied loopback with DB users present -> fail closed 401.
        let app_with_users = build_router(
            WebAppState {
                cfg: WebConfig {
                    enable_torznab_proxy: true,
                    torznab_api_key: None,
                    auth_token: None,
                    ..Default::default()
                },
                control: Arc::new(TorznabControl { users_total: 1 }),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );
        let mut direct_lb_users = Request::builder()
            .uri("/torznab/all/api?t=caps")
            .body(Body::empty())
            .unwrap();
        direct_lb_users
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5555))));
        assert_eq!(
            app_with_users
                .oneshot(direct_lb_users)
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );

        // Explicit allow_unauthenticated_non_loopback=true permits unauthenticated access.
        let app_opt_out = build_router(
            WebAppState {
                cfg: WebConfig {
                    enable_torznab_proxy: true,
                    torznab_api_key: None,
                    auth_token: None,
                    allow_unauthenticated_non_loopback: true,
                    ..Default::default()
                },
                control: Arc::new(TorznabControl { users_total: 1 }),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );
        assert_eq!(
            app_opt_out
                .oneshot(
                    Request::builder()
                        .uri("/torznab/all/api?t=caps")
                        .body(Body::empty())
                        .unwrap()
                )
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn w3c_sidecar_proxy_blocks_302_redirect_and_rejects_metadata_urls() {
        use axum::routing::{any, get};

        let trap_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let trap_hits_srv = Arc::clone(&trap_hits);
        let trap_app = Router::new().route(
            "/{*rest}",
            any(move || {
                let hits = Arc::clone(&trap_hits_srv);
                async move {
                    hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    (StatusCode::OK, Json(json!({ "secret": "imds-leaked" })))
                }
            }),
        );
        let trap_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let trap_addr = trap_listener.local_addr().unwrap();
        let trap_handle = tokio::spawn(async move {
            let _ = axum::serve(trap_listener, trap_app).await;
        });

        let redirect_app = Router::new().route(
            "/{*rest}",
            any(move || async move {
                (
                    StatusCode::FOUND,
                    [(
                        header::LOCATION,
                        format!("http://{trap_addr}/latest/meta-data"),
                    )],
                    "",
                )
            }),
        );
        let redir_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redir_addr = redir_listener.local_addr().unwrap();
        let redir_handle = tokio::spawn(async move {
            let _ = axum::serve(redir_listener, redirect_app).await;
        });

        let imds_redir_app = Router::new().route(
            "/health",
            get(|| async {
                (
                    StatusCode::FOUND,
                    [(
                        header::LOCATION,
                        "http://169.254.169.254/latest/meta-data/iam/security-credentials/",
                    )],
                    "",
                )
            }),
        );
        let imds_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let imds_addr = imds_listener.local_addr().unwrap();
        let imds_handle = tokio::spawn(async move {
            let _ = axum::serve(imds_listener, imds_redir_app).await;
        });

        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("sidecar-tok")),
                    assistant_url: Some(format!("http://{imds_addr}")),
                    tv_gateway_url: Some(format!("http://{redir_addr}")),
                    ..Default::default()
                },
                control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        let status_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/assistant/status")
                    .header(header::AUTHORIZATION, "Bearer sidecar-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(status_resp.status(), StatusCode::OK);
        let status_bytes = axum::body::to_bytes(status_resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let status_json: Value = serde_json::from_slice(&status_bytes).unwrap();
        assert_eq!(status_json["assistant_ok"], false);
        assert_eq!(status_json["tv_alerts_ok"], false);
        assert_eq!(
            trap_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "sidecar proxy must NEVER follow 302 redirect"
        );

        let alert_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/tv-alerts")
                    .header(header::AUTHORIZATION, "Bearer sidecar-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"title":"Test"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(alert_resp.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            trap_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "POST sidecar proxy must NEVER follow 302 redirect"
        );

        // Extended metadata / link-local / port-0 targets blocked by validate_outbound_service_url.
        for bad_url in [
            "http://100.100.100.200/latest/meta-data",
            "http://[fe80::1]:8788/",
            "http://[fd00:ec2::254]/",
            "http://127.0.0.1:0/",
        ] {
            let r = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("PATCH")
                        .uri("/api/v1/config")
                        .header(header::AUTHORIZATION, "Bearer sidecar-tok")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({ "web": { "assistant_url": bad_url } }).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{bad_url}");
        }

        trap_handle.abort();
        redir_handle.abort();
        imds_handle.abort();
    }

    #[tokio::test]
    async fn w3c_mcp_body_limit_24mib_and_cap1_capability_token_auth() {
        struct CapMockBridge {
            static_tok: Option<SecretString>,
        }
        #[async_trait]
        impl monarr_kernel::McpHttpBridge for CapMockBridge {
            fn auth_token(&self) -> Option<&SecretString> {
                self.static_tok.as_ref()
            }
            async fn handle_jsonrpc_bytes(&self, body: &[u8]) -> Option<Value> {
                let req: Value = serde_json::from_slice(body).ok()?;
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": req.get("id").cloned().unwrap_or(Value::Null),
                    "result": { "cap_auth": false, "bytes": body.len() }
                }))
            }
            async fn authorize_http_token(
                &self,
                token: &str,
            ) -> std::result::Result<
                Option<monarr_kernel::McpHttpAuthContext>,
                monarr_kernel::McpHttpAuthError,
            > {
                match token {
                    "cap1.denied" => Err(monarr_kernel::McpHttpAuthError::ScopeDenied(
                        "missing mcp:write scope".into(),
                    )),
                    "cap1.invalid" => Err(monarr_kernel::McpHttpAuthError::Unauthorized(
                        "expired capability token".into(),
                    )),
                    "cap1.valid" => Ok(Some(monarr_kernel::McpHttpAuthContext::new(
                        "cap1-policy-ctx",
                    ))),
                    _ => Ok(None),
                }
            }
            async fn handle_jsonrpc_bytes_with_auth(
                &self,
                body: &[u8],
                auth: Option<monarr_kernel::McpHttpAuthContext>,
            ) -> Option<Value> {
                let req: Value = serde_json::from_slice(body).ok()?;
                let cap_ok = auth.as_ref().and_then(|c| c.downcast_ref::<&'static str>())
                    == Some(&"cap1-policy-ctx");
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": req.get("id").cloned().unwrap_or(Value::Null),
                    "result": { "cap_auth": cap_ok, "bytes": body.len() }
                }))
            }
        }

        let control: Arc<dyn ControlPlane> =
            Arc::new(TestControl::with_cfg(MonarrConfig::default()));
        let bridge: Arc<dyn monarr_kernel::McpHttpBridge> = Arc::new(CapMockBridge {
            static_tok: Some(SecretString::new("mcp-static")),
        });
        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("web-static")),
                    enable_mcp_http: true,
                    ..Default::default()
                },
                control: Arc::clone(&control),
                mcp: Some(bridge),
                events: EventBus::default(),
            },
            None,
        );

        // 1. 3 MiB JSON payload passes Axum DefaultBodyLimit (> 2 MiB default, <= 24 MiB).
        let pad_3mib = "a".repeat(3 * 1024 * 1024);
        let body_3mib = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"ping","params":{{"pad":"{pad_3mib}"}}}}"#
        );
        let ok_3mib = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(header::AUTHORIZATION, "Bearer mcp-static")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body_3mib))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_3mib.status(), StatusCode::OK);

        // 2. 25 MiB payload returns 413 Payload Too Large.
        let body_25mib = vec![b' '; 25 * 1024 * 1024];
        let err_25mib = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(header::AUTHORIZATION, "Bearer mcp-static")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body_25mib))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(err_25mib.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // 3. cap1.* capability token hooks: ScopeDenied -> 403, Unauthorized -> 401, Ok(ctx) -> 200.
        let cap_denied = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(header::AUTHORIZATION, "Bearer cap1.denied")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cap_denied.status(), StatusCode::FORBIDDEN);

        let cap_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(header::AUTHORIZATION, "Bearer cap1.invalid")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cap_unauth.status(), StatusCode::UNAUTHORIZED);

        let cap_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(header::AUTHORIZATION, "Bearer cap1.valid")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"jsonrpc":"2.0","id":4,"method":"ping"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cap_ok.status(), StatusCode::OK);
        let cap_bytes = axum::body::to_bytes(cap_ok.into_body(), 64 * 1024)
            .await
            .unwrap();
        let cap_json: Value = serde_json::from_slice(&cap_bytes).unwrap();
        assert_eq!(cap_json["result"]["cap_auth"], true);

        // Even when static web/mcp auth_tokens are None, Bearer cap1.* still routes through authorize_http_token.
        let app_no_static = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: None,
                    enable_mcp_http: true,
                    ..Default::default()
                },
                control,
                mcp: Some(Arc::new(CapMockBridge { static_tok: None })),
                events: EventBus::default(),
            },
            None,
        );
        let cap_no_static_denied = app_no_static
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(header::AUTHORIZATION, "Bearer cap1.denied")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"jsonrpc":"2.0","id":5,"method":"ping"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cap_no_static_denied.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn w3c_security_headers_enforce_coop_corp_and_validated_host_connect_src() {
        let control: Arc<dyn ControlPlane> =
            Arc::new(TestControl::with_cfg(MonarrConfig::default()));
        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("hdr-tok")),
                    allowed_hosts: vec!["monarr.home.arpa".to_string()],
                    ..Default::default()
                },
                control,
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        // 1. Valid domain Host -> COOP, CORP, connect-src scoped to ws/wss://{host}, style-src preserved.
        let ok_dom = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .header(header::HOST, "monarr.home.arpa:8787")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_dom.status(), StatusCode::OK);
        assert_eq!(
            ok_dom
                .headers()
                .get("cross-origin-opener-policy")
                .and_then(|v| v.to_str().ok()),
            Some("same-origin")
        );
        assert_eq!(
            ok_dom
                .headers()
                .get("cross-origin-resource-policy")
                .and_then(|v| v.to_str().ok()),
            Some("same-origin")
        );
        let csp_dom = ok_dom
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .and_then(|v| v.to_str().ok())
            .unwrap();
        assert!(csp_dom.contains("style-src 'self' 'unsafe-inline'"));
        assert!(csp_dom.contains(
            "connect-src 'self' ws://monarr.home.arpa:8787 wss://monarr.home.arpa:8787;"
        ));
        assert!(!csp_dom.contains("ws: wss:"));

        // 2. Valid IPv6 Host -> scoped ws/wss://[::1]:8787.
        let ok_v6 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .header(header::HOST, "[::1]:8787")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_v6.status(), StatusCode::OK);
        let csp_v6 = ok_v6
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .and_then(|v| v.to_str().ok())
            .unwrap();
        assert!(csp_v6.contains("connect-src 'self' ws://[::1]:8787 wss://[::1]:8787;"));

        // 3. Missing Host -> falls back to connect-src 'self'.
        let no_host = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(no_host.status(), StatusCode::OK);
        let csp_none = no_host
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .and_then(|v| v.to_str().ok())
            .unwrap();
        assert!(csp_none.contains("connect-src 'self';"));

        // 4. Disallowed / hostile Host returning 403 -> falls back to connect-src 'self' (no reflection).
        for bad_host in ["evil.attacker.com:8787", "evil.com;script-src"] {
            let bad = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/healthz")
                        .header(header::HOST, bad_host)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(bad.status(), StatusCode::FORBIDDEN);
            let csp_bad = bad
                .headers()
                .get(header::CONTENT_SECURITY_POLICY)
                .and_then(|v| v.to_str().ok())
                .unwrap();
            assert!(
                csp_bad.contains("connect-src 'self';"),
                "403 Host '{bad_host}' must fall back to connect-src 'self'; got: {csp_bad}"
            );
            assert!(!csp_bad.contains("evil."));
        }
    }

    #[tokio::test]
    async fn w2b_portal_assets_manager_rbac_and_shared_request_pii_redaction() {
        struct PortalRbacControl;
        #[async_trait]
        impl ControlPlane for PortalRbacControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: id.as_str().into(),
                    description: String::new(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn seerr_auth_check(&self) -> Result<Value> {
                Ok(json!({ "users_total": 3, "setup_required": false }))
            }
            async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
                match token {
                    "req-sess" => Ok(json!({
                        "valid": true,
                        "user": { "id": "u-alice", "username": "alice", "role": "requester" }
                    })),
                    "mgr-sess" => Ok(json!({
                        "valid": true,
                        "user": { "id": "u-mgr", "username": "morgan", "role": "manager" }
                    })),
                    "adm-sess" => Ok(json!({
                        "valid": true,
                        "user": { "id": "u-adm", "username": "admin", "role": "admin" }
                    })),
                    _ => Ok(json!({ "valid": false })),
                }
            }
            async fn list_requests(&self) -> Result<Value> {
                Ok(json!({
                    "requests": [
                        {
                            "id": "r-own",
                            "title": "Dune",
                            "status": "pending",
                            "user_id": "u-alice",
                            "email": "alice@example.com",
                            "requested_by": "alice"
                        },
                        {
                            "id": "r-other",
                            "title": "Arrival",
                            "status": "approved",
                            "user_id": "u-bob",
                            "requested_by_user_id": "u-bob",
                            "email": "bob@example.com",
                            "user_email": "bob@example.com",
                            "requested_by_email": "bob@example.com",
                            "requested_by": "bob@example.com",
                            "user": { "id": "u-bob", "email": "bob@example.com", "username": "bob" }
                        }
                    ]
                }))
            }
            async fn approve_request(&self, id: &str) -> Result<Value> {
                Ok(json!({ "id": id, "status": "approved" }))
            }
            async fn decline_request(&self, id: &str) -> Result<Value> {
                Ok(json!({ "id": id, "status": "declined" }))
            }
            async fn seerr_list_users(&self) -> Result<Value> {
                Ok(json!({ "users": [] }))
            }
        }

        let app = build_router(
            WebAppState {
                cfg: WebConfig::default(),
                control: Arc::new(PortalRbacControl),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        // 1. Authenticated requester gets 200 (not 403) on /assets/*, /favicon.ico, /manifest.webmanifest.
        for path in [
            "/assets/monarr-ui.css",
            "/assets/monarr-ui.js",
            "/favicon.ico",
            "/manifest.webmanifest",
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(path)
                        .header(header::COOKIE, "monarr_session=req-sess")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::OK,
                "requester cookie must be allowed on {path}"
            );
        }

        // 2. Manager session passes session_rbac_middleware for approve/decline but stays blocked from admin-only /api/v1/users.
        let mgr_approve = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/request/r-other/approve")
                    .header(header::COOKIE, "monarr_session=mgr-sess")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mgr_approve.status(), StatusCode::OK);

        let mgr_decline = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/requests/r-other/decline")
                    .header(header::COOKIE, "monarr_session=mgr-sess")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mgr_decline.status(), StatusCode::OK);

        let mgr_users = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/users")
                    .header(header::COOKIE, "monarr_session=mgr-sess")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mgr_users.status(), StatusCode::FORBIDDEN);

        let req_approve = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/request/r-other/approve")
                    .header(header::COOKIE, "monarr_session=req-sess")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(req_approve.status(), StatusCode::FORBIDDEN);

        // 3. Q10: Shared feed keeps titles/status for requester while redacting other users' emails & internal IDs.
        for list_path in ["/api/v1/request", "/api/v1/requests"] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(list_path)
                        .header(header::COOKIE, "monarr_session=req-sess")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let body: Value = serde_json::from_slice(
                &axum::body::to_bytes(resp.into_body(), 64 * 1024)
                    .await
                    .unwrap(),
            )
            .unwrap();
            let reqs = body["requests"].as_array().unwrap();
            assert_eq!(reqs.len(), 2);
            // Own entry preserved
            assert_eq!(reqs[0]["title"], "Dune");
            assert_eq!(reqs[0]["user_id"], "u-alice");
            assert_eq!(reqs[0]["email"], "alice@example.com");
            // Other user's entry keeps title/status, strips email & internal IDs
            assert_eq!(reqs[1]["title"], "Arrival");
            assert_eq!(reqs[1]["status"], "approved");
            assert!(reqs[1].get("user_id").is_none());
            assert!(reqs[1].get("requested_by_user_id").is_none());
            assert!(reqs[1].get("email").is_none());
            assert!(reqs[1].get("user_email").is_none());
            assert!(reqs[1].get("requested_by_email").is_none());
            assert_eq!(reqs[1]["requested_by"], "member");
            assert!(reqs[1]["user"].get("id").is_none());
            assert!(reqs[1]["user"].get("email").is_none());
            assert!(!reqs[1].to_string().contains("bob@example.com"));
            assert!(!reqs[1].to_string().contains("u-bob"));
        }

        // Manager & Admin still see full unredacted fields.
        for sess in ["mgr-sess", "adm-sess"] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/request")
                        .header(header::COOKIE, format!("monarr_session={sess}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let body: Value = serde_json::from_slice(
                &axum::body::to_bytes(resp.into_body(), 64 * 1024)
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(body["requests"][1]["user_id"], "u-bob");
            assert_eq!(body["requests"][1]["email"], "bob@example.com");
        }
    }

    #[tokio::test]
    async fn w2b_fail_closed_db_auth_and_delete_request() {
        struct DbErrorControl {
            auth_check_fails: AtomicBool,
            list_requests_fails: AtomicBool,
            delete_calls: AtomicU64,
        }
        #[async_trait]
        impl ControlPlane for DbErrorControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: id.as_str().into(),
                    description: String::new(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn seerr_auth_check(&self) -> Result<Value> {
                if self.auth_check_fails.load(Ordering::SeqCst) {
                    Err(MonarrError::Database("sqlite locked".into()))
                } else {
                    Ok(json!({ "users_total": 1, "setup_required": false }))
                }
            }
            async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
                if token == "req-sess" {
                    Ok(json!({
                        "valid": true,
                        "user": { "id": "u-alice", "username": "alice", "role": "requester" }
                    }))
                } else {
                    Ok(json!({ "valid": false }))
                }
            }
            async fn list_requests(&self) -> Result<Value> {
                if self.list_requests_fails.load(Ordering::SeqCst) {
                    Err(MonarrError::Database("requests query failed".into()))
                } else {
                    Ok(json!({ "requests": [] }))
                }
            }
            async fn delete_request(&self, id: &str) -> Result<Value> {
                self.delete_calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "deleted": id }))
            }
        }

        let ctrl = Arc::new(DbErrorControl {
            auth_check_fails: AtomicBool::new(true),
            list_requests_fails: AtomicBool::new(true),
            delete_calls: AtomicU64::new(0),
        });
        let app = build_router(
            WebAppState {
                cfg: WebConfig::default(),
                control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        // 1. Transient DB error in seerr_auth_check fails closed with 503 (never grants admin_token!).
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);

        // 2. Transient DB error in list_requests fails closed and never falls through to delete_request.
        ctrl.auth_check_fails.store(false, Ordering::SeqCst);
        let del_err = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/v1/request/r-victim")
                    .header(header::COOKIE, "monarr_session=req-sess")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_err.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(ctrl.delete_calls.load(Ordering::SeqCst), 0);

        // 3. Unknown request id for non-admin fails closed with 404 (never invokes delete_request).
        ctrl.list_requests_fails.store(false, Ordering::SeqCst);
        let del_missing = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/v1/request/r-missing")
                    .header(header::COOKIE, "monarr_session=req-sess")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_missing.status(), StatusCode::NOT_FOUND);
        assert_eq!(ctrl.delete_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn w2b_auth_rate_limiter_no_public_reset_safe_eviction_and_plex_pin_guards() {
        struct PinGuardControl {
            apply_called: AtomicBool,
        }
        #[async_trait]
        impl ControlPlane for PinGuardControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: id.as_str().into(),
                    description: String::new(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn plex_auth_pin_check(
                &self,
                pin_id: u64,
                apply: bool,
                _server_url: Option<String>,
            ) -> Result<Value> {
                if apply {
                    self.apply_called.store(true, Ordering::SeqCst);
                }
                Ok(json!({ "id": pin_id, "authenticated": false, "applied": apply }))
            }
        }

        // 1. AuthRateLimiter safe eviction never wipes active bans at 4,096+ IPs.
        let lim = AuthRateLimiter::new(2, 600);
        let banned_ip = IpAddr::V4(std::net::Ipv4Addr::new(198, 51, 100, 1));
        lim.record_failure(banned_ip);
        lim.record_failure(banned_ip);
        assert!(lim.check_banned(banned_ip).is_some());
        for i in 0..4200u32 {
            let ip = IpAddr::V4(std::net::Ipv4Addr::new(
                10,
                ((i >> 16) & 0xff) as u8,
                ((i >> 8) & 0xff) as u8,
                (i & 0xff) as u8,
            ));
            lim.record_failure(ip);
        }
        assert!(
            lim.check_banned(banned_ip).is_some(),
            "active ban must never be evicted by table pressure"
        );

        // 2. Public 2xx routes (/healthz, /api/v1/auth/me) must NEVER reset AuthRateLimiter failures.
        let ctrl = Arc::new(PinGuardControl {
            apply_called: AtomicBool::new(false),
        });
        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("good-tok")),
                    auth_max_failures: 3,
                    auth_ban_secs: 120,
                    ..Default::default()
                },
                control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );
        let attacker = SocketAddr::from(([198, 51, 100, 99], 5555));
        for _ in 0..2 {
            let mut req = Request::builder()
                .uri("/api/v1/status")
                .header(header::AUTHORIZATION, "Bearer wrong")
                .body(Body::empty())
                .unwrap();
            req.extensions_mut().insert(ConnectInfo(attacker));
            assert_eq!(
                app.clone().oneshot(req).await.unwrap().status(),
                StatusCode::UNAUTHORIZED
            );
        }
        for pub_path in ["/healthz", "/api/v1/auth/me"] {
            let mut pub_req = Request::builder()
                .uri(pub_path)
                .header(header::AUTHORIZATION, "Bearer wrong")
                .body(Body::empty())
                .unwrap();
            pub_req.extensions_mut().insert(ConnectInfo(attacker));
            assert_eq!(
                app.clone().oneshot(pub_req).await.unwrap().status(),
                StatusCode::OK
            );
        }
        // 3rd failure locks out immediately -> 4th request gets 429!
        let mut third_bad = Request::builder()
            .uri("/api/v1/status")
            .header(header::AUTHORIZATION, "Bearer wrong")
            .body(Body::empty())
            .unwrap();
        third_bad.extensions_mut().insert(ConnectInfo(attacker));
        assert_eq!(
            app.clone().oneshot(third_bad).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        let mut locked = Request::builder()
            .uri("/api/v1/status")
            .header(header::AUTHORIZATION, "Bearer good-tok")
            .body(Body::empty())
            .unwrap();
        locked.extensions_mut().insert(ConnectInfo(attacker));
        assert_eq!(
            app.clone().oneshot(locked).await.unwrap().status(),
            StatusCode::TOO_MANY_REQUESTS
        );

        // 3. GET /api/v1/auth/plex/pin/{id}?apply=true rejects unauthenticated caller without mutating config.
        let pin_peer = SocketAddr::from(([203, 0, 113, 12], 3333));
        let mut unauth_apply = Request::builder()
            .uri("/api/v1/auth/plex/pin/42?apply=true")
            .body(Body::empty())
            .unwrap();
        unauth_apply.extensions_mut().insert(ConnectInfo(pin_peer));
        assert_eq!(
            app.clone().oneshot(unauth_apply).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        assert!(!ctrl.apply_called.load(Ordering::SeqCst));

        // Admin ?apply=true succeeds.
        let mut admin_apply = Request::builder()
            .uri("/api/v1/auth/plex/pin/42?apply=true")
            .header(header::AUTHORIZATION, "Bearer good-tok")
            .body(Body::empty())
            .unwrap();
        admin_apply.extensions_mut().insert(ConnectInfo(pin_peer));
        assert_eq!(
            app.clone().oneshot(admin_apply).await.unwrap().status(),
            StatusCode::OK
        );
        assert!(ctrl.apply_called.load(Ordering::SeqCst));

        // GET /api/v1/auth/plex/pin/{id} is rate-limited by AuthIpLimiter (429 after 10 attempts).
        let spam_peer = SocketAddr::from(([203, 0, 113, 13], 4444));
        let mut got_429 = false;
        for _ in 0..15 {
            let mut req = Request::builder()
                .uri("/api/v1/auth/plex/pin/99")
                .body(Body::empty())
                .unwrap();
            req.extensions_mut().insert(ConnectInfo(spam_peer));
            if app.clone().oneshot(req).await.unwrap().status() == StatusCode::TOO_MANY_REQUESTS {
                got_429 = true;
                break;
            }
        }
        assert!(
            got_429,
            "GET /api/v1/auth/plex/pin/{{id}} must enforce AuthIpLimiter"
        );
    }

    #[tokio::test]
    async fn w2b_mcp_self_auth_with_users_no_web_token() {
        struct UsersControl;
        #[async_trait]
        impl ControlPlane for UsersControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![ModuleDescriptor {
                    id: ModuleId::Mcp,
                    display_name: "MCP".into(),
                    description: String::new(),
                    compiled: true,
                    enabled: true,
                    state: ModuleState::Running,
                    last_error: None,
                }]
            }
            async fn require_module_enabled(&self, id: ModuleId) -> Result<()> {
                if id == ModuleId::Mcp {
                    Ok(())
                } else {
                    Err(MonarrError::ModuleNotCompiled(id))
                }
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: id.as_str().into(),
                    description: String::new(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn seerr_auth_check(&self) -> Result<Value> {
                Ok(json!({ "users_total": 2, "setup_required": false }))
            }
            async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
                if token == "req-sess" {
                    Ok(json!({
                        "valid": true,
                        "user": { "id": "u-1", "username": "alice", "role": "requester" }
                    }))
                } else {
                    Ok(json!({ "valid": false }))
                }
            }
        }

        struct CapBridge {
            static_tok: Option<SecretString>,
        }
        #[async_trait]
        impl McpHttpBridge for CapBridge {
            fn auth_token(&self) -> Option<&SecretString> {
                self.static_tok.as_ref()
            }
            async fn handle_jsonrpc_bytes(&self, _body: &[u8]) -> Option<Value> {
                Some(json!({ "jsonrpc": "2.0", "id": 1, "result": {} }))
            }
            async fn authorize_http_token(
                &self,
                token: &str,
            ) -> std::result::Result<Option<McpHttpAuthContext>, McpHttpAuthError> {
                if token == "cap1.allowed" {
                    Ok(Some(McpHttpAuthContext::new("cap-ok".to_string())))
                } else {
                    Ok(None)
                }
            }
        }

        let ping_body = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;

        // A. web.auth_token = None, local users exist, dedicated mcp.auth_token set.
        let app_mcp_tok = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: None,
                    enable_mcp_http: true,
                    ..Default::default()
                },
                control: Arc::new(UsersControl),
                mcp: Some(Arc::new(CapBridge {
                    static_tok: Some(SecretString::new("mcp-only-tok")),
                })),
                events: EventBus::default(),
            },
            None,
        );
        let ok_static = app_mcp_tok
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(header::AUTHORIZATION, "Bearer mcp-only-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(ping_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_static.status(), StatusCode::OK);

        let unauth_static = app_mcp_tok
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(ping_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth_static.status(), StatusCode::UNAUTHORIZED);

        // B. web.auth_token = None, mcp.auth_token = None, local users exist: cap1.* allowed, unauth=401, requester=403.
        let app_cap = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: None,
                    enable_mcp_http: true,
                    ..Default::default()
                },
                control: Arc::new(UsersControl),
                mcp: Some(Arc::new(CapBridge { static_tok: None })),
                events: EventBus::default(),
            },
            None,
        );
        let ok_cap = app_cap
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(header::AUTHORIZATION, "Bearer cap1.allowed")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(ping_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_cap.status(), StatusCode::OK);

        let unauth_cap = app_cap
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(ping_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth_cap.status(), StatusCode::UNAUTHORIZED);

        let req_cookie_cap = app_cap
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(header::COOKIE, "monarr_session=req-sess")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(ping_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(req_cookie_cap.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn w2b_strict_origin_csrf_media_cookie_live_cfg_and_assistant_bearer() {
        struct SessionMediaControl;
        #[async_trait]
        impl ControlPlane for SessionMediaControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![ModuleDescriptor {
                    id: ModuleId::MediaServer,
                    display_name: "MediaServer".into(),
                    description: String::new(),
                    compiled: true,
                    enabled: true,
                    state: ModuleState::Running,
                    last_error: None,
                }]
            }
            async fn require_module_enabled(&self, id: ModuleId) -> Result<()> {
                if id == ModuleId::MediaServer {
                    Ok(())
                } else {
                    Err(MonarrError::ModuleNotCompiled(id))
                }
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: id.as_str().into(),
                    description: String::new(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
                match token {
                    "adm-cookie" => Ok(json!({
                        "valid": true,
                        "user": { "id": "u-adm", "username": "admin", "role": "admin" }
                    })),
                    "req-cookie" => Ok(json!({
                        "valid": true,
                        "user": { "id": "u-req", "username": "guest", "role": "requester" }
                    })),
                    _ => Ok(json!({ "valid": false })),
                }
            }
        }

        // 1. Strict full-origin (scheme + host + port) CSRF checks.
        assert!(is_same_origin_header(
            "http://127.0.0.1:7878",
            "127.0.0.1:7878",
            "http"
        ));
        assert!(is_same_origin_header(
            "http://[::1]:7878",
            "[::1]:7878",
            "http"
        ));
        assert!(is_same_origin_header(
            "https://monarr.home.arpa",
            "monarr.home.arpa:443",
            "https"
        ));
        assert!(!is_same_origin_header(
            "http://127.0.0.1:9999",
            "127.0.0.1:7878",
            "http"
        ));
        assert!(!is_same_origin_header(
            "https://127.0.0.1:7878",
            "127.0.0.1:7878",
            "http"
        ));

        // 2. is_request_secure_for_cfg trusts X-Forwarded-Proto ONLY when trusted_proxy_hops > 0 on loopback.
        let mut xfp_hdrs = HeaderMap::new();
        xfp_hdrs.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        let cfg_hops0 = WebConfig {
            trusted_proxy_hops: 0,
            cookie_secure: false,
            ..Default::default()
        };
        let lb_ip: IpAddr = "127.0.0.1".parse().unwrap();
        let ext_ip: IpAddr = "203.0.113.5".parse().unwrap();
        assert!(!auth::is_request_secure_for_cfg(
            &xfp_hdrs,
            &cfg_hops0,
            Some(lb_ip)
        ));
        let cfg_hops1 = WebConfig {
            trusted_proxy_hops: 1,
            cookie_secure: false,
            ..Default::default()
        };
        assert!(auth::is_request_secure_for_cfg(
            &xfp_hdrs,
            &cfg_hops1,
            Some(lb_ip)
        ));
        assert!(!auth::is_request_secure_for_cfg(
            &xfp_hdrs,
            &cfg_hops1,
            Some(ext_ip)
        ));

        // 3. resolve_request_client_ip fails closed to 0.0.0.0 (never 127.0.0.1) on missing/malformed XFF with trusted_proxy_hops > 0.
        let lb_sa = SocketAddr::from(([127, 0, 0, 1], 51234));
        assert_eq!(
            auth::resolve_request_client_ip(Some(lb_sa), &HeaderMap::new(), 1),
            IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)
        );
        let mut bad_xff = HeaderMap::new();
        bad_xff.insert("x-forwarded-for", HeaderValue::from_static("not-an-ip"));
        assert_eq!(
            auth::resolve_request_client_ip(Some(lb_sa), &bad_xff, 1),
            IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)
        );

        // 4. Media cookie auth + trusted internal header forwarding + live_web_cfg token rotation.
        let (sess_hdr_name, sess_hdr_nonce) = internal_session_auth_header();
        let (lan_hdr_name, lan_hdr_nonce) = internal_lan_bypass_header();
        assert!(!sess_hdr_nonce.is_empty());
        assert!(!lan_hdr_nonce.is_empty());
        assert_eq!(sess_hdr_name, "x-monarr-internal-session-ok");
        assert_eq!(lan_hdr_name, "x-monarr-internal-lan-bypass");

        let media_router = Router::new().route(
            "/test.mkv",
            get(move |headers: HeaderMap| async move {
                let trusted = headers.get(sess_hdr_name).and_then(|v| v.to_str().ok())
                    == Some(sess_hdr_nonce);
                if trusted {
                    StatusCode::OK
                } else {
                    StatusCode::FORBIDDEN
                }
            }),
        );
        let boot_cfg = WebConfig {
            auth_token: Some(SecretString::new("old-tok")),
            allowed_hosts: vec!["monarr.home.arpa".to_string()],
            trusted_proxy_hops: 1,
            ..Default::default()
        };
        let live_cfg = Arc::new(RwLock::new(boot_cfg.clone()));
        let app = build_router_with_live_config(
            WebAppState {
                cfg: boot_cfg,
                control: Arc::new(SessionMediaControl),
                mcp: None,
                events: EventBus::default(),
            },
            Some(media_router),
            Arc::clone(&live_cfg),
        );

        // Cross-port POST blocked with 403.
        let xport = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/guardian/prune")
                    .header(header::HOST, "127.0.0.1:7878")
                    .header(header::ORIGIN, "http://127.0.0.1:9999")
                    .header(header::AUTHORIZATION, "Bearer old-tok")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(xport.status(), StatusCode::FORBIDDEN);

        // Admin monarr_session cookie authorizes non-loopback /media/test.mkv and injects trusted internal header.
        let mut media_adm = Request::builder()
            .uri("/media/test.mkv")
            .header(header::COOKIE, "monarr_session=adm-cookie")
            .body(Body::empty())
            .unwrap();
        media_adm
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 42], 6000))));
        assert_eq!(
            app.clone().oneshot(media_adm).await.unwrap().status(),
            StatusCode::OK
        );

        // Non-admin monarr_session cookie is rejected on /media/test.mkv with 403.
        let mut media_req = Request::builder()
            .uri("/media/test.mkv")
            .header(header::COOKIE, "monarr_session=req-cookie")
            .body(Body::empty())
            .unwrap();
        media_req
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 42], 6001))));
        assert_eq!(
            app.clone().oneshot(media_req).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );

        // Rotating auth_token in live_web_cfg rejects old-tok and accepts new-tok immediately.
        {
            let mut w = live_cfg.write().await;
            w.auth_token = Some(SecretString::new("new-tok"));
        }
        let old_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/status")
                    .header(header::AUTHORIZATION, "Bearer old-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(old_resp.status(), StatusCode::UNAUTHORIZED);

        let new_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/status")
                    .header(header::AUTHORIZATION, "Bearer new-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(new_resp.status(), StatusCode::OK);

        // 5. proxy_json_post_with_auth attaches Authorization: Bearer when token is provided.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_srv = tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let raw = String::from_utf8_lossy(&buf[..n]);
                let authed = raw
                    .lines()
                    .any(|l| l.eq_ignore_ascii_case("authorization: bearer assist-sec-99"));
                let body = if authed {
                    r#"{"ok":true}"#
                } else {
                    r#"{"ok":false,"error":"unauthorized"}"#
                };
                let status_line = if authed {
                    "HTTP/1.1 200 OK"
                } else {
                    "HTTP/1.1 401 Unauthorized"
                };
                let resp = format!(
                    "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });
        let (st_code, payload) = proxy_json_post_with_auth(
            format!("http://{addr}/v1/config"),
            json!({ "auto_triage_enabled": true }),
            5,
            Some("assist-sec-99"),
        )
        .await;
        assert_eq!(st_code, StatusCode::OK);
        assert_eq!(payload["ok"], true);
        let _ = mock_srv.await;
    }

    #[tokio::test]
    async fn w2b_healthz_probes_control_plane_and_ws_idle_ping_reaps() {
        struct HealthControl {
            mode: std::sync::atomic::AtomicU8, // 0 = ok (wal), 1 = db error, 2 = journal unknown
        }
        #[async_trait]
        impl ControlPlane for HealthControl {
            async fn status_json(&self) -> Result<Value> {
                match self.mode.load(Ordering::SeqCst) {
                    0 => Ok(json!({ "db_journal_mode": "wal" })),
                    1 => Err(MonarrError::Database("sqlite closed".into())),
                    _ => Ok(json!({ "db_journal_mode": "unknown" })),
                }
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: id.as_str().into(),
                    description: String::new(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
        }

        // 1. /healthz and /api/v1/health reflect live ControlPlane/DB health (200 ok vs 503 degraded).
        let ctrl = Arc::new(HealthControl {
            mode: std::sync::atomic::AtomicU8::new(0),
        });
        let app_ok = build_router(
            WebAppState {
                cfg: WebConfig::default(),
                control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );
        for ep in ["/healthz", "/api/v1/health"] {
            let r = app_ok
                .clone()
                .oneshot(Request::builder().uri(ep).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK);
        }

        ctrl.mode.store(1, Ordering::SeqCst);
        let app_err = build_router(
            WebAppState {
                cfg: WebConfig::default(),
                control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );
        let r_err = app_err
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_err.status(), StatusCode::SERVICE_UNAVAILABLE);

        ctrl.mode.store(2, Ordering::SeqCst);
        let app_unk = build_router(
            WebAppState {
                cfg: WebConfig::default(),
                control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );
        let r_unk = app_unk
            .oneshot(
                Request::builder()
                    .uri("/api/v1/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_unk.status(), StatusCode::SERVICE_UNAVAILABLE);

        // 2. handle_ws_with_keepalive emits server Ping (0x89) and reaps silent peer after idle_timeout.
        let events = EventBus::default();
        let tel = Arc::new(WebTelemetryState::with_runtime(
            events.clone(),
            "http://127.0.0.1:8788".into(),
        ));
        let tel_route = Arc::clone(&tel);
        let events_route = events.clone();
        let ws_app = Router::new().route(
            "/ws/test",
            get(move |ws: WebSocketUpgrade| {
                let tel_c = Arc::clone(&tel_route);
                let ev_c = events_route.clone();
                async move {
                    let permit = tel_c.try_acquire_ws_permit().unwrap();
                    ws.on_upgrade(move |socket| {
                        handle_ws_with_keepalive(
                            socket,
                            ev_c,
                            tel_c,
                            permit,
                            Duration::from_millis(25),
                            Duration::from_millis(80),
                        )
                    })
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, ws_app).await;
        });

        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET /ws/test HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut buf = vec![0u8; 1024];
        let mut saw_ping = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(300), stream.read(&mut buf)).await {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => {
                    if buf[..n].windows(2).any(|w| w == [0x89, 0x00]) {
                        saw_ping = true;
                    }
                    if tel.ws_events_active.load(Ordering::Relaxed) == 0 && saw_ping {
                        break;
                    }
                }
                _ => {
                    if tel.ws_events_active.load(Ordering::Relaxed) == 0 {
                        break;
                    }
                }
            }
        }
        assert!(saw_ping, "server must emit RFC 6455 Ping keepalive frame");
        assert_eq!(
            tel.ws_events_active.load(Ordering::Relaxed),
            0,
            "silent idle WS peer must be reaped and release WsActiveGuard slot"
        );
        srv.abort();
    }

    #[tokio::test]
    async fn w2b_transfer_limits_get_returns_unsupported_200_only_when_no_limits_backend_configured(
    ) {
        struct LimitsProbeControl {
            registered_backends: RwLock<Vec<String>>,
        }
        #[async_trait]
        impl ControlPlane for LimitsProbeControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                vec![]
            }
            async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
                Ok(ModuleDescriptor {
                    id,
                    display_name: id.as_str().into(),
                    description: String::new(),
                    compiled: true,
                    enabled,
                    state: ModuleState::Running,
                    last_error: None,
                })
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn transfer_global_limits_for_instance(
                &self,
                instance_id: Option<&str>,
                _update: Option<Value>,
            ) -> Result<Value> {
                if let Some(id) = instance_id {
                    Err(MonarrError::Transfer {
                        backend: id.into(),
                        message: "connection refused".into(),
                    })
                } else {
                    Err(MonarrError::Transfer {
                        backend: "router".into(),
                        message: "no transfer backend supports global speed limits".into(),
                    })
                }
            }
            async fn transfer_routing_status(&self) -> Result<Value> {
                let backends = self.registered_backends.read().await.clone();
                Ok(json!({ "registered_backends": backends }))
            }
        }

        let ctrl = Arc::new(LimitsProbeControl {
            registered_backends: RwLock::new(Vec::new()),
        });
        let app = build_router(
            WebAppState {
                cfg: WebConfig::default(),
                control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        // 1. Fresh zero-client install -> 200 OK { supported: false, zeroed limit fields }
        let r0 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/transfers/limits")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r0.status(), StatusCode::OK);
        let j0: Value = serde_json::from_slice(
            &axum::body::to_bytes(r0.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(j0["supported"], false);
        assert_eq!(j0["download_limit_bps"], 0);
        assert_eq!(j0["upload_limit_bps"], 0);
        assert_eq!(j0["alt_speed_enabled"], false);
        assert_eq!(j0["current_dl_rate_bps"], 0);
        assert_eq!(j0["current_ul_rate_bps"], 0);
        assert_eq!(j0["instance_id"], "");

        // 2. Usenet-only install (no qBit configured) -> 200 OK { supported: false }
        *ctrl.registered_backends.write().await = vec!["usenet".into()];
        let r1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/transfers/limits")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r1.status(), StatusCode::OK);

        // 3. Configured qBit backend experiencing outage -> STILL 502 Bad Gateway!
        *ctrl.registered_backends.write().await = vec!["qbittorrent".into()];
        let r2 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/transfers/limits")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r2.status(), StatusCode::BAD_GATEWAY);

        // 4. Explicit ?instance_id= error -> STILL 502 Bad Gateway even when 0 backends registered!
        ctrl.registered_backends.write().await.clear();
        let r3 = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/transfers/limits?instance_id=qbit-main")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r3.status(), StatusCode::BAD_GATEWAY);
    }
}

#[cfg(test)]
mod parity_tests;
