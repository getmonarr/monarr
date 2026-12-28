use crate::json_lite::Value;
use crate::state::{AppState, WsConnState};
use leptos::prelude::*;
use std::cell::RefCell;
use std::rc::Rc;
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::{spawn_local, JsFuture};
use web_sys::{
    CloseEvent, Headers, MessageEvent, ReferrerPolicy, Request, RequestCredentials, RequestInit,
    RequestMode, Response, WebSocket,
};

#[derive(Clone, Debug)]
pub struct ApiError {
    pub status: u16,
    pub message: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.status > 0 {
            write!(f, "HTTP {}: {}", self.status, self.message)
        } else {
            write!(f, "{}", self.message)
        }
    }
}

pub fn window() -> web_sys::Window {
    web_sys::window().expect("browser window")
}

pub fn document() -> web_sys::Document {
    window().document().expect("browser document")
}

pub fn document_is_visible() -> bool {
    js_sys::Reflect::get(&document(), &JsValue::from_str("visibilityState"))
        .ok()
        .and_then(|v| v.as_string())
        .map(|s| s == "visible")
        .unwrap_or(true)
}

pub fn get_stored(key: &str) -> Option<String> {
    let w = window();
    if let Ok(Some(ls)) = w.local_storage() {
        if let Ok(Some(v)) = ls.get_item(key) {
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    if let Ok(Some(ss)) = w.session_storage() {
        if let Ok(Some(v)) = ss.get_item(key) {
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

pub fn set_stored(key: &str, value: &str, persist: bool) {
    let w = window();
    if persist {
        if let Ok(Some(ls)) = w.local_storage() {
            let _ = ls.set_item(key, value);
        }
        if let Ok(Some(ss)) = w.session_storage() {
            let _ = ss.remove_item(key);
        }
    } else {
        if let Ok(Some(ss)) = w.session_storage() {
            let _ = ss.set_item(key, value);
        }
        if let Ok(Some(ls)) = w.local_storage() {
            let _ = ls.remove_item(key);
        }
    }
}

pub fn remove_stored(key: &str) {
    let w = window();
    if let Ok(Some(ls)) = w.local_storage() {
        let _ = ls.remove_item(key);
    }
    if let Ok(Some(ss)) = w.session_storage() {
        let _ = ss.remove_item(key);
    }
}

pub fn get_token() -> Option<String> {
    get_stored("monarr_token").or_else(|| get_stored("monarr_bearer"))
}

pub fn set_token(token: &str, persist: bool) {
    set_stored("monarr_token", token, persist);
    remove_stored("monarr_bearer");
}

/// Rotate only the sign-in that authorized this request. Keep its original
/// storage lifetime and never replace a different login in another tab.
pub fn replace_current_token(previous: &str, next: &str) {
    if get_token().as_deref() != Some(previous) {
        return;
    }
    let w = window();
    for store in [w.local_storage(), w.session_storage()]
        .into_iter()
        .filter_map(|s| s.ok().flatten())
    {
        for key in ["monarr_token", "monarr_bearer"] {
            if store.get_item(key).ok().flatten().as_deref() == Some(previous) {
                let _ = store.set_item(key, next);
                return;
            }
        }
    }
}

pub fn clear_token() {
    remove_stored("monarr_token");
    remove_stored("monarr_bearer");
}

pub fn set_root_dataset(key: &str, value: &str) {
    if let Some(el) = document().document_element() {
        let _ = el.set_attribute(&crate::api::fmt_pre("data-", &(key)), value);
    }
}

async fn api_send_req(
    path: &str,
    opts: &RequestInit,
    headers: &Headers,
) -> Result<Value, ApiError> {
    opts.set_headers(headers);

    let req = Request::new_with_str_and_init(path, opts)
        .map_err(|e| js_api_err(0, "request error: ", &e))?;

    let resp_val = JsFuture::from(window().fetch_with_request(&req))
        .await
        .map_err(|e| js_api_err(0, "network error: ", &e))?;

    let resp: Response = resp_val.dyn_into().map_err(|_| ApiError {
        status: 0,
        message: "invalid fetch response".to_string(),
    })?;
    let status = resp.status();

    let text_promise = resp
        .text()
        .map_err(|e| js_api_err(status, "read error: ", &e))?;
    let text_val = JsFuture::from(text_promise)
        .await
        .map_err(|e| js_api_err(status, "body error: ", &e))?;
    let text = text_val.as_string().unwrap_or_default();

    let parsed: Value = if text.trim().is_empty() {
        Value::Null
    } else {
        crate::json_lite::from_str(&text)
            .unwrap_or_else(|_| crate::json_lite::json!({ "raw": text }))
    };

    if !(200..300).contains(&status) {
        let mod_unavail_hdr = resp
            .headers()
            .get("x-monarr-module-unavailable")
            .ok()
            .flatten()
            .is_some();
        let msg = extract_api_error_message(status, &parsed, &text);
        let lower = msg.to_ascii_lowercase();
        let is_module_disabled = status == 503
            && (mod_unavail_hdr
                || lower.contains("disabled or unavailable")
                || lower.contains("is disabled")
                || lower.contains("not compiled")
                || lower.contains("module unavailable"));
        if status >= 500 && !is_module_disabled && !path.contains("/web/telemetry/") {
            report_client_error(path, status);
        }
        return Err(ApiError {
            status,
            message: msg,
        });
    }

    Ok(parsed)
}

fn looks_like_html(s: &str) -> bool {
    let t = s.trim_start();
    if t.len() < 5 || !t.starts_with('<') {
        return false;
    }
    let head: String = t.chars().take(64).collect::<String>().to_ascii_lowercase();
    head.starts_with("<!doctype")
        || head.starts_with("<html")
        || head.starts_with("<head")
        || head.starts_with("<body")
        || head.contains("<html")
}

fn clean_err_str(v: &Value) -> Option<&str> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty())
}

pub(crate) fn extract_api_error_message(status: u16, parsed: &Value, raw_text: &str) -> String {
    let structured = parsed
        .get("error")
        .and_then(|e| {
            clean_err_str(e).or_else(|| {
                e.get("message")
                    .or_else(|| e.get("detail"))
                    .or_else(|| e.get("reason"))
                    .and_then(clean_err_str)
            })
        })
        .or_else(|| parsed.get("message").and_then(clean_err_str))
        .or_else(|| parsed.get("detail").and_then(clean_err_str))
        .or_else(|| parsed.get("reason").and_then(clean_err_str))
        .or_else(|| {
            parsed
                .get("errors")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|first| {
                    clean_err_str(first).or_else(|| {
                        first
                            .get("message")
                            .or_else(|| first.get("detail"))
                            .and_then(clean_err_str)
                    })
                })
        });

    if let Some(s) = structured {
        if !looks_like_html(s) {
            return s.chars().take(220).collect();
        }
    }

    let trimmed = raw_text.trim();
    if looks_like_html(trimmed) {
        return match status {
            502..=504 => crate::api::fmt_wrap(
                "Backend or reverse proxy unavailable (HTTP ",
                &(status),
                "). Check that Monarr is running and retry.",
            ),
            401 | 403 => crate::api::fmt_wrap(
                "Authentication rejected by gateway (HTTP ",
                &(status),
                "). Sign in again or check proxy auth.",
            ),
            413 => "Upload rejected by reverse proxy (HTTP 413 payload too large).".to_string(),
            _ => crate::api::fmt_wrap(
                "Unexpected HTML error response (HTTP ",
                &(status),
                "). Check reverse proxy routing and retry.",
            ),
        };
    }

    if trimmed.is_empty() || trimmed.starts_with('{') || trimmed.starts_with('[') {
        return match status {
            502..=504 => crate::api::fmt_wrap(
                "Service temporarily unavailable (HTTP ",
                &(status),
                "). Retry shortly.",
            ),
            401 => "Authentication required (HTTP 401). Unlock or sign in again.".to_string(),
            403 => "Your account cannot make this change. Ask a server administrator to check your permissions (HTTP 403).".to_string(),
            404 => "Requested endpoint or resource was not found (HTTP 404).".to_string(),
            429 => "Rate limit reached (HTTP 429). Wait a moment and retry.".to_string(),
            _ => crate::api::fmt_wrap("Request failed (HTTP ", &(status), ")"),
        };
    }

    let collapsed = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(200).collect()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PreviewErrorKind {
    PolicyProtected,
    TransportUnknown,
}

/// Classifies preview errors into deterministic policy/protection blocks versus
/// unknown transport or backend failures.
#[inline(never)]
pub fn classify_preview_error(err: &str) -> PreviewErrorKind {
    let low = err.trim().to_ascii_lowercase();
    if low.is_empty() {
        return PreviewErrorKind::TransportUnknown;
    }
    const PATTERNS: &[&str] = &[
        "http 403",
        "policy violation",
        "hnr obligation",
        "hit-and-run",
        "bonus-point",
        "bonus point",
        "pause this incomplete transfer",
        "protected tag",
        "protected category",
        "lock_dry_run",
        "lock_runtime_mutations",
        "dry_run is locked",
        "mutations are locked",
        "delete policy",
        "destructive delete disallowed",
        "staging is locked",
        "purge is locked",
    ];
    if PATTERNS.iter().any(|p| low.contains(p)) {
        PreviewErrorKind::PolicyProtected
    } else {
        PreviewErrorKind::TransportUnknown
    }
}

#[inline]
fn is_state_changing_method(method: &str) -> bool {
    method.eq_ignore_ascii_case("POST")
        || method.eq_ignore_ascii_case("PUT")
        || method.eq_ignore_ascii_case("PATCH")
        || method.eq_ignore_ascii_case("DELETE")
}

fn api_base_init(method: &str) -> Result<(RequestInit, Headers), ApiError> {
    let opts = RequestInit::new();
    opts.set_method(method);
    opts.set_mode(RequestMode::SameOrigin);
    opts.set_credentials(RequestCredentials::Include);
    if is_state_changing_method(method) {
        opts.set_referrer_policy(ReferrerPolicy::Origin);
    }

    let headers = Headers::new().map_err(|e| js_api_err(0, "headers error: ", &e))?;
    let _ = headers.set("Accept", "application/json");
    if let Some(tok) = get_token() {
        let _ = headers.set("Authorization", &crate::api::fmt_pre("Bearer ", &(tok)));
    }
    Ok((opts, headers))
}

/// A candidate token must be verified independently of any browser session.
pub async fn verify_access_token(token: &str) -> Result<Value, ApiError> {
    let (opts, headers) = api_base_init("GET")?;
    opts.set_credentials(RequestCredentials::Omit);
    headers
        .set("Authorization", &fmt_pre("Bearer ", &token))
        .map_err(|e| js_api_err(0, "invalid token: ", &e))?;
    api_send_req("/api/v1/auth/me", &opts, &headers).await
}

pub async fn api_req(method: &str, path: &str, body: Option<Value>) -> Result<Value, ApiError> {
    let (opts, headers) = api_base_init(method)?;
    if let Some(ref val) = body {
        let _ = headers.set("Content-Type", "application/json");
        let serialized = crate::json_lite::to_string(val).map_err(|e| ApiError {
            status: 0,
            message: e.to_string(),
        })?;
        opts.set_body(&JsValue::from_str(&serialized));
    }
    api_send_req(path, &opts, &headers).await
}

pub async fn api_post_form(path: &str, form: &web_sys::FormData) -> Result<Value, ApiError> {
    let (opts, headers) = api_base_init("POST")?;
    opts.set_body(form.as_ref());
    api_send_req(path, &opts, &headers).await
}

pub async fn api_download_file(path: &str, filename: &str) -> Result<(), ApiError> {
    let (opts, headers) = api_base_init("GET")?;
    let _ = headers.set("Accept", "*/*");
    opts.set_headers(&headers);
    let req = Request::new_with_str_and_init(path, &opts)
        .map_err(|e| js_api_err(0, "request error: ", &e))?;
    let resp_val = JsFuture::from(window().fetch_with_request(&req))
        .await
        .map_err(|e| js_api_err(0, "network error: ", &e))?;
    let resp: Response = resp_val.dyn_into().map_err(|_| ApiError {
        status: 0,
        message: "invalid fetch response".to_string(),
    })?;
    let status = resp.status();
    if !(200..300).contains(&status) {
        return Err(ApiError {
            status,
            message: cat_sus("Download failed (HTTP ", status as u64, ")"),
        });
    }
    let blob_p = resp
        .blob()
        .map_err(|e| js_api_err(status, "blob error: ", &e))?;
    let blob_val = JsFuture::from(blob_p)
        .await
        .map_err(|e| js_api_err(status, "blob read error: ", &e))?;
    let blob: web_sys::Blob = blob_val.dyn_into().map_err(|_| ApiError {
        status,
        message: "invalid blob".to_string(),
    })?;
    trigger_blob_download(&blob, filename);
    Ok(())
}

#[inline(never)]
pub fn spawn_req_res(
    method: &'static str,
    path: String,
    body: Option<Value>,
    on_done: Box<dyn FnOnce(Result<Value, ApiError>)>,
) {
    spawn_local(async move {
        let res = api_req(method, &path, body).await;
        on_done(res);
    });
}

#[inline(never)]
pub fn spawn_req_cb(
    app: crate::state::AppState,
    method: &'static str,
    path: String,
    body: Option<Value>,
    busy: Option<RwSignal<bool>>,
    err_prefix: &'static str,
    on_ok: Box<dyn FnOnce(Value)>,
) {
    if let Some(b) = busy {
        let _ = b.try_set(true);
    }
    spawn_req_res(
        method,
        path,
        body,
        Box::new(move |res| {
            if let Some(b) = busy {
                let _ = b.try_set(false);
            }
            match res {
                Ok(v) => on_ok(v),
                Err(e) => {
                    if !err_prefix.is_empty() {
                        app.toast("danger", crate::api::sbuf!(err_prefix, ": ", e));
                    }
                }
            }
        }),
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QbitFleetSummary {
    pub dl_bps: u64,
    pub ul_bps: u64,
    pub any_alt: bool,
    pub any_paused: bool,
}

pub fn parse_session_paused(ss: &Value) -> Option<bool> {
    if let Some(b) = ss.get("session_paused").and_then(Value::as_bool) {
        return Some(b);
    }
    match ss.get("session_state") {
        Some(Value::Bool(b)) => Some(*b),
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "paused" | "stopped" => Some(true),
            "running" | "active" | "resumed" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

pub fn summarize_qbit_fleet(instances: &[Value]) -> QbitFleetSummary {
    let mut s = QbitFleetSummary {
        dl_bps: 0,
        ul_bps: 0,
        any_alt: false,
        any_paused: false,
    };
    for inst in instances {
        if let Some(ss) = inst.get("server_state").filter(|v| v.is_object()) {
            s.dl_bps = s
                .dl_bps
                .saturating_add(i_field(ss, &["dl_info_speed"]).max(0) as u64);
            s.ul_bps = s
                .ul_bps
                .saturating_add(i_field(ss, &["up_info_speed"]).max(0) as u64);
            if b_field(ss, &["use_alt_speed_limits"]) {
                s.any_alt = true;
            }
            if parse_session_paused(ss) == Some(true) {
                s.any_paused = true;
            }
        }
    }
    s
}

#[inline(never)]
pub fn fetch_qbit_ip_audit(app: crate::state::AppState) {
    spawn_req_res(
        "GET",
        "/api/v1/qbit/fleet/ip-audit".to_string(),
        None,
        Box::new(move |res| match res {
            Ok(v) => {
                let _ = app.qbit_ip_audit_error.try_set(None);
                let _ = app.qbit_ip_audit.try_set(v);
            }
            Err(e) => {
                let _ = app.qbit_ip_audit_error.try_set(Some(e.to_string()));
            }
        }),
    );
}

#[inline(never)]
pub fn fetch_qbit_instances(app: crate::state::AppState) {
    spawn_req_res(
        "GET",
        "/api/v1/qbit/instances".to_string(),
        None,
        Box::new(move |res| match res {
            Ok(v) => {
                let _ = app.qbit_fleet_error.try_set(None);
                let list = arr_field(&v, &["instances"]).to_vec();
                let fleet = summarize_qbit_fleet(&list);
                let _ = app.qbit_session_paused.try_set(fleet.any_paused);
                if !list.is_empty() {
                    let _ = app.qbit_alt_speed.try_set(fleet.any_alt);
                    let _ = app.dl_rate_bps.try_set(fleet.dl_bps);
                    let _ = app.ul_rate_bps.try_set(fleet.ul_bps);
                    fetch_qbit_ip_audit(app);
                } else {
                    let _ = app.qbit_ip_audit.try_set(Value::Null);
                    let _ = app.qbit_ip_audit_error.try_set(None);
                }
                let _ = app.qbit_instances.try_set(list);
            }
            Err(e) => {
                let _ = app.qbit_fleet_error.try_set(Some(e.to_string()));
            }
        }),
    );
}

pub fn qbit_vpn_visual(vpn: &Value) -> (&'static str, String) {
    let health = s_field(vpn, &["health"]);
    let iface = s_field(vpn, &["configured_interface"]);
    let tag = if iface.is_empty() { "VPN" } else { iface };
    match health {
        "bound_connected" => ("ok", crate::api::fmt_suf(&(tag), " · Connected")),
        "bound_firewalled" => ("warn", crate::api::fmt_suf(&(tag), " · Firewalled")),
        "bound_disconnected" => ("danger", crate::api::fmt_suf(&(tag), " · Disconnected")),
        "interface_missing" => ("danger", crate::api::fmt_suf(&(tag), " · Missing")),
        "unbound" => ("info", "Any interface".to_string()),
        _ => {
            let cs = s_field(vpn, &["connection_status"]);
            match cs {
                "connected" => ("ok", "Connected".to_string()),
                "firewalled" => ("warn", "Firewalled".to_string()),
                "disconnected" => ("danger", "Disconnected".to_string()),
                _ => ("info", "VPN Unknown".to_string()),
            }
        }
    }
}

pub fn qbit_freshness_visual(fresh: &Value, reachable: bool) -> (&'static str, String) {
    let st = s_field(fresh, &["state"]);
    let age_secs = fresh
        .get("sync_age_ms")
        .and_then(Value::as_u64)
        .map(|ms| ms / 1000);
    if !reachable || st == "offline" {
        return ("danger", "Offline".to_string());
    }
    match st {
        "fresh" => (
            "ok",
            age_secs
                .map(|s| crate::api::fmt_wrap("Synced ", &(s), "s"))
                .unwrap_or_else(|| "Synced".to_string()),
        ),
        "stale" => (
            "warn",
            age_secs
                .map(|s| crate::api::fmt_wrap("Stale · ", &(s), "s"))
                .unwrap_or_else(|| "Stale".to_string()),
        ),
        "degraded" => ("warn", "Degraded".to_string()),
        _ => ("info", "Syncing".to_string()),
    }
}

pub async fn api_get(path: &str) -> Result<Value, ApiError> {
    api_req("GET", path, None).await
}

pub async fn api_post(path: &str, body: Value) -> Result<Value, ApiError> {
    api_req("POST", path, Some(body)).await
}

pub async fn api_patch(path: &str, body: Value) -> Result<Value, ApiError> {
    api_req("PATCH", path, Some(body)).await
}

pub async fn api_put(path: &str, body: Value) -> Result<Value, ApiError> {
    api_req("PUT", path, Some(body)).await
}

#[inline(never)]
pub fn sort_order_idx(
    len: usize,
    cmp: &mut dyn FnMut(usize, usize) -> std::cmp::Ordering,
) -> Vec<usize> {
    let mut order: Vec<usize> = (0..len).collect();
    if len < 2 {
        return order;
    }
    let mut buf = vec![0usize; len];
    let mut width = 1usize;
    while width < len {
        let mut lo = 0;
        while lo < len {
            let mid = (lo + width).min(len);
            let hi = (mid + width).min(len);
            let (mut i, mut j, mut k) = (lo, mid, lo);
            while i < mid && j < hi {
                if cmp(order[i], order[j]) != std::cmp::Ordering::Greater {
                    buf[k] = order[i];
                    i += 1;
                } else {
                    buf[k] = order[j];
                    j += 1;
                }
                k += 1;
            }
            while i < mid {
                buf[k] = order[i];
                i += 1;
                k += 1;
            }
            while j < hi {
                buf[k] = order[j];
                j += 1;
                k += 1;
            }
            lo = hi;
        }
        std::mem::swap(&mut order, &mut buf);
        width *= 2;
    }
    order
}

#[inline(never)]
pub fn apply_order_swaps(order: &[usize], swap: &mut dyn FnMut(usize, usize)) {
    let len = order.len();
    if len < 2 {
        return;
    }
    let mut at: Vec<usize> = (0..len).collect();
    let mut loc: Vec<usize> = (0..len).collect();
    for (dst, &want) in order.iter().enumerate() {
        let cur = loc[want];
        if cur != dst {
            swap(dst, cur);
            let displaced = at[dst];
            at[dst] = want;
            loc[want] = dst;
            at[cur] = displaced;
            loc[displaced] = cur;
        }
    }
}

#[inline]
pub fn sort_slice<T: Ord>(s: &mut [T]) {
    let order = sort_order_idx(s.len(), &mut |a, b| s[a].cmp(&s[b]));
    apply_order_swaps(&order, &mut |a, b| s.swap(a, b));
}

#[inline]
pub fn sort_slice_by<T>(s: &mut [T], mut cmp: impl FnMut(&T, &T) -> std::cmp::Ordering) {
    let order = sort_order_idx(s.len(), &mut |a, b| cmp(&s[a], &s[b]));
    apply_order_swaps(&order, &mut |a, b| s.swap(a, b));
}

#[inline]
pub fn sort_slice_by_key<T, K: Ord>(s: &mut [T], mut key: impl FnMut(&T) -> K) {
    let keys: Vec<K> = s.iter().map(&mut key).collect();
    let order = sort_order_idx(s.len(), &mut |a, b| keys[a].cmp(&keys[b]));
    apply_order_swaps(&order, &mut |a, b| s.swap(a, b));
}

#[inline(never)]
pub fn spawn_mutation(
    app: crate::state::AppState,
    method: &'static str,
    path: String,
    body: Option<Value>,
    ok_msg: &'static str,
    tick: Option<RwSignal<u64>>,
) {
    spawn_req_res(
        method,
        path,
        body,
        Box::new(move |res| match res {
            Ok(_) => {
                app.toast("ok", ok_msg);
                if let Some(t) = tick {
                    let _ = t.try_update(|n| *n += 1);
                } else {
                    app.trigger_refresh();
                }
            }
            Err(e) => app.toast("danger", e.to_string()),
        }),
    );
}

fn diagnostic_area(path: &str) -> &'static str {
    let Some(path) = path.strip_prefix("/api/v1/") else {
        return if path.starts_with("/media/") {
            "media"
        } else {
            "other"
        };
    };
    match path.split(['/', '?', '#']).next().unwrap_or("") {
        "library" => "library",
        "settings" => "settings",
        "profiles" => "profiles",
        "search" => "search",
        "requests" => "requests",
        "indexers" => "indexers",
        "guardian" => "guardian",
        "transfers" => "transfers",
        "clients" => "clients",
        "swarm" => "swarm",
        "livetv" => "livetv",
        "plex" => "plex",
        "notifications" => "notifications",
        "automation" => "automation",
        "postprocess" => "postprocess",
        "horizon" => "horizon",
        "onboarding" => "onboarding",
        "status" => "status",
        "modules" => "modules",
        "racer" => "racer",
        "usenet" => "usenet",
        "auth" => "auth",
        "assistant" => "assistant",
        "storage" => "storage",
        _ => "other",
    }
}

thread_local! {
    static ADMIN_SHELL_ACTIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Only a signed-in administrator may submit client diagnostics. In particular,
/// reporting a household member's failed request would generate another 403.
pub(crate) fn enable_admin_diagnostics() {
    ADMIN_SHELL_ACTIVE.set(true);
    leptos::prelude::on_cleanup(|| ADMIN_SHELL_ACTIVE.set(false));
}

#[inline(never)]
fn report_client_error(path: &str, status: u16) {
    if !ADMIN_SHELL_ACTIVE.get() {
        return;
    }
    // Never submit an item path, query, server reply or credential as telemetry.
    let tab = diagnostic_area(path);
    let message = format!("HTTP {status}");
    spawn_req_res(
        "POST",
        "/api/v1/web/telemetry/client-error".to_string(),
        Some(crate::json_lite::json!({
            "severity": "error",
            "kind": "wasm_ui_error",
            "source": "monarr-ui",
            "tab": tab,
            "message": message,
        })),
        Box::new(|_| {}),
    );
}

// ---- WebSocket Events Stream ----

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum WsDeferReason {
    #[default]
    None,
    Hidden,
    Offline,
    AuthPaused,
}

#[derive(Default)]
struct WsController {
    gen: u64,
    active: bool,
    attempt: u32,
    opened: bool,
    defer_reason: WsDeferReason,
    ws: Option<WebSocket>,
    retry_timer: Option<i32>,
    countdown_timer: Option<i32>,
    stable_timer: Option<i32>,
    retry_cb: Option<Closure<dyn FnMut()>>,
    countdown_cb: Option<Closure<dyn FnMut()>>,
    stable_cb: Option<Closure<dyn FnMut()>>,
    ws_onopen: Option<Closure<dyn FnMut()>>,
    ws_onmsg: Option<Closure<dyn FnMut(MessageEvent)>>,
    ws_onclose: Option<Closure<dyn FnMut(CloseEvent)>>,
    listeners_bound: bool,
    app: Option<AppState>,
    on_event: Option<Rc<dyn Fn(Value)>>,
}

impl WsController {
    fn clear_timers(&mut self) {
        let w = window();
        if let Some(id) = self.retry_timer.take() {
            w.clear_timeout_with_handle(id);
        }
        if let Some(id) = self.countdown_timer.take() {
            w.clear_interval_with_handle(id);
        }
        if let Some(id) = self.stable_timer.take() {
            w.clear_timeout_with_handle(id);
        }
        self.retry_cb = None;
        self.countdown_cb = None;
        self.stable_cb = None;
    }

    fn close_socket(&mut self) {
        if let Some(ws) = self.ws.take() {
            ws.set_onopen(None);
            ws.set_onmessage(None);
            ws.set_onerror(None);
            ws.set_onclose(None);
            let _ = ws.close();
        }
        self.ws_onopen = None;
        self.ws_onmsg = None;
        self.ws_onclose = None;
        let _ = js_sys::Reflect::set(&window(), &JsValue::from_str("__monarrWs"), &JsValue::NULL);
    }
}

thread_local! {
    static WS_CTRL: RefCell<WsController> = RefCell::new(WsController::default());
}

pub fn compute_ws_backoff_ms(attempt: u32, unit_rand: f64) -> u32 {
    const SCHEDULE_MS: [u32; 6] = [1000, 2000, 4000, 8000, 16000, 30000];
    let base = SCHEDULE_MS[(attempt as usize).min(SCHEDULE_MS.len() - 1)] as f64;
    let r = unit_rand.clamp(0.0, 0.999_999);
    let jitter = 0.75 + r * 0.5;
    ((base * jitter).round() as u32).clamp(750, 37_500)
}

pub fn parse_retry_after_header(val: &str) -> Option<u32> {
    let secs = val.trim().parse::<u32>().ok()?;
    Some(secs.clamp(1, 3600))
}

fn is_ws_online() -> bool {
    window().navigator().on_line()
}

fn is_ws_gen_live(gen: u64) -> bool {
    WS_CTRL.with(|c| {
        let c = c.borrow();
        c.active && c.gen == gen
    })
}

fn halt_ws_auth_paused(gen: u64) {
    let app = WS_CTRL.with(|c| {
        let mut c = c.borrow_mut();
        if c.gen != gen {
            return None;
        }
        c.gen = c.gen.wrapping_add(1);
        c.active = false;
        c.attempt = 0;
        c.opened = false;
        c.defer_reason = WsDeferReason::AuthPaused;
        c.clear_timers();
        c.close_socket();
        c.app
    });
    if let Some(app) = app {
        app.ws_state.set(WsConnState::AuthPaused);
    }
}

fn mark_ws_offline(gen: u64) {
    let app = WS_CTRL.with(|c| {
        let mut c = c.borrow_mut();
        if !c.active || c.gen != gen {
            return None;
        }
        c.gen = c.gen.wrapping_add(1);
        c.opened = false;
        c.defer_reason = WsDeferReason::Offline;
        c.clear_timers();
        c.close_socket();
        c.app
    });
    if let Some(app) = app {
        app.ws_state.set(WsConnState::Offline);
    }
}

fn bind_ws_global_listeners() {
    let already = WS_CTRL.with(|c| {
        let mut c = c.borrow_mut();
        if c.listeners_bound {
            true
        } else {
            c.listeners_bound = true;
            false
        }
    });
    if already {
        return;
    }

    let on_offline = Closure::<dyn FnMut()>::new(move || {
        let app = WS_CTRL.with(|c| {
            let mut c = c.borrow_mut();
            if !c.active {
                return None;
            }
            c.gen = c.gen.wrapping_add(1);
            let was_open = std::mem::take(&mut c.opened);
            c.defer_reason = WsDeferReason::Offline;
            c.clear_timers();
            c.close_socket();
            c.app.map(|app| (app, was_open))
        });
        if let Some((app, was_open)) = app {
            // Closing the socket here skips its close handler, which notes this.
            if was_open {
                app.ws_last_live_ms.set(Some(js_sys::Date::now()));
            }
            app.ws_state.set(WsConnState::Offline);
        }
    });
    let _ =
        window().add_event_listener_with_callback("offline", on_offline.as_ref().unchecked_ref());
    on_offline.forget();

    let on_online = Closure::<dyn FnMut()>::new(move || {
        let should_resume = WS_CTRL.with(|c| {
            let mut c = c.borrow_mut();
            if !c.active || c.defer_reason == WsDeferReason::AuthPaused {
                return false;
            }
            c.attempt = 0;
            c.defer_reason = WsDeferReason::None;
            true
        });
        if should_resume {
            trigger_events_ws_connect();
        }
    });
    let _ = window().add_event_listener_with_callback("online", on_online.as_ref().unchecked_ref());
    on_online.forget();

    let on_vis = Closure::<dyn FnMut()>::new(move || {
        if !document_is_visible() {
            let app = WS_CTRL.with(|c| {
                let mut c = c.borrow_mut();
                if !c.active || c.ws.is_some() || c.retry_timer.is_none() {
                    return None;
                }
                c.clear_timers();
                c.defer_reason = WsDeferReason::Hidden;
                c.app
            });
            if let Some(app) = app {
                app.ws_state.set(WsConnState::Stopped);
            }
            return;
        }
        let should_resume = WS_CTRL.with(|c| {
            let mut c = c.borrow_mut();
            if !c.active || c.defer_reason != WsDeferReason::Hidden {
                return false;
            }
            c.defer_reason = WsDeferReason::None;
            true
        });
        if should_resume {
            trigger_events_ws_connect();
        }
    });
    let _ = document()
        .add_event_listener_with_callback("visibilitychange", on_vis.as_ref().unchecked_ref());
    on_vis.forget();
}

enum WsTicketResult {
    Ticket(String),
    AuthDenied,
    RateLimited(u32),
    RetryLater,
}

enum WsAuthMeProbe {
    Authenticated,
    Unauthenticated,
    RateLimited(u32),
    RetryLater,
}

async fn request_ws_ticket(scope: &str) -> WsTicketResult {
    let Ok((opts, headers)) = api_base_init("POST") else {
        return WsTicketResult::RetryLater;
    };
    let _ = headers.set("Content-Type", "application/json");
    let body = crate::json_lite::json!({ "scope": scope }).to_string();
    opts.set_body(&JsValue::from_str(&body));
    opts.set_headers(&headers);
    let Ok(req) = Request::new_with_str_and_init("/api/v1/auth/ws-ticket", &opts) else {
        return WsTicketResult::RetryLater;
    };
    let Ok(resp_val) = JsFuture::from(window().fetch_with_request(&req)).await else {
        return WsTicketResult::RetryLater;
    };
    let Ok(resp) = resp_val.dyn_into::<Response>() else {
        return WsTicketResult::RetryLater;
    };
    let status = resp.status();
    if status == 401 || status == 403 {
        return WsTicketResult::AuthDenied;
    }
    let retry_hdr = resp
        .headers()
        .get("retry-after")
        .ok()
        .flatten()
        .and_then(|v| parse_retry_after_header(&v));
    let text = match resp.text() {
        Ok(p) => JsFuture::from(p)
            .await
            .ok()
            .and_then(|v| v.as_string())
            .unwrap_or_default(),
        Err(_) => String::new(),
    };
    let parsed: Value = crate::json_lite::from_str(&text).unwrap_or(Value::Null);
    if status == 429 {
        let body_secs = parsed
            .get("retry_after_secs")
            .and_then(|x| x.as_u64())
            .map(|n| (n as u32).clamp(1, 3600));
        return WsTicketResult::RateLimited(retry_hdr.or(body_secs).unwrap_or(15));
    }
    if !(200..300).contains(&status) {
        return WsTicketResult::RetryLater;
    }
    let ticket = s_field(&parsed, &["ticket", "ws_ticket"]).to_string();
    if ticket.is_empty() {
        WsTicketResult::RetryLater
    } else {
        WsTicketResult::Ticket(ticket)
    }
}

async fn probe_ws_auth_me() -> WsAuthMeProbe {
    let Ok((opts, headers)) = api_base_init("GET") else {
        return WsAuthMeProbe::RetryLater;
    };
    opts.set_headers(&headers);
    let Ok(req) = Request::new_with_str_and_init("/api/v1/auth/me", &opts) else {
        return WsAuthMeProbe::RetryLater;
    };
    let Ok(resp_val) = JsFuture::from(window().fetch_with_request(&req)).await else {
        return WsAuthMeProbe::RetryLater;
    };
    let Ok(resp) = resp_val.dyn_into::<Response>() else {
        return WsAuthMeProbe::RetryLater;
    };
    let status = resp.status();
    if status == 401 || status == 403 {
        return WsAuthMeProbe::Unauthenticated;
    }
    if status == 429 {
        let secs = resp
            .headers()
            .get("retry-after")
            .ok()
            .flatten()
            .and_then(|v| parse_retry_after_header(&v))
            .unwrap_or(15);
        return WsAuthMeProbe::RateLimited(secs);
    }
    if !(200..300).contains(&status) {
        return WsAuthMeProbe::RetryLater;
    }
    let text = match resp.text() {
        Ok(p) => JsFuture::from(p)
            .await
            .ok()
            .and_then(|v| v.as_string())
            .unwrap_or_default(),
        Err(_) => return WsAuthMeProbe::RetryLater,
    };
    let Ok(v) = crate::json_lite::from_str(&text) else {
        return WsAuthMeProbe::RetryLater;
    };
    let auth_req = v
        .get("auth_required")
        .and_then(|x| x.as_bool())
        .unwrap_or(true);
    let authed = b_field(&v, &["authenticated"]) || !auth_req;
    if authed {
        WsAuthMeProbe::Authenticated
    } else {
        WsAuthMeProbe::Unauthenticated
    }
}

fn start_ws_countdown_tick(my_gen: u64, attempt_opt: Option<u32>, retry_secs: u32) {
    if retry_secs <= 1 || !is_ws_gen_live(my_gen) {
        return;
    }
    let mut remaining = retry_secs;
    let tick_cb = Closure::<dyn FnMut()>::new(move || {
        if !is_ws_gen_live(my_gen) {
            return;
        }
        if !document_is_visible() {
            let app = WS_CTRL.with(|c| {
                let mut c = c.borrow_mut();
                if !c.active || c.gen != my_gen {
                    return None;
                }
                c.clear_timers();
                c.defer_reason = WsDeferReason::Hidden;
                c.app
            });
            if let Some(app) = app {
                app.ws_state.set(WsConnState::Stopped);
            }
            return;
        }
        remaining = remaining.saturating_sub(1);
        let app = WS_CTRL.with(|c| {
            let mut c = c.borrow_mut();
            if remaining <= 1 {
                if let Some(id) = c.countdown_timer.take() {
                    window().clear_interval_with_handle(id);
                }
            }
            c.app
        });
        if remaining >= 1 {
            if let Some(app) = app {
                if let Some(attempt) = attempt_opt {
                    app.ws_state.set(WsConnState::Reconnecting {
                        attempt,
                        retry_secs: remaining,
                    });
                } else {
                    app.ws_state.set(WsConnState::RateLimited {
                        retry_after_secs: remaining,
                    });
                }
            }
        }
    });
    if let Ok(id) = window().set_interval_with_callback_and_timeout_and_arguments_0(
        tick_cb.as_ref().unchecked_ref(),
        1000,
    ) {
        WS_CTRL.with(|c| {
            let mut c = c.borrow_mut();
            if c.active && c.gen == my_gen {
                c.countdown_timer = Some(id);
                c.countdown_cb = Some(tick_cb);
            } else {
                window().clear_interval_with_handle(id);
            }
        });
    }
}

fn schedule_ws_delay(my_gen: u64, delay_ms: u32, attempt_opt: Option<u32>) {
    let app = match WS_CTRL.with(|c| {
        let mut c = c.borrow_mut();
        if !c.active || c.gen != my_gen {
            return None;
        }
        c.clear_timers();
        c.app
    }) {
        Some(a) => a,
        None => return,
    };

    let auth = app.auth.get_untracked();
    if !auth.unlocked || !auth.is_admin {
        stop_events_ws(app);
        return;
    }
    if !is_ws_online() {
        mark_ws_offline(my_gen);
        return;
    }
    if !document_is_visible() {
        WS_CTRL.with(|c| {
            let mut c = c.borrow_mut();
            if c.active && c.gen == my_gen {
                c.defer_reason = WsDeferReason::Hidden;
            }
        });
        app.ws_state.set(WsConnState::Stopped);
        return;
    }

    let retry_secs = delay_ms.div_ceil(1000).max(1);
    if let Some(attempt) = attempt_opt {
        app.ws_state.set(WsConnState::Reconnecting {
            attempt,
            retry_secs,
        });
    } else {
        app.ws_state.set(WsConnState::RateLimited {
            retry_after_secs: retry_secs,
        });
    }
    start_ws_countdown_tick(my_gen, attempt_opt, retry_secs);

    let cb = Closure::<dyn FnMut()>::new(move || {
        if !is_ws_gen_live(my_gen) {
            return;
        }
        if !document_is_visible() {
            let app = WS_CTRL.with(|c| {
                let mut c = c.borrow_mut();
                c.clear_timers();
                c.defer_reason = WsDeferReason::Hidden;
                c.app
            });
            if let Some(app) = app {
                app.ws_state.set(WsConnState::Stopped);
            }
            return;
        }
        trigger_events_ws_connect();
    });
    if let Ok(id) = window().set_timeout_with_callback_and_timeout_and_arguments_0(
        cb.as_ref().unchecked_ref(),
        delay_ms as i32,
    ) {
        WS_CTRL.with(|c| {
            let mut c = c.borrow_mut();
            if c.active && c.gen == my_gen {
                c.retry_timer = Some(id);
                c.retry_cb = Some(cb);
            } else {
                window().clear_timeout_with_handle(id);
            }
        });
    }
}

fn schedule_ws_backoff(my_gen: u64) {
    let attempt = WS_CTRL.with(|c| {
        let mut c = c.borrow_mut();
        if !c.active || c.gen != my_gen {
            return None;
        }
        let a = c.attempt;
        c.attempt = c.attempt.saturating_add(1);
        Some(a)
    });
    if let Some(attempt) = attempt {
        let delay_ms = compute_ws_backoff_ms(attempt, js_sys::Math::random());
        schedule_ws_delay(my_gen, delay_ms, Some(attempt));
    }
}

fn schedule_ws_rate_limited(my_gen: u64, retry_secs: u32) {
    let secs = retry_secs.clamp(1, 3600);
    schedule_ws_delay(my_gen, secs * 1000, None);
}

fn open_events_socket(my_gen: u64, url: &str, used_ticket: bool) {
    let (app, on_event) = WS_CTRL.with(|c| {
        let c = c.borrow();
        if !c.active || c.gen != my_gen {
            return (None, None);
        }
        (c.app, c.on_event.clone())
    });
    let (Some(app), Some(on_event)) = (app, on_event) else {
        return;
    };
    let auth = app.auth.get_untracked();
    if !auth.unlocked || !auth.is_admin {
        stop_events_ws(app);
        return;
    }
    if !is_ws_online() {
        mark_ws_offline(my_gen);
        return;
    }

    let Ok(ws) = WebSocket::new(url) else {
        schedule_ws_backoff(my_gen);
        return;
    };

    WS_CTRL.with(|c| {
        let mut c = c.borrow_mut();
        if c.active && c.gen == my_gen {
            c.opened = false;
            c.ws = Some(ws.clone());
        }
    });

    let ws_ref_open = ws.clone();
    let onopen = Closure::<dyn FnMut()>::new(move || {
        if !is_ws_gen_live(my_gen) {
            let _ = ws_ref_open.close();
            return;
        }
        WS_CTRL.with(|c| {
            let mut c = c.borrow_mut();
            if c.active && c.gen == my_gen {
                c.opened = true;
            }
        });
        app.ws_last_live_ms.set(Some(js_sys::Date::now()));
        app.ws_state.set(WsConnState::Live);

        let stable_cb = Closure::<dyn FnMut()>::new(move || {
            WS_CTRL.with(|c| {
                let mut c = c.borrow_mut();
                if c.active && c.gen == my_gen && c.opened {
                    c.attempt = 0;
                    c.stable_timer = None;
                }
            });
        });
        if let Ok(id) = window().set_timeout_with_callback_and_timeout_and_arguments_0(
            stable_cb.as_ref().unchecked_ref(),
            3000,
        ) {
            WS_CTRL.with(|c| {
                let mut c = c.borrow_mut();
                if c.active && c.gen == my_gen {
                    c.stable_timer = Some(id);
                    c.stable_cb = Some(stable_cb);
                } else {
                    window().clear_timeout_with_handle(id);
                }
            });
        }
    });
    ws.set_onopen(Some(onopen.as_ref().unchecked_ref()));

    let onmsg = Closure::<dyn FnMut(MessageEvent)>::new(move |ev: MessageEvent| {
        if !is_ws_gen_live(my_gen) {
            return;
        }
        if let Some(txt) = ev.data().as_string() {
            if let Ok(val) = crate::json_lite::from_str(&txt) {
                on_event(val);
            }
        }
    });
    ws.set_onmessage(Some(onmsg.as_ref().unchecked_ref()));

    let onclose = Closure::<dyn FnMut(CloseEvent)>::new(move |ev: CloseEvent| {
        let was_opened = WS_CTRL.with(|c| {
            let mut c = c.borrow_mut();
            if !c.active || c.gen != my_gen {
                return None;
            }
            c.clear_timers();
            if let Some(old) = c.ws.take() {
                old.set_onopen(None);
                old.set_onmessage(None);
                old.set_onerror(None);
                old.set_onclose(None);
            }
            Some(c.opened)
        });
        let Some(was_opened) = was_opened else {
            return;
        };
        if !app.auth.get_untracked().unlocked {
            stop_events_ws(app);
            return;
        }
        if was_opened {
            app.ws_last_live_ms.set(Some(js_sys::Date::now()));
        }
        if !is_ws_online() {
            mark_ws_offline(my_gen);
            return;
        }
        if matches!(ev.code(), 4401 | 4403 | 1008) {
            halt_ws_auth_paused(my_gen);
            return;
        }
        if !was_opened && !used_ticket && get_token().is_none() {
            spawn_local(async move {
                let res = probe_ws_auth_me().await;
                if !is_ws_gen_live(my_gen) {
                    return;
                }
                match res {
                    WsAuthMeProbe::Unauthenticated => halt_ws_auth_paused(my_gen),
                    WsAuthMeProbe::RateLimited(secs) => schedule_ws_rate_limited(my_gen, secs),
                    WsAuthMeProbe::Authenticated | WsAuthMeProbe::RetryLater => {
                        if !is_ws_online() {
                            mark_ws_offline(my_gen);
                        } else {
                            schedule_ws_backoff(my_gen);
                        }
                    }
                }
            });
            return;
        }
        schedule_ws_backoff(my_gen);
    });
    ws.set_onclose(Some(onclose.as_ref().unchecked_ref()));
    WS_CTRL.with(|c| {
        let mut c = c.borrow_mut();
        if c.active && c.gen == my_gen {
            c.ws_onopen = Some(onopen);
            c.ws_onmsg = Some(onmsg);
            c.ws_onclose = Some(onclose);
        } else {
            ws.set_onopen(None);
            ws.set_onmessage(None);
            ws.set_onclose(None);
            let _ = ws.close();
        }
    });

    let _ = js_sys::Reflect::set(&window(), &JsValue::from_str("__monarrWs"), &ws);
}

fn trigger_events_ws_connect() {
    let prep = WS_CTRL.with(|c| {
        let mut c = c.borrow_mut();
        c.gen = c.gen.wrapping_add(1);
        let my_gen = c.gen;
        c.clear_timers();
        c.close_socket();
        c.opened = false;
        if !c.active {
            return (my_gen, None);
        }
        (my_gen, c.app)
    });
    let (my_gen, Some(app)) = prep else {
        return;
    };

    let auth = app.auth.get_untracked();
    if !auth.unlocked || !auth.is_admin {
        stop_events_ws(app);
        return;
    }
    if !is_ws_online() {
        WS_CTRL.with(|c| {
            let mut c = c.borrow_mut();
            if c.gen == my_gen {
                c.defer_reason = WsDeferReason::Offline;
            }
        });
        app.ws_state.set(WsConnState::Offline);
        return;
    }
    if !document_is_visible() {
        WS_CTRL.with(|c| {
            let mut c = c.borrow_mut();
            if c.gen == my_gen {
                c.defer_reason = WsDeferReason::Hidden;
            }
        });
        app.ws_state.set(WsConnState::Stopped);
        return;
    }

    WS_CTRL.with(|c| {
        let mut c = c.borrow_mut();
        if c.gen == my_gen {
            c.defer_reason = WsDeferReason::None;
        }
    });
    app.ws_state.set(WsConnState::Connecting);

    let loc = window().location();
    let proto = if loc.protocol().unwrap_or_default() == "https:" {
        "wss:"
    } else {
        "ws:"
    };
    let host = loc.host().unwrap_or_else(|_| "127.0.0.1:8787".to_string());
    let base_ws = cat2(proto, &cat2("//", &cat2(&host, "/ws/events")));

    if get_token().is_some() {
        spawn_local(async move {
            let ticket_res = request_ws_ticket("events").await;
            if !is_ws_gen_live(my_gen) {
                return;
            }
            if !app.auth.get_untracked().unlocked {
                stop_events_ws(app);
                return;
            }
            match ticket_res {
                WsTicketResult::Ticket(ticket) => {
                    let ws_url = cat2(&base_ws, &cat2("?ticket=", &url_encode(&ticket)));
                    open_events_socket(my_gen, &ws_url, true);
                }
                WsTicketResult::AuthDenied => halt_ws_auth_paused(my_gen),
                WsTicketResult::RateLimited(secs) => schedule_ws_rate_limited(my_gen, secs),
                WsTicketResult::RetryLater => {
                    if !is_ws_online() {
                        mark_ws_offline(my_gen);
                    } else {
                        schedule_ws_backoff(my_gen);
                    }
                }
            }
        });
    } else {
        open_events_socket(my_gen, &base_ws, false);
    }
}

pub fn start_events_ws(app: AppState, on_event: impl Fn(Value) + 'static) {
    bind_ws_global_listeners();
    let cb: Rc<dyn Fn(Value)> = Rc::new(on_event);
    WS_CTRL.with(|c| {
        let mut c = c.borrow_mut();
        c.app = Some(app);
        c.on_event = Some(cb);
        c.active = true;
        c.attempt = 0;
        c.defer_reason = WsDeferReason::None;
    });
    trigger_events_ws_connect();
}

pub fn stop_events_ws(app: AppState) {
    WS_CTRL.with(|c| {
        let mut c = c.borrow_mut();
        c.gen = c.gen.wrapping_add(1);
        c.active = false;
        c.attempt = 0;
        c.opened = false;
        c.defer_reason = WsDeferReason::None;
        c.clear_timers();
        c.close_socket();
        c.app = Some(app);
    });
    app.ws_state.set(WsConnState::Stopped);
}

pub fn reconnect_events_ws(app: AppState) {
    bind_ws_global_listeners();
    let has_cb = WS_CTRL.with(|c| {
        let mut c = c.borrow_mut();
        c.app = Some(app);
        if c.on_event.is_none() {
            return false;
        }
        c.active = true;
        c.attempt = 0;
        c.defer_reason = WsDeferReason::None;
        true
    });
    if has_cb {
        trigger_events_ws_connect();
    }
}

// ---- Swarm Globe JS Engine Bridge ----

pub fn globe_mount(hash: Option<&str>, backend: Option<&str>) {
    let w = window();
    if let Ok(globe) = js_sys::Reflect::get(&w, &JsValue::from_str("MonarrGlobe")) {
        if !globe.is_undefined() && !globe.is_null() {
            if let Some(b) = backend {
                let _ = js_sys::Reflect::set(
                    &globe,
                    &JsValue::from_str("backendFilter"),
                    &JsValue::from_str(b),
                );
            }
            if let Ok(mount_fn) = js_sys::Reflect::get(&globe, &JsValue::from_str("mount")) {
                if let Some(f) = mount_fn.dyn_ref::<js_sys::Function>() {
                    let arg = match hash {
                        Some(h) if !h.is_empty() => JsValue::from_str(h),
                        _ => JsValue::NULL,
                    };
                    let _ = f.call1(&globe, &arg);
                }
            }
        }
    }
}

pub fn globe_pause() {
    let w = window();
    if let Ok(globe) = js_sys::Reflect::get(&w, &JsValue::from_str("MonarrGlobe")) {
        if let Ok(pause_fn) = js_sys::Reflect::get(&globe, &JsValue::from_str("pause")) {
            if let Some(f) = pause_fn.dyn_ref::<js_sys::Function>() {
                let _ = f.call0(&globe);
            }
        }
    }
}

pub fn globe_disconnect() {
    let w = window();
    if let Ok(globe) = js_sys::Reflect::get(&w, &JsValue::from_str("MonarrGlobe")) {
        if let Ok(disc_fn) = js_sys::Reflect::get(&globe, &JsValue::from_str("disconnect")) {
            if let Some(f) = disc_fn.dyn_ref::<js_sys::Function>() {
                let _ = f.call0(&globe);
            }
        }
    }
}

pub fn register_leave_globe(cb: impl Fn() + 'static) {
    let closure = Closure::<dyn FnMut()>::new(cb);
    let _ = js_sys::Reflect::set(
        &window(),
        &JsValue::from_str("leaveGlobe"),
        closure.as_ref().unchecked_ref(),
    );
    closure.forget();
}

/// Fallback clipboard copy via temporary off-screen `<textarea>` and
/// `document.execCommand('copy')` for non-HTTPS LAN origins or rejected async writes.
#[allow(deprecated)]
fn exec_command_copy(text: &str) -> bool {
    let doc = document();
    let Ok(el) = doc.create_element("textarea") else {
        return false;
    };
    let Ok(ta) = el.dyn_into::<web_sys::HtmlTextAreaElement>() else {
        return false;
    };
    ta.set_value(text);
    let _ = ta.set_attribute("readonly", "");
    let _ = ta.set_attribute("aria-hidden", "true");
    let html_el: &web_sys::HtmlElement = ta.as_ref();
    let st = html_el.style();
    let _ = st.set_property("position", "fixed");
    let _ = st.set_property("left", "-9999px");
    let _ = st.set_property("top", "0");
    let _ = st.set_property("opacity", "0");
    let _ = st.set_property("pointer-events", "none");

    let prev_focus = doc.active_element();
    let Some(body) = doc.body() else {
        return false;
    };
    if body.append_child(&ta).is_err() {
        return false;
    }
    let _ = ta.focus();
    ta.select();
    let _ = ta.set_selection_range(0, u32::MAX);
    let ok = doc
        .dyn_ref::<web_sys::HtmlDocument>()
        .and_then(|hd| hd.exec_command("copy").ok())
        .unwrap_or(false);
    ta.remove();
    if let Some(prev) = prev_focus.and_then(|el| el.dyn_into::<web_sys::HtmlElement>().ok()) {
        let _ = prev.focus();
    }
    ok
}

/// Copies `text` to the clipboard without throwing on non-secure HTTP LAN origins
/// or leaking unhandled Promise rejections, showing `ok_msg` only when copy succeeds.
pub fn copy_to_clipboard(app: AppState, text: impl Into<String>, ok_msg: impl Into<String>) {
    if !app.current_session() || app.incognito.get_untracked() {
        app.toast("warn", "Copying is off in Private mode.");
        return;
    }
    let text = text.into();
    let ok_msg = ok_msg.into();
    let nav = window().navigator();
    if let Ok(clip_val) = js_sys::Reflect::get(&nav, &JsValue::from_str("clipboard")) {
        if !clip_val.is_undefined() && !clip_val.is_null() {
            if let Ok(wt) = js_sys::Reflect::get(&clip_val, &JsValue::from_str("writeText")) {
                if wt.is_function() {
                    if let Ok(clipboard) = clip_val.dyn_into::<web_sys::Clipboard>() {
                        let promise = clipboard.write_text(&text);
                        spawn_local(async move {
                            let result = JsFuture::from(promise).await;
                            if !app.current_session() || app.incognito.get_untracked() {
                                return;
                            }
                            match result {
                                Ok(_) => app.toast("ok", ok_msg),
                                Err(_) => {
                                    if exec_command_copy(&text) {
                                        app.toast("ok", ok_msg);
                                    } else {
                                        app.toast(
                                            "warn",
                                            "Copy to clipboard failed (window unfocused or blocked) — copy manually",
                                        );
                                    }
                                }
                            }
                        });
                        return;
                    }
                }
            }
        }
    }
    if exec_command_copy(&text) {
        app.toast("ok", ok_msg);
    } else {
        app.toast(
            "warn",
            "Clipboard unavailable on this origin — copy manually",
        );
    }
}

fn trigger_blob_download(blob: &web_sys::Blob, filename: &str) {
    if let Ok(url) = web_sys::Url::create_object_url_with_blob(blob) {
        if let Ok(el) = document().create_element("a") {
            if let Ok(a) = el.dyn_into::<web_sys::HtmlAnchorElement>() {
                a.set_href(&url);
                a.set_download(filename);
                a.click();
            }
        }
        let _ = web_sys::Url::revoke_object_url(&url);
    }
}

pub fn download_text_file(filename: &str, mime: &str, content: &str) {
    let arr = js_sys::Array::new();
    arr.push(&JsValue::from_str(content));
    let bag = web_sys::BlobPropertyBag::new();
    bag.set_type(mime);
    if let Ok(blob) = web_sys::Blob::new_with_str_sequence_and_options(&arr, &bag) {
        trigger_blob_download(&blob, filename);
    }
}

// ---- JSON Field & Formatting Helpers ----

pub fn s_field<'a>(v: &'a Value, keys: &[&str]) -> &'a str {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(|x| x.as_str()) {
            return s;
        }
    }
    ""
}

pub fn i_field(v: &Value, keys: &[&str]) -> i64 {
    for k in keys {
        if let Some(n) = v.get(*k).and_then(|x| x.as_i64()) {
            return n;
        }
        if let Some(n) = v.get(*k).and_then(|x| x.as_u64()) {
            return n as i64;
        }
        if let Some(n) = v.get(*k).and_then(|x| x.as_f64()) {
            return n as i64;
        }
    }
    0
}

pub fn f_field(v: &Value, keys: &[&str]) -> f64 {
    for k in keys {
        if let Some(n) = v.get(*k).and_then(|x| x.as_f64()) {
            return n;
        }
    }
    0.0
}

pub fn b_field(v: &Value, keys: &[&str]) -> bool {
    for k in keys {
        if let Some(b) = v.get(*k).and_then(|x| x.as_bool()) {
            return b;
        }
    }
    false
}

pub fn arr_field<'a>(v: &'a Value, keys: &[&str]) -> &'a [Value] {
    if let Some(a) = v.as_array() {
        return a.as_slice();
    }
    for k in keys {
        if let Some(a) = v.get(*k).and_then(|x| x.as_array()) {
            return a.as_slice();
        }
    }
    &[]
}

#[inline(never)]
pub fn str_list(v: &Value, key: &str) -> Vec<String> {
    arr_field(v, &[key])
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

#[inline(never)]
pub fn join_arr_str(v: &Value, key: &str) -> String {
    let mut out = String::new();
    for x in arr_field(v, &[key]) {
        if let Some(s) = x.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            if !out.is_empty() {
                out.push_str(", ");
            }
            out.push_str(s);
        }
    }
    out
}

const UNCERTAIN_KWS: &[&str] = &[
    "unknown",
    "unavailable",
    "unverified",
    "ambiguous",
    "stale",
    "offline",
    "cannot verify",
    "missing",
    "timeout",
    "inventory",
    "uncertain",
    "mismatch",
    "multiple",
];

#[inline(never)]
pub fn is_uncertain_text(s: &str) -> bool {
    let low = s.to_ascii_lowercase();
    UNCERTAIN_KWS.iter().any(|kw| low.contains(kw))
}

pub fn strip_html_noise(raw: &str) -> String {
    let cleaned = raw
        .trim()
        .strip_prefix("bfont")
        .map(str::trim_start)
        .unwrap_or(raw.trim());
    let mut out = String::with_capacity(cleaned.len());
    let mut in_tag = false;
    for c in cleaned.chars() {
        if c == '<' {
            in_tag = true;
            continue;
        }
        if c == '>' {
            in_tag = false;
            continue;
        }
        if !in_tag {
            out.push(c);
        }
    }
    // Strip leading `color="#..."` attribute fragment if unbracketed (e.g., `bfont color="#666666"Shout Factory`)
    let mut s = out.trim().to_string();
    if let Some(rest) = s.strip_prefix("color=\"") {
        if let Some(end_q) = rest.find('"') {
            s = rest[end_q + 1..].trim().to_string();
        }
    }
    s
}

fn is_date_only(t: &str) -> bool {
    t.len() == 10
        && !t.contains('T')
        && !t.contains(':')
        && t.as_bytes().get(4) == Some(&b'-')
        && t.as_bytes().get(7) == Some(&b'-')
        && t.bytes()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
}

fn parse_local_date(t: &str) -> Option<(f64, js_sys::Date)> {
    if t.is_empty() || is_date_only(t) || (!t.contains('T') && !t.contains(':')) {
        return None;
    }
    let ms = js_sys::Date::parse(t);
    if ms.is_nan() {
        return None;
    }
    let d = js_sys::Date::new(&JsValue::from_f64(ms));
    Some((ms, d))
}

pub fn short_iso_time(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return String::new();
    }
    if is_date_only(t) {
        return t.to_string();
    }
    if !t.contains('T') && !t.contains(':') {
        return if t.len() >= 10
            && t.as_bytes().get(4) == Some(&b'-')
            && t.as_bytes().get(7) == Some(&b'-')
        {
            t[..10].to_string()
        } else {
            t.to_string()
        };
    }
    if let Some((_, d)) = parse_local_date(t) {
        return crate::api::sbuf!(
            crate::api::PadVal(&(d.get_full_year()), 4),
            "-",
            crate::api::PadVal(&(d.get_month() + 1), 2),
            "-",
            crate::api::PadVal(&(d.get_date()), 2),
            " ",
            crate::api::PadVal(&(d.get_hours()), 2),
            ":",
            crate::api::PadVal(&(d.get_minutes()), 2)
        );
    }
    if t.len() >= 16 && t.as_bytes().get(10) == Some(&b'T') {
        return crate::api::sbuf!(&t[..10], " ", &t[11..16]);
    }
    if t.len() >= 10 {
        return t[..10].to_string();
    }
    t.to_string()
}

