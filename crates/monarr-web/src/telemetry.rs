//! Request/WebSocket telemetry, route normalization, host RSS lookup, and active error triage.

use crate::arr_compat;
use crate::assistant_proxy::{assistant_json_post, resolved_assistant_url};
use crate::middleware::{
    check_auth, check_ws_query_token, has_proxy_forwarding_header, is_local_lan_ip, json_err,
    EffectiveWebConfig,
};
use crate::seerr_compat;
use crate::ws::MAX_CONCURRENT_WS_CONNECTIONS;
use crate::WebAppState;
use axum::extract::ConnectInfo;
use axum::extract::Extension;
use axum::extract::Path as AxumPath;
use axum::extract::State;
use axum::http::header;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::Json;
use monarr_core::config::WebConfig;
use monarr_core::EventBus;
use monarr_core::MonarrEvent;
use serde::Deserialize;
use serde::Serialize;
use serde_json::json;
use serde_json::Value;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
#[cfg(target_os = "macos")]
use std::sync::LazyLock;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;
use tokio::sync::Semaphore;
use tracing::warn;

const MAX_TELEMETRY_ROUTES: usize = 512;

const MAX_TELEMETRY_ERRORS: usize = 200;

const MAX_ACTIVE_SITE_ERRORS: usize = 64;

const AUTO_REMEDIATE_COOLDOWN: Duration = Duration::from_secs(15 * 60);

const AUTO_REMEDIATE_MAX_PER_HOUR: usize = 6;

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
pub(crate) struct ClientErrorBody {
    kind: Option<String>,
    severity: Option<String>,
    message: String,
    source: Option<String>,
    line: Option<u32>,
    col: Option<u32>,
    tab: Option<String>,
}

