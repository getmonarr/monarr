use crate::state::AppState;
use leptos::prelude::*;
use serde_json::Value;
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::{spawn_local, JsFuture};
use web_sys::{
    CloseEvent, ErrorEvent, Headers, MessageEvent, Request, RequestCredentials, RequestInit,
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

pub fn clear_token() {
    remove_stored("monarr_token");
    remove_stored("monarr_bearer");
}

pub fn set_root_dataset(key: &str, value: &str) {
    if let Some(el) = document().document_element() {
        let _ = el.set_attribute(&format!("data-{key}"), value);
    }
}

async fn api_send_req(
    path: &str,
    opts: &RequestInit,
    headers: &Headers,
) -> Result<Value, ApiError> {
    opts.set_headers(headers);

    let req = Request::new_with_str_and_init(path, opts).map_err(|e| ApiError {
        status: 0,
        message: format!("request error: {e:?}"),
    })?;

    let resp_val = JsFuture::from(window().fetch_with_request(&req))
        .await
        .map_err(|e| ApiError {
            status: 0,
            message: format!("network error: {e:?}"),
        })?;

    let resp: Response = resp_val.dyn_into().map_err(|_| ApiError {
        status: 0,
        message: "invalid fetch response".to_string(),
    })?;
    let status = resp.status();

    let text_promise = resp.text().map_err(|e| ApiError {
        status,
        message: format!("read error: {e:?}"),
    })?;
    let text_val = JsFuture::from(text_promise).await.map_err(|e| ApiError {
        status,
        message: format!("body error: {e:?}"),
    })?;
    let text = text_val.as_string().unwrap_or_default();

    let parsed: Value = if text.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text).unwrap_or_else(|_| serde_json::json!({ "raw": text }))
    };

    if !(200..300).contains(&status) {
        let mod_unavail_hdr = resp
            .headers()
            .get("x-monarr-module-unavailable")
            .ok()
            .flatten()
            .is_some();
        let msg = parsed
            .get("error")
            .or_else(|| parsed.get("message"))
            .and_then(|v| v.as_str())
            .map(ToString::to_string)
            .unwrap_or_else(|| {
                if text.trim().is_empty() {
                    format!("Request failed ({status})")
                } else {
                    text.chars().take(240).collect()
                }
            });
        let lower = msg.to_ascii_lowercase();
        let is_module_disabled = status == 503
            && (mod_unavail_hdr
                || lower.contains("disabled or unavailable")
                || lower.contains("is disabled")
                || lower.contains("not compiled")
                || lower.contains("module unavailable"));
        if status >= 500 && !is_module_disabled && !path.contains("/web/telemetry/") {
            report_client_error(path, &format!("HTTP {status}: {msg}"));
        }
        return Err(ApiError {
            status,
            message: msg,
        });
    }

    Ok(parsed)
}

fn api_base_init(method: &str) -> Result<(RequestInit, Headers), ApiError> {
    let opts = RequestInit::new();
    opts.set_method(method);
    opts.set_mode(RequestMode::SameOrigin);
    opts.set_credentials(RequestCredentials::Include);

    let headers = Headers::new().map_err(|e| ApiError {
        status: 0,
        message: format!("headers error: {e:?}"),
    })?;
    let _ = headers.set("Accept", "application/json");
    if let Some(tok) = get_token() {
        let _ = headers.set("Authorization", &format!("Bearer {tok}"));
    }
    Ok((opts, headers))
}