pub fn format_local_time_parts(raw: &str) -> (String, String, String) {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let t = raw.trim();
    if t.is_empty() {
        return ("—".to_string(), String::new(), String::new());
    }
    if is_date_only(t) || (!t.contains('T') && !t.contains(':')) {
        return (
            String::new(),
            t.to_string(),
            crate::api::fmt_pre("Date: ", &(t)),
        );
    }
    let Some((ms, d)) = parse_local_date(t) else {
        return (String::new(), t.to_string(), t.to_string());
    };

    let now_ms = js_sys::Date::now();
    let diff_s = (now_ms - ms) / 1000.0;
    let relative_age = if diff_s >= 0.0 {
        let s = diff_s as u64;
        if s < 60 {
            "just now".to_string()
        } else if s < 3600 {
            crate::api::fmt_suf(&(s / 60), "m ago")
        } else if s < 86_400 {
            crate::api::fmt_suf(&(s / 3600), "h ago")
        } else if s < 86_400 * 30 {
            crate::api::fmt_suf(&(s / 86_400), "d ago")
        } else if s < 86_400 * 365 {
            crate::api::fmt_suf(&(s / (86_400 * 30)), "mo ago")
        } else {
            crate::api::fmt_suf(&(s / (86_400 * 365)), "y ago")
        }
    } else {
        let s = (-diff_s) as u64;
        if s < 60 {
            "in <1m".to_string()
        } else if s < 3600 {
            crate::api::fmt_wrap("in ", &(s / 60), "m")
        } else if s < 86_400 {
            crate::api::fmt_wrap("in ", &(s / 3600), "h")
        } else {
            crate::api::fmt_wrap("in ", &(s / 86_400), "d")
        }
    };

    let year = d.get_full_year();
    let month_idx = (d.get_month() as usize).min(11);
    let month = month_idx + 1;
    let day = d.get_date();
    let hour24 = d.get_hours();
    let min = d.get_minutes();
    let sec = d.get_seconds();
    let now_year = js_sys::Date::new_0().get_full_year();

    let local_display = if year != now_year {
        crate::api::sbuf!(
            crate::api::PadVal(&(year), 4),
            "-",
            crate::api::PadVal(&(month), 2),
            "-",
            crate::api::PadVal(&(day), 2),
            " ",
            crate::api::PadVal(&(hour24), 2),
            ":",
            crate::api::PadVal(&(min), 2)
        )
    } else {
        let (ampm, hour12) = match hour24 {
            0 => ("AM", 12),
            1..=11 => ("AM", hour24),
            12 => ("PM", 12),
            _ => ("PM", hour24 - 12),
        };
        crate::api::sbuf!(
            MONTHS[month_idx],
            " ",
            day,
            ", ",
            crate::api::PadVal(&(hour12), 2),
            ":",
            crate::api::PadVal(&(min), 2),
            " ",
            ampm
        )
    };
    let full_tooltip = crate::api::sbuf!(
        "Local: ",
        crate::api::PadVal(&(year), 4),
        "-",
        crate::api::PadVal(&(month), 2),
        "-",
        crate::api::PadVal(&(day), 2),
        " ",
        crate::api::PadVal(&(hour24), 2),
        ":",
        crate::api::PadVal(&(min), 2),
        ":",
        crate::api::PadVal(&(sec), 2),
        " · UTC: ",
        t
    );
    (relative_age, local_display, full_tooltip)
}