impl ClientErrorBody {
    // A browser report is untrusted free text. Reduce it before the first
    // trace, in-memory snapshot, incident or automatic triage can see it.
    fn into_diagnostic(mut self) -> Self {
        let message = self.message.trim();
        let code = message
            .strip_prefix("HTTP ")
            .and_then(|s| s.split([' ', ':']).next())
            .and_then(|s| s.parse::<u16>().ok())
            .filter(|n| (400..=599).contains(n));
        self.message = if let Some(status) = code {
            format!("HTTP {status}")
        } else {
            match message.split(':').next().unwrap_or("") {
                kind @ ("TypeError" | "ReferenceError" | "RangeError" | "SyntaxError"
                | "NetworkError" | "AbortError" | "QuotaExceededError") => kind.to_owned(),
                _ => "Browser error".into(),
            }
        };
        self.kind = Some(
            match self.kind.as_deref() {
                Some(
                    kind @ ("wasm_ui_error" | "api_error" | "error" | "unhandledrejection"
                    | "client_error"),
                ) => kind,
                _ => "client_error",
            }
            .to_owned(),
        );
        self.source = Some(
            match self.source.as_deref() {
                Some(
                    src @ ("app.js" | "monarr-ui" | "monarr-ui.js" | "monarr-player.js"
                    | "monarr-reader.js" | "monarr-boot.js"),
                ) => src,
                _ => "browser",
            }
            .to_owned(),
        );
        let tab = self.tab.as_deref().unwrap_or_default().trim();
        let tab = tab
            .strip_prefix("/api/v1/")
            .and_then(|v| v.split(['/', '?', '#']).next())
            .unwrap_or(tab);
        self.tab = Some(
            match tab {
                "overview" | "automation" | "rules" | "library" | "media" | "settings"
                | "schedule" | "requests" | "search" | "indexers" | "transfers" | "guardian"
                | "notifications" | "plex" | "livetv" | "swarm" | "profiles" | "postprocess"
                | "web" | "onboarding" | "status" | "modules" | "assistant" | "horizon"
                | "racer" | "usenet" | "auth" | "clients" | "events" | "system" | "storage" => tab,
                _ => "other",
            }
            .to_owned(),
        );
        self
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct ErrorConfigBody {
    auto_remediate_enabled: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ActiveErrorEntry {
    pub(crate) fingerprint: String,
    severity: String,
    kind: String,
    source: String,
    route_or_tab: String,
    message: String,
    count: u64,
    first_seen: String,
    last_seen: String,
    dismissed: bool,
    pub(crate) remediation_stage: String,
    root_cause: Option<String>,
    pub(crate) plan: Option<String>,
    pub(crate) summary: Option<String>,
    pub(crate) branch: Option<String>,
    pub(crate) pr_url: Option<String>,
    diff_stat: Option<String>,
    #[serde(skip_serializing)]
    last_remediated_instant: Option<Instant>,
}

#[derive(Default)]
pub(crate) struct TelemetryBuffers {
    routes: HashMap<String, RouteStats>,
    recent_http_errors: VecDeque<HttpErrorRecord>,
    recent_client_errors: VecDeque<ClientErrorRecord>,
    pub(crate) active_errors: VecDeque<ActiveErrorEntry>,
    remediate_runs_hour: VecDeque<Instant>,
}

pub(crate) struct WebTelemetryState {
    started_at: Instant,
    started_utc: String,
    pub(crate) total_requests: AtomicU64,
    pub(crate) in_flight: AtomicU64,
    max_in_flight: AtomicU64,
    status_1xx: AtomicU64,
    pub(crate) status_2xx: AtomicU64,
    status_3xx: AtomicU64,
    pub(crate) status_4xx: AtomicU64,
    pub(crate) status_5xx: AtomicU64,
    status_503_module_unavailable: AtomicU64,
    slow_requests_gt_1s: AtomicU64,
    pub(crate) ws_events_active: AtomicU64,
    pub(crate) ws_globe_active: AtomicU64,
    pub(crate) ws_total_connected: AtomicU64,
    pub(crate) ws_errors: AtomicU64,
    ws_conn_sem: Arc<Semaphore>,
    pub(crate) auto_remediate_enabled: AtomicBool,
    auto_repair_allowed: AtomicBool,
    auto_triage_allowed: AtomicBool,
    remediate_semaphore: Arc<Semaphore>,
    events: Option<EventBus>,
    assistant_url: String,
    pub(crate) native_incidents:
        std::sync::OnceLock<std::sync::Weak<dyn monarr_kernel::ControlPlane>>,
    pub(crate) buffers: Mutex<TelemetryBuffers>,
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
            auto_repair_allowed: AtomicBool::new(false),
            auto_triage_allowed: AtomicBool::new(true),
            remediate_semaphore: Arc::new(Semaphore::new(1)),
            events,
            assistant_url,
            native_incidents: Default::default(),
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
            && tel.auto_triage_allowed.load(Ordering::Relaxed)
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
            // The bus source identifies the owner of triage. Keep the
            // browser's supplied label in the error record for display only.
            source: "monarr-web".into(),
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
            summary: "Investigating the reported issue".into(),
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
            "apply": tel.auto_repair_allowed.load(Ordering::Relaxed),
            "auto_repair": tel.auto_repair_allowed.load(Ordering::Relaxed),
            "force": force,
            "async_mode": true,
        });
        monarr_core::secret::redact_json_secrets(&mut body);
        let (status, resp) = if let Some(weak) = tel.native_incidents.get() {
            let Some(control) = weak.upgrade() else {
                return;
            };
            crate::assistant_proxy::local_command(
                control.as_ref(),
                monarr_kernel::control::IncidentCommand::Submit(body),
            )
            .await
        } else {
            assistant_json_post(url, body, 15).await
        };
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
            .unwrap_or_else(|| format!("Assistant returned HTTP {status}"));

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
                "discover"
                    | "rss-sync"
                    | "refresh-metadata"
                    | "collections"
                    | "exclusions"
                    | "bulk-edit"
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
            ("channels", 6) if matches!(segs[5], "poll" | "grab-all") => {
                Some(format!("/api/v1/youtube/channels/:id/{}", segs[5]))
            }
            ("videos", 6) if matches!(segs[5], "action" | "channel") => {
                Some(format!("/api/v1/youtube/videos/:id/{}", segs[5]))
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
                Some(format!("/media/{}/:id/Items/Resume", segs[1]))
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

pub(crate) fn normalize_route_path(path: &str) -> String {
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

pub(crate) fn slow_threshold_ms_for_path(norm_path: &str) -> u64 {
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

pub(crate) fn should_capture_http_site_error(norm_path: &str, status: u16) -> bool {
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
    let path = req.uri().path();
    if path == "/lidarr" || path.starts_with("/lidarr/") {
        return false;
    }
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

pub(crate) type LiveWebConfig = Option<Arc<tokio::sync::RwLock<WebConfig>>>;

pub(crate) type TelemetryMiddlewareState = (Arc<WebTelemetryState>, WebConfig, LiveWebConfig);

pub(crate) async fn web_telemetry_middleware(
    State((tel, cfg, live_web_cfg)): State<TelemetryMiddlewareState>,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    let method = match req.method().as_str() {
        m @ ("GET" | "HEAD" | "POST" | "PATCH" | "PUT" | "DELETE" | "OPTIONS" | "CONNECT"
        | "TRACE") => m,
        _ => "OTHER",
    }
    .to_owned();
    let path = req.uri().path().to_string();
    if path == "/lidarr" || path.starts_with("/lidarr/") {
        return next.run(req).await;
    }
    // Keep runtime route matching and latency thresholds independent of
    // diagnostics. A real path can include arbitrary names and credentials.
    let route = req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map(|m| m.as_str().to_owned())
        .unwrap_or_else(|| "/unmatched".into());
    let norm_path = normalize_route_path(&path);
    let is_internal_ui = norm_path == "/"
        || norm_path == "/favicon.ico"
        || norm_path == "/manifest.webmanifest"
        || norm_path == "/requests/manifest.webmanifest"
        || norm_path == "/requests/sw.js"
        || norm_path == "/requests/icon-192.png"
        || norm_path == "/requests/icon-512.png"
        || norm_path == "/requests/apple-touch-icon.png"
        || norm_path.starts_with("/assets/");
    let live_snapshot = if let Some(ref live) = live_web_cfg {
        Some(live.read().await.clone())
    } else {
        None
    };
    let eff_cfg = live_snapshot.as_ref().unwrap_or(&cfg);
    tel.auto_triage_allowed
        .store(eff_cfg.assistant_auto_triage, Ordering::Relaxed);
    tel.auto_repair_allowed
        .store(eff_cfg.assistant_auto_repair, Ordering::Relaxed);
    let is_authenticated = is_request_authenticated_for_telemetry(eff_cfg, &req);
    let started = Instant::now();
    let _in_flight = InFlightGuard::enter(Arc::clone(&tel));
    let resp = next.run(req).await;
    let status = resp.status().as_u16();
    let duration_ms = started.elapsed().as_millis() as u64;
    let is_module_unavailable =
        status == 503 && resp.headers().contains_key("x-monarr-module-unavailable");
    tel.record_http(&method, &route, status, duration_ms, is_module_unavailable);
    let safe_route = normalize_route_path(&route);
    let slow_threshold_ms = slow_threshold_ms_for_path(&norm_path).max(1_000);
    let is_slow = !is_streaming_or_sse_route(&norm_path) && duration_ms >= slow_threshold_ms;
    if !matches!(status, 401 | 403 | 404)
        && !is_module_unavailable
        && (is_authenticated || is_internal_ui)
        && (status >= 500 || is_slow)
    {
        warn!(
            method = %method,
            path = %safe_route,
            status,
            duration_ms,
            "monarr-web flagged slow or 5xx HTTP response"
        );
        if should_capture_http_site_error(&norm_path, status) {
            let sev = if status >= 500 { "error" } else { "warning" };
            let msg = if status >= 500 {
                format!("HTTP {status} on {method} {safe_route} ({duration_ms}ms)")
            } else {
                format!("Slow HTTP response {status} on {method} {safe_route} ({duration_ms}ms)")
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
                &format!("{method} {safe_route}"),
                &msg,
                false,
            );
        }
    }
    resp
}

pub(crate) async fn api_web_telemetry(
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

pub(crate) async fn api_web_telemetry_client_error(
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
    let body = body.into_diagnostic();
    tel.record_client_error(&body);
    let sev = body.severity.as_deref().unwrap_or("error");
    let kind = body.kind.as_deref().unwrap_or("client_error");
    let src = body.source.as_deref().unwrap_or("browser");
    let tab = body.tab.as_deref().unwrap_or("unknown");
    let fp = capture_site_error(&tel, sev, kind, src, tab, &body.message, false);
    Json(json!({ "ok": true, "fingerprint": fp })).into_response()
}

pub(crate) async fn api_web_errors_list(
    State(st): State<WebAppState>,
    Extension(tel): Extension<Arc<WebTelemetryState>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    Json(tel.errors_snapshot()).into_response()
}

pub(crate) async fn api_web_errors_config(
    State(st): State<WebAppState>,
    Extension(tel): Extension<Arc<WebTelemetryState>>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    Json(body): Json<ErrorConfigBody>,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !check_auth(eff_cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    tel.auto_remediate_enabled
        .store(body.auto_remediate_enabled, Ordering::Relaxed);
    if eff_cfg.assistant_native_incidents {
        return Json(tel.errors_snapshot()).into_response();
    }
    let url = format!("{}/v1/config", resolved_assistant_url(eff_cfg));
    let enabled = body.auto_remediate_enabled;
    tokio::spawn(async move {
        let _ = assistant_json_post(url, json!({ "auto_triage_enabled": enabled }), 5).await;
    });
    Json(tel.errors_snapshot()).into_response()
}

pub(crate) async fn api_web_errors_remediate(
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

pub(crate) async fn api_web_errors_dismiss(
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