pub async fn api_req(method: &str, path: &str, body: Option<Value>) -> Result<Value, ApiError> {
    let (opts, headers) = api_base_init(method)?;
    if let Some(ref val) = body {
        let _ = headers.set("Content-Type", "application/json");
        let serialized = serde_json::to_string(val).map_err(|e| ApiError {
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

pub async fn api_post_urlencoded(path: &str, body: &str) -> Result<Value, ApiError> {
    let (opts, headers) = api_base_init("POST")?;
    let _ = headers.set("Content-Type", "application/x-www-form-urlencoded");
    opts.set_body(&JsValue::from_str(body));
    api_send_req(path, &opts, &headers).await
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

pub async fn api_delete(path: &str) -> Result<Value, ApiError> {
    api_req("DELETE", path, None).await
}

pub fn spawn_mutation(
    app: crate::state::AppState,
    method: &'static str,
    path: String,
    body: Option<Value>,
    ok_msg: &'static str,
    tick: Option<RwSignal<u64>>,
) {
    spawn_local(async move {
        match api_req(method, &path, body).await {
            Ok(_) => {
                app.toast("ok", ok_msg);
                if let Some(t) = tick {
                    t.update(|n| *n += 1);
                } else {
                    app.trigger_refresh();
                }
            }
            Err(e) => app.toast("danger", e.to_string()),
        }
    });
}

pub fn report_client_error(tab: &str, message: &str) {
    let tab_s = tab.to_string();
    let msg_s = message.to_string();
    spawn_local(async move {
        let _ = api_post(
            "/api/v1/web/telemetry/client-error",
            serde_json::json!({
                "severity": "error",
                "kind": "wasm_ui_error",
                "source": "monarr-ui",
                "tab": tab_s,
                "message": msg_s,
            }),
        )
        .await;
    });
}

// ---- WebSocket Events Stream ----

pub fn start_events_ws(ws_state: RwSignal<String>, on_event: impl Fn(Value) + Clone + 'static) {
    let loc = window().location();
    let proto = if loc.protocol().unwrap_or_default() == "https:" {
        "wss:"
    } else {
        "ws:"
    };
    let host = loc.host().unwrap_or_else(|_| "127.0.0.1:8787".to_string());
    let mut url = format!("{proto}//{host}/ws/events");
    if let Some(tok) = get_token() {
        if let Some(encoded) = js_sys::encode_uri_component(&tok).as_string() {
            url.push_str(&format!("?token={encoded}"));
        }
    }

    ws_state.set("connecting".to_string());
    let Ok(ws) = WebSocket::new(&url) else {
        ws_state.set("error".to_string());
        return;
    };

    let ws_open = ws_state;
    let onopen = Closure::<dyn FnMut()>::new(move || {
        ws_open.set("live".to_string());
    });
    ws.set_onopen(Some(onopen.as_ref().unchecked_ref()));
    onopen.forget();

    let on_event_msg = on_event.clone();
    let onmsg = Closure::<dyn FnMut(MessageEvent)>::new(move |ev: MessageEvent| {
        if let Some(txt) = ev.data().as_string() {
            if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                on_event_msg(val);
            }
        }
    });
    ws.set_onmessage(Some(onmsg.as_ref().unchecked_ref()));
    onmsg.forget();

    let ws_err = ws_state;
    let onerr = Closure::<dyn FnMut(ErrorEvent)>::new(move |_ev: ErrorEvent| {
        ws_err.set("error".to_string());
    });
    ws.set_onerror(Some(onerr.as_ref().unchecked_ref()));
    onerr.forget();

    let ws_close = ws_state;
    let cb_clone = on_event;
    let onclose = Closure::<dyn FnMut(CloseEvent)>::new(move |_ev: CloseEvent| {
        ws_close.set("reconnecting".to_string());
        let retry_state = ws_close;
        let retry_cb = cb_clone.clone();
        let retry = Closure::once(move || {
            start_events_ws(retry_state, retry_cb);
        });
        let _ = window().set_timeout_with_callback_and_timeout_and_arguments_0(
            retry.as_ref().unchecked_ref(),
            3500,
        );
        retry.forget();
    });
    ws.set_onclose(Some(onclose.as_ref().unchecked_ref()));
    onclose.forget();

    // Keep handle alive on window so GC never closes active socket prematurely.
    let _ = js_sys::Reflect::set(&window(), &JsValue::from_str("__monarrWs"), &ws);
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
                            match JsFuture::from(promise).await {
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

pub fn download_text_file(filename: &str, mime: &str, content: &str) {
    let arr = js_sys::Array::new();
    arr.push(&JsValue::from_str(content));
    let bag = web_sys::BlobPropertyBag::new();
    bag.set_type(mime);
    if let Ok(blob) = web_sys::Blob::new_with_str_sequence_and_options(&arr, &bag) {
        if let Ok(url) = web_sys::Url::create_object_url_with_blob(&blob) {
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
        return format!(
            "{:04}-{:02}-{:02} {:02}:{:02}",
            d.get_full_year(),
            d.get_month() + 1,
            d.get_date(),
            d.get_hours(),
            d.get_minutes(),
        );
    }
    if t.len() >= 16 && t.as_bytes().get(10) == Some(&b'T') {
        return format!("{} {}", &t[..10], &t[11..16]);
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
        return (String::new(), t.to_string(), format!("Date: {t}"));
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
            format!("{}m ago", s / 60)
        } else if s < 86_400 {
            format!("{}h ago", s / 3600)
        } else if s < 86_400 * 30 {
            format!("{}d ago", s / 86_400)
        } else if s < 86_400 * 365 {
            format!("{}mo ago", s / (86_400 * 30))
        } else {
            format!("{}y ago", s / (86_400 * 365))
        }
    } else {
        let s = (-diff_s) as u64;
        if s < 60 {
            "in <1m".to_string()
        } else if s < 3600 {
            format!("in {}m", s / 60)
        } else if s < 86_400 {
            format!("in {}h", s / 3600)
        } else {
            format!("in {}d", s / 86_400)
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
        format!("{year:04}-{month:02}-{day:02} {hour24:02}:{min:02}")
    } else {
        let (ampm, hour12) = match hour24 {
            0 => ("AM", 12),
            1..=11 => ("AM", hour24),
            12 => ("PM", 12),
            _ => ("PM", hour24 - 12),
        };
        format!("{} {day}, {hour12:02}:{min:02} {ampm}", MONTHS[month_idx])
    };
    let full_tooltip =
        format!("Local: {year:04}-{month:02}-{day:02} {hour24:02}:{min:02}:{sec:02} · UTC: {t}");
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
        _ => {
            let mut chars = c.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        }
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
            _ if orig_rest.chars().any(char::is_uppercase) => orig_rest.to_string(),
            _ if orig_rest.len() <= 4 => orig_rest.to_ascii_uppercase(),
            _ => {
                let mut chars = orig_rest.chars();
                match chars.next() {
                    Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                    None => "IRC".to_string(),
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
            format!("Prowlarr #{s}")
        };
        (label, "Prowlarr".to_string())
    } else if let Some(suffix) = id_lc.strip_prefix("jackett:") {
        let s = id.get(8..).unwrap_or(suffix).trim();
        let label = if s.is_empty() {
            "Jackett".to_string()
        } else {
            format!("Jackett #{s}")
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
        parts.push(format!("S{season:02}E{episode:02}"));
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
        format!(
            "{:02}:{:02}:{:02}",
            d.get_hours(),
            d.get_minutes(),
            d.get_seconds()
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
            parts.push(format!("{}: {rendered}", k.replace('_', " ")));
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

pub fn fmt_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut val = bytes as f64;
    let mut idx = 0usize;
    while val >= 1024.0 && idx < UNITS.len() - 1 {
        val /= 1024.0;
        idx += 1;
    }
    format!("{val:.2} {}", UNITS[idx])
}

pub fn fmt_speed(bps: u64) -> String {
    if bps == 0 {
        return "0 B/s".to_string();
    }
    format!("{}/s", fmt_bytes(bps))
}

pub fn fmt_duration(secs: i64) -> String {
    if secs <= 0 {
        return "0s".to_string();
    }
    let d = secs / 86400;
    let h = (secs % 86400) / 3600;
    let m = (secs % 3600) / 60;
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else if m > 0 {
        format!("{m}m")
    } else {
        format!("{secs}s")
    }
}

pub fn url_encode(raw: &str) -> String {
    js_sys::encode_uri_component(raw)
        .as_string()
        .unwrap_or_else(|| raw.to_string())
}