fn format_channel_label(raw: &str) -> String {
    let c = raw.trim();
    match c.to_ascii_lowercase().as_str() {
        "" => String::new(),
        "irc" => "IRC".to_string(),
        "api" | "rpc" | "jsonrpc" | "json-rpc" => "API".to_string(),
        "prowlarr" => "Prowlarr".to_string(),
        "jackett" => "Jackett".to_string(),
        "torznab" => "Torznab".to_string(),
        "newznab" => "Newznab".to_string(),
        "rss" => "RSS".to_string(),
        _ => cap_first_ascii(c),
    }
}

pub fn format_indexer_badge(raw_id: &str, raw_name: &str, raw_channel: &str) -> (String, String) {
    let id = raw_id.trim();
    let name = raw_name.trim();
    let chan = raw_channel.trim();
    let id_lc = id.to_ascii_lowercase();

    let (derived_name, derived_chan) = if let Some(rest) = id_lc.strip_prefix("irc:") {
        let orig_rest = id.get(4..).unwrap_or(rest).trim();
        let label = match rest.trim() {
            "btn" | "broadcasthenet" => "BTN".to_string(),
            "ptp" | "passthepopcorn" => "PTP".to_string(),
            "hdb" | "hdbits" => "HDB".to_string(),
            "ggn" | "gazellegames" => "GGn".to_string(),
            "red" | "redacted" => "RED".to_string(),
            "ops" | "orpheus" => "OPS".to_string(),
            "" => "IRC".to_string(),
            _ if orig_rest.chars().any(|c| c.is_ascii_uppercase()) => orig_rest.to_string(),
            _ if orig_rest.len() <= 4 => orig_rest.to_ascii_uppercase(),
            _ => {
                let s = cap_first_ascii(orig_rest);
                if s.is_empty() {
                    "IRC".to_string()
                } else {
                    s
                }
            }
        };
        (label, "IRC".to_string())
    } else if id_lc == "btn-rpc" || id_lc == "btn" || id_lc == "btn_rpc" {
        ("BTN".to_string(), "API".to_string())
    } else if let Some(suffix) = id_lc.strip_prefix("prowlarr:") {
        let s = id.get(9..).unwrap_or(suffix).trim();
        let label = if s.is_empty() {
            "Prowlarr".to_string()
        } else {
            crate::api::fmt_pre("Prowlarr #", &(s))
        };
        (label, "Prowlarr".to_string())
    } else if let Some(suffix) = id_lc.strip_prefix("jackett:") {
        let s = id.get(8..).unwrap_or(suffix).trim();
        let label = if s.is_empty() {
            "Jackett".to_string()
        } else {
            crate::api::fmt_pre("Jackett #", &(s))
        };
        (label, "Jackett".to_string())
    } else if let Some(suffix) = id_lc.strip_prefix("torznab:") {
        let s = id.get(8..).unwrap_or(suffix).trim();
        let label = if s.is_empty() {
            "Torznab".to_string()
        } else {
            s.to_string()
        };
        (label, "Torznab".to_string())
    } else if let Some(suffix) = id_lc.strip_prefix("newznab:") {
        let s = id.get(8..).unwrap_or(suffix).trim();
        let label = if s.is_empty() {
            "Newznab".to_string()
        } else {
            s.to_string()
        };
        (label, "Newznab".to_string())
    } else if id_lc == "prowlarr" {
        ("Prowlarr".to_string(), "Prowlarr".to_string())
    } else if id_lc == "jackett" {
        ("Jackett".to_string(), "Jackett".to_string())
    } else if id.is_empty() {
        ("Unknown".to_string(), String::new())
    } else {
        (id.to_string(), String::new())
    };

    let display_name = if !name.is_empty() {
        name.to_string()
    } else {
        derived_name
    };
    let channel_label = if !chan.is_empty() {
        format_channel_label(chan)
    } else {
        derived_chan
    };
    (display_name, channel_label)
}

pub fn schedule_date_str(v: &Value) -> String {
    let direct = s_field(
        v,
        &[
            "release_date",
            "air_date_utc",
            "release_time_utc",
            "air_date",
            "date",
            "premiere_date",
        ],
    );
    if direct.len() >= 10 {
        return direct[..10].to_string();
    }
    if let Some(first_ms) = v
        .get("milestones")
        .and_then(|m| m.as_array())
        .and_then(|a| a.first())
    {
        let ms_d = s_field(
            first_ms,
            &[
                "release_time_utc",
                "release_date",
                "air_date",
                "air_date_utc",
            ],
        );
        if ms_d.len() >= 10 {
            return ms_d[..10].to_string();
        }
    }
    String::new()
}

pub fn schedule_detail_str(v: &Value) -> String {
    let season = i_field(v, &["season"]);
    let episode = i_field(v, &["episode"]);
    let series = s_field(v, &["series_title"]);
    let title = s_field(v, &["title"]);
    let ep_title = s_field(v, &["episode_title"]);
    let net = strip_html_noise(s_field(v, &["network"]));
    let milestone = s_field(
        v,
        &["premiere_kind", "milestone", "event_type", "release_type"],
    );

    let mut parts: Vec<String> = Vec::new();
    if season > 0 || episode > 0 {
        parts.push(crate::api::sbuf!(
            "S",
            crate::api::PadVal(&(season), 2),
            "E",
            crate::api::PadVal(&(episode), 2)
        ));
    }
    if !ep_title.is_empty() {
        parts.push(ep_title.to_string());
    } else if !series.is_empty() && !title.is_empty() && title != series {
        parts.push(title.to_string());
    }
    if !net.is_empty() {
        parts.push(net);
    }
    if parts.is_empty() && !milestone.is_empty() {
        parts.push(milestone.replace('_', " "));
    }
    parts.join(" · ")
}

pub fn format_event_summary(ev: &Value) -> (String, String, String) {
    let kind = s_field(ev, &["event_type", "kind", "type"]);
    let kind_out = if kind.is_empty() {
        "event".to_string()
    } else {
        kind.to_string()
    };
    let ts_raw = s_field(ev, &["at", "timestamp", "created_at", "ts"]).trim();
    let ts_out = if let Some((_, d)) = parse_local_date(ts_raw) {
        crate::api::sbuf!(
            crate::api::PadVal(&(d.get_hours()), 2),
            ":",
            crate::api::PadVal(&(d.get_minutes()), 2),
            ":",
            crate::api::PadVal(&(d.get_seconds()), 2)
        )
    } else if ts_raw.len() >= 19 && ts_raw.as_bytes().get(10) == Some(&b'T') {
        ts_raw[11..19].to_string()
    } else {
        short_iso_time(ts_raw)
    };
    let direct = s_field(ev, &["message", "title", "summary"]);
    if !direct.is_empty() {
        return (kind_out, ts_out, direct.to_string());
    }
    let mut parts: Vec<String> = Vec::new();
    if let Some(obj) = ev.as_object() {
        for (k, val) in obj {
            if matches!(
                k.as_str(),
                "type" | "event_type" | "kind" | "at" | "timestamp" | "created_at" | "ts"
            ) || val.is_null()
            {
                continue;
            }
            let rendered = match val {
                Value::String(s) if !s.is_empty() => s.clone(),
                Value::Bool(b) => b.to_string(),
                Value::Number(n) => n.to_string(),
                _ => continue,
            };
            parts.push(crate::api::sbuf!(k.replace('_', " "), ": ", rendered));
            if parts.len() >= 5 {
                break;
            }
        }
    }
    let msg_out = if parts.is_empty() {
        kind_out.replace('_', " ")
    } else {
        parts.join(" · ")
    };
    (kind_out, ts_out, msg_out)
}

pub fn item_poster_url(v: &Value) -> String {
    let top = s_field(v, &["signed_artwork_url", "poster_url", "artwork_url"]);
    if !top.is_empty() {
        return top.to_string();
    }
    v.get("metadata_json")
        .map(|m| {
            s_field(
                m,
                &[
                    "signed_poster_url",
                    "signed_artwork_url",
                    "poster_url",
                    "artwork_url",
                ],
            )
            .to_string()
        })
        .unwrap_or_default()
}

pub fn item_fanart_url(v: &Value) -> String {
    let top = s_field(v, &["signed_fanart_url", "fanart_url", "backdrop_url"]);
    if !top.is_empty() {
        return top.to_string();
    }
    v.get("metadata_json")
        .map(|m| s_field(m, &["signed_fanart_url", "fanart_url", "backdrop_url"]).to_string())
        .unwrap_or_default()
}

pub fn item_completion_pct(v: &Value) -> f64 {
    for k in &["completion_pct", "percent_complete", "percent_of_episodes"] {
        if let Some(n) = v.get(*k).and_then(|x| x.as_f64()) {
            return n.clamp(0.0, 100.0);
        }
    }
    if let Some(meta) = v.get("metadata_json") {
        for k in &["percent_of_episodes", "completion_pct", "percent_complete"] {
            if let Some(n) = meta.get(*k).and_then(|x| x.as_f64()) {
                return n.clamp(0.0, 100.0);
            }
        }
        let ep_total = f_field(meta, &["episode_count"]);
        let ep_files = f_field(meta, &["episode_file_count"]);
        if ep_total > 0.0 {
            return ((ep_files / ep_total) * 100.0).clamp(0.0, 100.0);
        }
        if b_field(meta, &["has_file"]) {
            return 100.0;
        }
    }
    if s_field(v, &["availability_state"]) == "on_disk" {
        return 100.0;
    }
    0.0
}

#[inline(never)]
pub fn fmt_fixed(v: f64, decimals: u8) -> String {
    if !v.is_finite() {
        return match decimals {
            0 => "0".to_string(),
            1 => "0.0".to_string(),
            _ => "0.00".to_string(),
        };
    }
    let neg = v < 0.0;
    let abs = if neg { -v } else { v };
    let scale: u64 = match decimals {
        0 => 1,
        1 => 10,
        _ => 100,
    };
    let scaled_f = (abs * (scale as f64)).round();
    let scaled = if scaled_f >= (u64::MAX as f64) {
        u64::MAX
    } else {
        scaled_f as u64
    };
    if scaled == 0 {
        return match decimals {
            0 => "0".to_string(),
            1 => "0.0".to_string(),
            _ => "0.00".to_string(),
        };
    }
    let whole = scaled / scale;
    let frac = scaled % scale;
    let sign = if neg { "-" } else { "" };
    match decimals {
        0 => crate::api::sbuf!(sign, whole),
        1 => crate::api::sbuf!(sign, whole, ".", frac),
        _ => crate::api::sbuf!(sign, whole, ".", crate::api::PadVal(&(frac), 2)),
    }
}

pub fn fmt_fixed0(v: f64) -> String {
    fmt_fixed(v, 0)
}

pub fn fmt_fixed1(v: f64) -> String {
    fmt_fixed(v, 1)
}

pub fn fmt_fixed2(v: f64) -> String {
    fmt_fixed(v, 2)
}

#[inline(never)]
pub fn fmt_trimmed2(v: f64) -> String {
    let s = fmt_fixed(v, 2);
    if !s.contains('.') {
        return s;
    }
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    if trimmed == "-0" {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

#[inline(never)]
pub fn cap_first_ascii(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => {
            let mut out = String::with_capacity(s.len());
            out.push(first.to_ascii_uppercase());
            out.push_str(chars.as_str());
            out
        }
        None => String::new(),
    }
}

#[inline(never)]
pub fn cap_first_lower_rest_ascii(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => {
            let mut out = String::with_capacity(s.len());
            out.push(first.to_ascii_uppercase());
            out.push_str(&chars.as_str().to_ascii_lowercase());
            out
        }
        None => String::new(),
    }
}

#[inline(never)]
pub fn fmt_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return crate::api::fmt_suf(&(bytes), " B");
    }
    let mut div = 1u64;
    let mut idx = 0usize;
    while bytes / div >= 1024 && idx < UNITS.len() - 1 {
        div *= 1024;
        idx += 1;
    }
    crate::api::sbuf!(fmt_fixed2((bytes as f64) / (div as f64)), " ", UNITS[idx])
}

pub fn fmt_speed(bps: u64) -> String {
    if bps == 0 {
        return "0 B/s".to_string();
    }
    crate::api::fmt_suf(&(fmt_bytes(bps)), "/s")
}

pub fn fmt_duration(secs: i64) -> String {
    if secs <= 0 {
        return "0s".to_string();
    }
    let d = secs / 86400;
    let h = (secs % 86400) / 3600;
    let m = (secs % 3600) / 60;
    if d > 0 {
        crate::api::sbuf!(d, "d ", h, "h")
    } else if h > 0 {
        crate::api::sbuf!(h, "h ", m, "m")
    } else if m > 0 {
        crate::api::fmt_suf(&(m), "m")
    } else {
        crate::api::fmt_suf(&(secs), "s")
    }
}

#[inline(never)]
pub fn js_err_msg(e: &JsValue) -> String {
    if let Some(s) = e.as_string() {
        return s;
    }
    // Fetch rejects with TypeError or DOMException objects, not strings.
    // A JsString cast is unchecked and panics when converted to String.
    js_sys::Reflect::get(e, &JsValue::from_str("message"))
        .ok()
        .and_then(|v| v.as_string())
        .unwrap_or_else(|| "Browser request failed".into())
}

#[inline(never)]
fn js_api_err(status: u16, prefix: &str, e: &JsValue) -> ApiError {
    ApiError {
        status,
        message: cat2(prefix, &js_err_msg(e)),
    }
}

#[inline(never)]
pub fn cat2(a: &str, b: &str) -> String {
    let mut s = String::with_capacity(a.len() + b.len());
    s.push_str(a);
    s.push_str(b);
    s
}

#[inline(never)]
pub fn cat3(a: &str, b: &str, c: &str) -> String {
    let mut s = String::with_capacity(a.len() + b.len() + c.len());
    s.push_str(a);
    s.push_str(b);
    s.push_str(c);
    s
}

#[allow(dead_code)]
#[inline(never)]
pub fn cat4(a: &str, b: &str, c: &str, d: &str) -> String {
    let mut s = String::with_capacity(a.len() + b.len() + c.len() + d.len());
    s.push_str(a);
    s.push_str(b);
    s.push_str(c);
    s.push_str(d);
    s
}

#[inline(never)]
pub fn str_push(out: &mut String, s: &str) {
    out.push_str(s);
}

#[inline(never)]
pub fn str_push_u64(out: &mut String, n: u64) {
    crate::json_lite::push_u64(out, n);
}

#[inline(never)]
pub fn str_push_i64(out: &mut String, n: i64) {
    crate::json_lite::push_i64(out, n);
}

#[inline(never)]
pub fn str_push_bool(out: &mut String, b: bool) {
    out.push_str(if b { "true" } else { "false" });
}

#[inline(never)]
pub fn str_push_char(out: &mut String, c: char) {
    out.push(c);
}

#[inline(never)]
pub fn str_push_f64(out: &mut String, f: f64) {
    if f.is_nan() {
        out.push_str("NaN");
        return;
    }
    if f.is_infinite() {
        out.push_str(if f.is_sign_negative() { "-inf" } else { "inf" });
        return;
    }
    crate::json_lite::Number::F64(f).push_to_string(out);
}

#[inline(never)]
pub fn str_push_api_err(out: &mut String, e: &ApiError) {
    if e.status > 0 {
        out.push_str("HTTP ");
        crate::json_lite::push_u64(out, e.status as u64);
        out.push_str(": ");
    }
    out.push_str(&e.message);
}

#[inline(never)]
pub fn str_push_pad_i64(out: &mut String, n: i64, width: usize) {
    let mut tmp = String::new();
    let neg = n < 0;
    crate::json_lite::push_u64(&mut tmp, n.unsigned_abs());
    let used = tmp.len() + usize::from(neg);
    if neg {
        out.push('-');
    }
    for _ in used..width {
        out.push('0');
    }
    out.push_str(&tmp);
}

#[inline(never)]
pub fn str_push_pad_u64(out: &mut String, n: u64, width: usize) {
    let mut tmp = String::new();
    crate::json_lite::push_u64(&mut tmp, n);
    for _ in tmp.len()..width {
        out.push('0');
    }
    out.push_str(&tmp);
}

#[inline(never)]
pub fn str_push_signed(out: &mut String, n: i64) {
    if n >= 0 {
        out.push('+');
        crate::json_lite::push_u64(out, n as u64);
    } else {
        crate::json_lite::push_i64(out, n);
    }
}

#[inline(never)]
pub fn cat_su(pre: &str, n: u64) -> String {
    let mut s = String::with_capacity(pre.len() + 8);
    s.push_str(pre);
    crate::json_lite::push_u64(&mut s, n);
    s
}

#[inline(never)]
pub fn cat_us(n: u64, suf: &str) -> String {
    let mut s = String::with_capacity(suf.len() + 8);
    crate::json_lite::push_u64(&mut s, n);
    s.push_str(suf);
    s
}

#[inline(never)]
pub fn cat_sus(pre: &str, n: u64, suf: &str) -> String {
    let mut s = String::with_capacity(pre.len() + suf.len() + 8);
    s.push_str(pre);
    crate::json_lite::push_u64(&mut s, n);
    s.push_str(suf);
    s
}

#[inline(never)]
pub fn cat_si(pre: &str, n: i64) -> String {
    let mut s = String::with_capacity(pre.len() + 8);
    s.push_str(pre);
    crate::json_lite::push_i64(&mut s, n);
    s
}

#[inline(never)]
pub fn cat_is(n: i64, suf: &str) -> String {
    let mut s = String::with_capacity(suf.len() + 8);
    crate::json_lite::push_i64(&mut s, n);
    s.push_str(suf);
    s
}

#[inline(never)]
pub fn cat_sis(pre: &str, n: i64, suf: &str) -> String {
    let mut s = String::with_capacity(pre.len() + suf.len() + 8);
    s.push_str(pre);
    crate::json_lite::push_i64(&mut s, n);
    s.push_str(suf);
    s
}

#[inline(never)]
pub fn u64_str(n: u64) -> String {
    let mut s = String::new();
    crate::json_lite::push_u64(&mut s, n);
    s
}

#[inline(never)]
pub fn i64_str(n: i64) -> String {
    let mut s = String::new();
    crate::json_lite::push_i64(&mut s, n);
    s
}

pub trait PadInt {
    fn push_pad(&self, out: &mut String, width: usize);
}

pub trait SignedInt {
    fn push_signed(&self, out: &mut String);
}

macro_rules! impl_pad_u {
    ($($t:ty),*) => {
        $(impl PadInt for $t {
            #[inline]
            fn push_pad(&self, out: &mut String, width: usize) {
                str_push_pad_u64(out, *self as u64, width);
            }
        })*
    };
}
macro_rules! impl_pad_i {
    ($($t:ty),*) => {
        $(
            impl PadInt for $t {
                #[inline]
                fn push_pad(&self, out: &mut String, width: usize) {
                    str_push_pad_i64(out, *self as i64, width);
                }
            }
            impl SignedInt for $t {
                #[inline]
                fn push_signed(&self, out: &mut String) {
                    str_push_signed(out, *self as i64);
                }
            }
        )*
    };
}
impl_pad_u!(u8, u16, u32, u64, usize);
impl_pad_i!(i8, i16, i32, i64, isize);
impl<T: PadInt + ?Sized> PadInt for &T {
    #[inline]
    fn push_pad(&self, out: &mut String, width: usize) {
        (**self).push_pad(out, width);
    }
}
impl<T: SignedInt + ?Sized> SignedInt for &T {
    #[inline]
    fn push_signed(&self, out: &mut String) {
        (**self).push_signed(out);
    }
}

pub struct PadVal<T>(pub T, pub usize);
pub struct SignedVal<T>(pub T);

impl<T: PadInt> FmtPush for PadVal<T> {
    #[inline]
    fn push_to(&self, out: &mut String) {
        self.0.push_pad(out, self.1);
    }
}

impl<T: SignedInt> FmtPush for SignedVal<T> {
    #[inline]
    fn push_to(&self, out: &mut String) {
        self.0.push_signed(out);
    }
}

pub trait FmtPush {
    fn push_to(&self, out: &mut String);

    #[inline]
    fn pre(&self, a: &str) -> String {
        let mut s = String::from(a);
        self.push_to(&mut s);
        s
    }

    #[inline]
    fn suf(&self, b: &str) -> String {
        let mut s = String::new();
        self.push_to(&mut s);
        str_push(&mut s, b);
        s
    }

    #[inline]
    fn wrap(&self, a: &str, b: &str) -> String {
        let mut s = String::from(a);
        self.push_to(&mut s);
        str_push(&mut s, b);
        s
    }

    #[inline]
    fn one(&self) -> String {
        let mut s = String::new();
        self.push_to(&mut s);
        s
    }
}

impl<T: FmtPush + ?Sized> FmtPush for &T {
    #[inline]
    fn push_to(&self, out: &mut String) {
        (**self).push_to(out);
    }
    #[inline]
    fn pre(&self, a: &str) -> String {
        (**self).pre(a)
    }
    #[inline]
    fn suf(&self, b: &str) -> String {
        (**self).suf(b)
    }
    #[inline]
    fn wrap(&self, a: &str, b: &str) -> String {
        (**self).wrap(a, b)
    }
    #[inline]
    fn one(&self) -> String {
        (**self).one()
    }
}

impl FmtPush for str {
    #[inline]
    fn push_to(&self, out: &mut String) {
        str_push(out, self);
    }
    #[inline]
    fn pre(&self, a: &str) -> String {
        cat2(a, self)
    }
    #[inline]
    fn suf(&self, b: &str) -> String {
        cat2(self, b)
    }
    #[inline]
    fn wrap(&self, a: &str, b: &str) -> String {
        cat3(a, self, b)
    }
    #[inline]
    fn one(&self) -> String {
        self.to_string()
    }
}

impl FmtPush for String {
    #[inline]
    fn push_to(&self, out: &mut String) {
        str_push(out, self.as_str());
    }
    #[inline]
    fn pre(&self, a: &str) -> String {
        cat2(a, self.as_str())
    }
    #[inline]
    fn suf(&self, b: &str) -> String {
        cat2(self.as_str(), b)
    }
    #[inline]
    fn wrap(&self, a: &str, b: &str) -> String {
        cat3(a, self.as_str(), b)
    }
    #[inline]
    fn one(&self) -> String {
        self.clone()
    }
}

impl FmtPush for std::borrow::Cow<'_, str> {
    #[inline]
    fn push_to(&self, out: &mut String) {
        str_push(out, self.as_ref());
    }
    #[inline]
    fn pre(&self, a: &str) -> String {
        cat2(a, self.as_ref())
    }
    #[inline]
    fn suf(&self, b: &str) -> String {
        cat2(self.as_ref(), b)
    }
    #[inline]
    fn wrap(&self, a: &str, b: &str) -> String {
        cat3(a, self.as_ref(), b)
    }
}

macro_rules! impl_fmt_u {
    ($($t:ty),*) => {
        $(impl FmtPush for $t {
            #[inline]
            fn push_to(&self, out: &mut String) {
                str_push_u64(out, *self as u64);
            }
            #[inline]
            fn pre(&self, a: &str) -> String {
                cat_su(a, *self as u64)
            }
            #[inline]
            fn suf(&self, b: &str) -> String {
                cat_us(*self as u64, b)
            }
            #[inline]
            fn wrap(&self, a: &str, b: &str) -> String {
                cat_sus(a, *self as u64, b)
            }
            #[inline]
            fn one(&self) -> String {
                u64_str(*self as u64)
            }
        })*
    };
}

macro_rules! impl_fmt_i {
    ($($t:ty),*) => {
        $(impl FmtPush for $t {
            #[inline]
            fn push_to(&self, out: &mut String) {
                str_push_i64(out, *self as i64);
            }
            #[inline]
            fn pre(&self, a: &str) -> String {
                cat_si(a, *self as i64)
            }
            #[inline]
            fn suf(&self, b: &str) -> String {
                cat_is(*self as i64, b)
            }
            #[inline]
            fn wrap(&self, a: &str, b: &str) -> String {
                cat_sis(a, *self as i64, b)
            }
            #[inline]
            fn one(&self) -> String {
                i64_str(*self as i64)
            }
        })*
    };
}

impl_fmt_u!(u8, u16, u32, u64, usize);
impl_fmt_i!(i8, i16, i32, i64, isize);

impl FmtPush for bool {
    #[inline]
    fn push_to(&self, out: &mut String) {
        str_push_bool(out, *self);
    }
}

impl FmtPush for char {
    #[inline]
    fn push_to(&self, out: &mut String) {
        str_push_char(out, *self);
    }
}

impl FmtPush for f32 {
    #[inline]
    fn push_to(&self, out: &mut String) {
        str_push_f64(out, *self as f64);
    }
}

impl FmtPush for f64 {
    #[inline]
    fn push_to(&self, out: &mut String) {
        str_push_f64(out, *self);
    }
}

impl FmtPush for ApiError {
    #[inline]
    fn push_to(&self, out: &mut String) {
        str_push_api_err(out, self);
    }
}

impl FmtPush for crate::json_lite::Number {
    #[inline]
    fn push_to(&self, out: &mut String) {
        self.push_to_string(out);
    }
}

impl FmtPush for Value {
    #[inline(never)]
    fn push_to(&self, out: &mut String) {
        if let Ok(s) = crate::json_lite::to_string(self) {
            out.push_str(&s);
        }
    }
}

#[inline]
pub fn fmt_pre<T: FmtPush + ?Sized>(pre: &str, v: &T) -> String {
    v.pre(pre)
}

#[inline]
pub fn fmt_suf<T: FmtPush + ?Sized>(v: &T, suf: &str) -> String {
    v.suf(suf)
}

#[inline]
pub fn fmt_wrap<T: FmtPush + ?Sized>(pre: &str, v: &T, suf: &str) -> String {
    v.wrap(pre, suf)
}

#[allow(dead_code)]
#[inline]
pub fn fmt_one<T: FmtPush + ?Sized>(v: &T) -> String {
    v.one()
}

macro_rules! sbuf {
    ($($part:expr),+ $(,)?) => {{
        let mut __s = ::std::string::String::new();
        $( $crate::api::FmtPush::push_to(&($part), &mut __s); )+
        __s
    }};
}

pub(crate) use sbuf;

#[cfg(target_arch = "wasm32")]
pub fn url_encode(raw: &str) -> String {
    js_sys::encode_uri_component(raw)
        .as_string()
        .unwrap_or_else(|| raw.to_string())
}

#[cfg(not(target_arch = "wasm32"))]
pub fn url_encode(raw: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(raw.len());
    for &b in raw.as_bytes() {
        if b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            )
        {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

#[cfg(test)]
mod api_ws_tests {
    use super::{
        compute_ws_backoff_ms, fmt_fixed1, fmt_fixed2, parse_retry_after_header, qbit_vpn_visual,
    };
    use crate::json_lite::json;

    #[test]
    fn only_a_chosen_interface_can_raise_a_vpn_alert() {
        let tone = |health: &str, iface: &str| {
            qbit_vpn_visual(&json!({"health": health, "configured_interface": iface})).0
        };
        assert_eq!(tone("unbound", ""), "info");
        assert_eq!(tone("bound_connected", "wg0"), "ok");
        assert_eq!(tone("bound_disconnected", "wg0"), "danger");
        assert_eq!(tone("interface_missing", "wg0"), "danger");
    }

    #[test]
    fn ws_backoff_matches_schedule_with_jitter() {
        assert_eq!(compute_ws_backoff_ms(0, 0.5), 1000);
        assert_eq!(compute_ws_backoff_ms(1, 0.5), 2000);
        assert_eq!(compute_ws_backoff_ms(2, 0.5), 4000);
        assert_eq!(compute_ws_backoff_ms(3, 0.5), 8000);
        assert_eq!(compute_ws_backoff_ms(4, 0.5), 16000);
        assert_eq!(compute_ws_backoff_ms(5, 0.5), 30000);
        assert_eq!(compute_ws_backoff_ms(12, 0.5), 30000);
        assert!(compute_ws_backoff_ms(0, 0.0) >= 750);
        assert!(compute_ws_backoff_ms(5, 0.999) <= 37500);
    }

    #[test]
    fn retry_after_header_parses_and_clamps() {
        assert_eq!(parse_retry_after_header("12"), Some(12));
        assert_eq!(parse_retry_after_header("0"), Some(1));
        assert_eq!(parse_retry_after_header("99999"), Some(3600));
        assert_eq!(parse_retry_after_header("abc"), None);
    }

    #[test]
    fn fixed_point_formats_accurately() {
        assert_eq!(fmt_fixed1(12.34), "12.3");
        assert_eq!(fmt_fixed1(-0.04), "0.0");
        assert_eq!(fmt_fixed2(1.056), "1.06");
    }

    #[test]
    fn sbuf_and_pad_match_std_format() {
        use super::{fmt_pre, fmt_suf, fmt_wrap, PadVal, SignedVal};
        assert_eq!(fmt_pre("id=", &42u64), "id=42");
        assert_eq!(fmt_suf(&-7i64, "s"), "-7s");
        assert_eq!(fmt_wrap("(", &"ok", ")"), "(ok)");
        assert_eq!(sbuf!("S", PadVal(3i64, 2), "E", PadVal(12u32, 2)), "S03E12");
        assert_eq!(sbuf!(PadVal(-5i64, 2)), "-5");
        assert_eq!(sbuf!(PadVal(-5i64, 4)), "-005");
        assert_eq!(sbuf!(PadVal(2026u32, 4)), "2026");
        assert_eq!(sbuf!(SignedVal(0i64)), "+0");
        assert_eq!(sbuf!(SignedVal(15i32)), "+15");
        assert_eq!(sbuf!(SignedVal(-9i64)), "-9");
    }

    #[test]
    fn summarize_qbit_fleet_tracks_nonzero_and_drops_cleanly_to_zero() {
        use super::{summarize_qbit_fleet, QbitFleetSummary};
        use crate::json_lite::json;

        let active = vec![
            json!({
                "instance_id": "q1",
                "server_state": {
                    "dl_info_speed": 1_500_000,
                    "up_info_speed": 250_000,
                    "use_alt_speed_limits": true,
                    "session_paused": false,
                }
            }),
            json!({
                "instance_id": "q2",
                "server_state": {
                    "dl_info_speed": 500_000,
                    "up_info_speed": 750_000,
                    "use_alt_speed_limits": false,
                    "session_paused": true,
                }
            }),
        ];
        assert_eq!(
            summarize_qbit_fleet(&active),
            QbitFleetSummary {
                dl_bps: 2_000_000,
                ul_bps: 1_000_000,
                any_alt: true,
                any_paused: true,
            }
        );

        let idle = vec![
            json!({
                "instance_id": "q1",
                "server_state": {
                    "dl_info_speed": 0,
                    "up_info_speed": 0,
                    "use_alt_speed_limits": false,
                    "session_paused": false,
                }
            }),
            json!({
                "instance_id": "q2",
                "server_state": null
            }),
        ];
        assert_eq!(
            summarize_qbit_fleet(&idle),
            QbitFleetSummary {
                dl_bps: 0,
                ul_bps: 0,
                any_alt: false,
                any_paused: false,
            }
        );
    }

    #[test]
    fn url_encode_matches_encode_uri_component() {
        use super::url_encode;
        assert_eq!(url_encode("abc/123"), "abc%2F123");
        assert_eq!(url_encode("hello world"), "hello%20world");
        assert_eq!(url_encode("-_.!~*'()"), "-_.!~*'()");
        assert_eq!(url_encode("café 🎬"), "caf%C3%A9%20%F0%9F%8E%AC");
        assert_eq!(url_encode("a+b=c&d?e#f"), "a%2Bb%3Dc%26d%3Fe%23f");
    }

    #[test]
    fn parse_session_paused_handles_bool_and_string_state() {
        use super::parse_session_paused;
        use crate::json_lite::json;

        assert_eq!(
            parse_session_paused(&json!({ "session_paused": true })),
            Some(true)
        );
        assert_eq!(
            parse_session_paused(&json!({ "session_paused": false })),
            Some(false)
        );
        assert_eq!(
            parse_session_paused(&json!({ "session_state": "paused" })),
            Some(true)
        );
        assert_eq!(
            parse_session_paused(&json!({ "session_state": "Stopped" })),
            Some(true)
        );
        assert_eq!(
            parse_session_paused(&json!({ "session_state": "running" })),
            Some(false)
        );
        assert_eq!(
            parse_session_paused(&json!({ "session_state": "active" })),
            Some(false)
        );
        assert_eq!(
            parse_session_paused(&json!({ "session_state": true })),
            Some(true)
        );
        assert_eq!(
            parse_session_paused(&json!({ "session_state": "unknown" })),
            None
        );
        assert_eq!(parse_session_paused(&json!({})), None);
    }

    #[test]
    fn state_changing_methods_only_exclude_get_head_and_options() {
        use super::is_state_changing_method;
        assert!(is_state_changing_method("POST"));
        assert!(is_state_changing_method("post"));
        assert!(is_state_changing_method("PUT"));
        assert!(is_state_changing_method("PATCH"));
        assert!(is_state_changing_method("DELETE"));
        assert!(!is_state_changing_method("GET"));
        assert!(!is_state_changing_method("get"));
        assert!(!is_state_changing_method("HEAD"));
        assert!(!is_state_changing_method("OPTIONS"));
    }

    #[test]
    fn client_reports_only_static_feature_names() {
        use super::diagnostic_area;
        assert_eq!(
            diagnostic_area("/api/v1/library/Film?client=private"),
            "library"
        );
        assert_eq!(
            diagnostic_area("/api/v1/transfers?instance_id=secret"),
            "transfers"
        );
        assert_eq!(diagnostic_area("/api/v1/user-id"), "other");
        assert_eq!(diagnostic_area("/media/Videos/mine"), "media");
    }

    #[test]
    fn extract_api_error_message_avoids_raw_json_and_html_dumps() {
        use super::extract_api_error_message;
        use crate::json_lite::json;

        assert_eq!(
            extract_api_error_message(
                400,
                &json!({ "error": { "code": "invalid_input", "message": "Root folder lies outside media_roots" } }),
                r#"{"error":{"code":"invalid_input","message":"Root folder lies outside media_roots"}}"#,
            ),
            "Root folder lies outside media_roots"
        );
        assert_eq!(
            extract_api_error_message(
                422,
                &json!({ "detail": "Missing API key" }),
                r#"{"detail":"Missing API key"}"#,
            ),
            "Missing API key"
        );
        let nginx_502 = "<!DOCTYPE html><html><head><title>502 Bad Gateway</title></head><body><h1>502 Bad Gateway</h1></body></html>";
        let html_msg = extract_api_error_message(502, &json!({ "raw": nginx_502 }), nginx_502);
        assert!(html_msg.contains("Backend or reverse proxy unavailable (HTTP 502)"));
        assert!(!html_msg.contains("<html"));

        let opaque_json = r#"{"code":500,"trace_id":"abc-123"}"#;
        let json_msg = extract_api_error_message(
            500,
            &json!({ "code": 500, "trace_id": "abc-123" }),
            opaque_json,
        );
        assert_eq!(json_msg, "Request failed (HTTP 500)");
    }

    #[test]
    fn classify_preview_error_distinguishes_policy_from_transport() {
        use super::{classify_preview_error, PreviewErrorKind};
        for msg in [
            "HTTP 403: forbidden",
            "protocol/policy violation: HnR obligation active",
            "Removal blocked by the tracker's bonus-point retention rule.",
            "Pause this incomplete transfer before removing it so Monarr can verify partial files safely.",
            "Removal blocked by a protected tag or category.",
            "orphan staging is locked by lock_dry_run",
            "orphan purge is locked by lock_runtime_mutations",
            "destructive delete disallowed for media kind Movie",
        ] {
            assert_eq!(
                classify_preview_error(msg),
                PreviewErrorKind::PolicyProtected,
                "{msg}"
            );
        }
        for msg in [
            "",
            "HTTP 502: Bad Gateway",
            "network error: Failed to fetch",
            "timeout waiting for backend",
            "offline",
        ] {
            assert_eq!(
                classify_preview_error(msg),
                PreviewErrorKind::TransportUnknown,
                "{msg}"
            );
        }
    }

    #[test]
    fn sort_slice_helpers_are_stable_and_match_std() {
        let mut empty: Vec<i32> = vec![];
        super::sort_slice(&mut empty);
        assert!(empty.is_empty());

        let mut single = vec![42];
        super::sort_slice(&mut single);
        assert_eq!(single, vec![42]);

        let mut pairs = vec![(2, 'a'), (1, 'b'), (2, 'c'), (0, 'd'), (1, 'e'), (2, 'f')];
        super::sort_slice_by_key(&mut pairs, |&(k, _)| k);
        assert_eq!(
            pairs,
            vec![(0, 'd'), (1, 'b'), (1, 'e'), (2, 'a'), (2, 'c'), (2, 'f')]
        );

        let mut nums = vec![5, 3, 8, 1, 4, 2, 7, 6];
        super::sort_slice_by(&mut nums, |a, b| b.cmp(a));
        assert_eq!(nums, vec![8, 7, 6, 5, 4, 3, 2, 1]);
    }
}
