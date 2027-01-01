use crate::api::{
    b_field, fmt_fixed0, fmt_fixed2, get_token, s_field, spawn_req_res, url_encode, window,
};
use crate::components::dom::{self, IconKind};
use crate::components::modals::ui_kit as k;
use crate::components::primitives::on_virtual_scroll;
use crate::json_lite::{json, Value};
use crate::state::{AppState, DangerConfirmReq};
use leptos::prelude::*;
use std::collections::BTreeSet;
use std::rc::Rc;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;

// ---------------------------------------------------------------------------
// Idempotent Create Intent
// ---------------------------------------------------------------------------

/// Reuses a deterministic client-side ID for unchanged retries until success.
#[derive(Clone, Copy)]
pub(crate) struct CreateIntent {
    pub busy: RwSignal<bool>,
    pub retry: RwSignal<Option<(Value, String)>>,
}

impl CreateIntent {
    pub fn new() -> Self {
        Self {
            busy: crate::components::dom::sig_bool(false),
            retry: RwSignal::new(None),
        }
    }

    pub fn identify(self, prefix: &str, mut body: Value) -> Value {
        let id = self
            .retry
            .get_untracked()
            .filter(|(last, _)| *last == body)
            .map(|(_, id)| id)
            .unwrap_or_else(|| {
                crate::api::sbuf!(
                    prefix,
                    js_sys::Date::now() as u64,
                    "-",
                    (js_sys::Math::random() * 9_007_199_254_740_992.0) as u64
                )
            });
        self.retry.set(Some((body.clone(), id.clone())));
        if let Some(obj) = body.as_object_mut() {
            obj.set_val("id", Value::from(id));
        }
        body
    }
}

// ---------------------------------------------------------------------------
// Pure Helpers (Formatting, Security Checks, Regex, DVR & Playout)
// ---------------------------------------------------------------------------

pub(crate) fn valid_client_network(input: &str) -> bool {
    let (address, mask) = input
        .split_once('/')
        .map_or((input, None), |(net, bits)| (net, Some(bits.trim())));
    let Ok(ip) = address.trim().parse::<std::net::IpAddr>() else {
        return false;
    };
    mask.is_none_or(|bits| {
        bits.parse::<u8>()
            .is_ok_and(|n| n <= if ip.to_canonical().is_ipv4() { 32 } else { 128 })
    })
}

pub(crate) fn fmt_bitrate(bps: u64) -> String {
    if bps == 0 {
        "0 kbps".to_string()
    } else if bps >= 1_000_000 {
        crate::api::fmt_suf(&fmt_fixed2((bps as f64) / 1_000_000.0), " Mbps")
    } else if bps >= 1_000 {
        crate::api::fmt_suf(&fmt_fixed0((bps as f64) / 1_000.0), " kbps")
    } else {
        crate::api::fmt_suf(&bps, " bps")
    }
}

pub(crate) fn now_epoch_secs() -> i64 {
    (js_sys::Date::now() / 1000.0).floor() as i64
}

pub(crate) fn now_ms() -> f64 {
    js_sys::Date::now()
}

pub(crate) fn fmt_epoch_hm(epoch: i64) -> String {
    if epoch <= 0 {
        return "—".to_string();
    }
    let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64((epoch as f64) * 1000.0));
    crate::api::sbuf!(
        crate::api::PadVal(&d.get_hours(), 2),
        ":",
        crate::api::PadVal(&d.get_minutes(), 2)
    )
}

pub(crate) fn fmt_epoch_date(epoch: i64) -> String {
    if epoch <= 0 {
        return "—".to_string();
    }
    let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64((epoch as f64) * 1000.0));
    crate::api::sbuf!(
        crate::api::PadVal(&d.get_full_year(), 4),
        "-",
        crate::api::PadVal(&(d.get_month() + 1), 2),
        "-",
        crate::api::PadVal(&d.get_date(), 2)
    )
}

pub(crate) fn fmt_epoch_day_label(epoch: i64, now_secs: i64) -> String {
    if epoch <= 0 {
        return "—".to_string();
    }
    let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64((epoch as f64) * 1000.0));
    let n = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64((now_secs as f64) * 1000.0));
    let d_key = days_from_civil(d.get_full_year() as i32, d.get_month() + 1, d.get_date());
    let n_key = days_from_civil(n.get_full_year() as i32, n.get_month() + 1, n.get_date());
    match d_key - n_key {
        0 => "Today".to_string(),
        1 => "Tomorrow".to_string(),
        -1 => "Yesterday".to_string(),
        _ => {
            const DOW: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
            const MON: [&str; 12] = [
                "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
            ];
            let dow = DOW.get(d.get_day() as usize).copied().unwrap_or("");
            let mon = MON.get(d.get_month() as usize).copied().unwrap_or("");
            crate::api::sbuf!(dow, ", ", mon, " ", d.get_date())
        }
    }
}

pub(crate) fn fmt_epoch_short_date(epoch: i64) -> String {
    if epoch <= 0 {
        return "—".to_string();
    }
    const MON: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64((epoch as f64) * 1000.0));
    let mon = MON.get(d.get_month() as usize).copied().unwrap_or("");
    crate::api::sbuf!(mon, " ", d.get_date())
}

pub(crate) fn fmt_duration_short(secs: i64) -> String {
    let s = secs.max(0);
    if s < 60 {
        "under 1m".to_string()
    } else if s < 3600 {
        crate::api::fmt_suf(&(s / 60), "m")
    } else {
        let h = s / 3600;
        let m = (s % 3600) / 60;
        if m == 0 {
            crate::api::fmt_suf(&h, "h")
        } else {
            crate::api::sbuf!(h, "h ", m, "m")
        }
    }
}

pub(crate) fn fmt_rel_age(loaded_ms: f64, now_millis: f64) -> String {
    if loaded_ms <= 0.0 || !loaded_ms.is_finite() {
        return "Syncing…".to_string();
    }
    let diff_s = ((now_millis - loaded_ms) / 1000.0).max(0.0).floor() as i64;
    if diff_s < 45 {
        "Updated just now".to_string()
    } else if diff_s < 3600 {
        crate::api::fmt_wrap("Updated ", &(diff_s / 60), "m ago")
    } else if diff_s < 86_400 {
        crate::api::fmt_wrap("Updated ", &(diff_s / 3600), "h ago")
    } else {
        crate::api::fmt_wrap("Updated ", &(diff_s / 86_400), "d ago")
    }
}

pub(crate) fn expiry_badge(exp_epoch: i64) -> (&'static str, String) {
    if exp_epoch <= 0 {
        return ("info", "No expiry".to_string());
    }
    let diff = exp_epoch - now_epoch_secs();
    if diff <= 0 {
        (
            "danger",
            crate::api::fmt_pre("Expired ", &fmt_epoch_date(exp_epoch)),
        )
    } else if diff <= 7 * 86_400 {
        let days = (diff / 86_400).max(1);
        ("warn", crate::api::fmt_wrap("Expires in ", &days, "d"))
    } else {
        (
            "ok",
            crate::api::fmt_pre("Exp ", &fmt_epoch_date(exp_epoch)),
        )
    }
}

pub(crate) fn adult_group_ids(groups: &[Value]) -> BTreeSet<String> {
    groups
        .iter()
        .filter(|g| b_field(g, &["is_adult", "adult"]))
        .map(|g| s_field(g, &["id"]).to_string())
        .filter(|id| !id.is_empty())
        .collect()
}

pub(crate) fn is_channel_adult(ch: &Value, adult_groups: &BTreeSet<String>) -> bool {
    if b_field(ch, &["is_adult", "adult"]) {
        return true;
    }
    let gid = s_field(ch, &["group_id"]);
    !gid.is_empty() && adult_groups.contains(gid)
}

pub(crate) fn reorder_vec(items: &mut Vec<Value>, from: usize, to: usize) {
    if from < items.len() && to < items.len() && from != to {
        let item = items.remove(from);
        items.insert(to, item);
    }
}

pub(crate) fn current_origin() -> String {
    window()
        .location()
        .origin()
        .unwrap_or_else(|_| "http://localhost:8787".to_string())
}

pub(crate) fn escape_regex_literal(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for ch in input.chars() {
        if matches!(
            ch,
            '\\' | '.' | '+' | '*' | '?' | '^' | '$' | '(' | ')' | '[' | ']' | '{' | '}' | '|'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

pub(crate) fn unescape_regex_literal(rx: &str) -> Option<String> {
    if rx.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(rx.len());
    let mut chars = rx.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            let next = chars.next()?;
            if matches!(
                next,
                '\\' | '.'
                    | '+'
                    | '*'
                    | '?'
                    | '^'
                    | '$'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '|'
                    | ' '
                    | '-'
                    | '/'
            ) {
                out.push(next);
            } else {
                return None;
            }
        } else if matches!(
            ch,
            '.' | '+' | '*' | '?' | '^' | '$' | '(' | ')' | '[' | ']' | '{' | '}' | '|'
        ) {
            return None;
        } else {
            out.push(ch);
        }
    }
    Some(out)
}

pub(crate) fn channel_monogram(name: &str) -> String {
    let mut out = String::with_capacity(2);
    for word in name.split(|c: char| !c.is_alphanumeric()) {
        if let Some(ch) = word.chars().next() {
            for up in ch.to_uppercase() {
                out.push(up);
                if out.chars().count() >= 2 {
                    return out;
                }
            }
        }
    }
    if out.is_empty() {
        "TV".to_string()
    } else {
        out
    }
}

/// Only allow same-origin signed logo proxy paths (`/livetv/logo/...`).
pub(crate) fn safe_logo_src(raw: &str) -> Option<String> {
    let t = raw.trim();
    (t.starts_with("/livetv/logo/") && !t.contains('\\') && !t.contains(".."))
        .then(|| t.to_string())
}

pub(crate) fn dvr_progress_pct(start: i64, stop: i64, now_secs: i64) -> f64 {
    if stop <= start {
        return 0.0;
    }
    (((now_secs - start) as f64 / (stop - start) as f64) * 100.0).clamp(0.0, 100.0)
}

pub(crate) fn dvr_countdown_label(status: &str, start: i64, stop: i64, now_secs: i64) -> String {
    match status {
        "recording" | "remuxing" => {
            if stop > now_secs {
                crate::api::fmt_suf(&fmt_duration_short(stop - now_secs), " left")
            } else {
                "Wrapping up…".to_string()
            }
        }
        "scheduled" => {
            if start > now_secs {
                crate::api::fmt_pre("Starts in ", &fmt_duration_short(start - now_secs))
            } else {
                "Starting now…".to_string()
            }
        }
        _ => String::new(),
    }
}

#[inline(never)]
fn has_ascii_icase(haystack: &str, needle: &str) -> bool {
    let (hb, nb) = (haystack.as_bytes(), needle.as_bytes());
    hb.len() >= nb.len()
        && (0..=hb.len() - nb.len()).any(|i| hb[i..i + nb.len()].eq_ignore_ascii_case(nb))
}

#[inline(never)]
pub(crate) fn classify_watch_error(raw: &str) -> (&'static str, String) {
    let (kind, msg) = if has_ascii_icase(raw, "browser")
        || has_ascii_icase(raw, "mse")
        || has_ascii_icase(raw, "codec")
    {
        (
            "browser",
            "This browser cannot decode the direct stream codec. Try Transcode (H.264).",
        )
    } else if has_ascii_icase(raw, "device")
        || has_ascii_icase(raw, "encoder")
        || has_ascii_icase(raw, "vaapi")
        || has_ascii_icase(raw, "502")
    {
        (
            "device",
            "The hardware encoder or upstream source stopped responding.",
        )
    } else if has_ascii_icase(raw, "unsupported")
        || has_ascii_icase(raw, "422")
        || has_ascii_icase(raw, "incompatible")
    {
        (
            "unsupported",
            "This stream format is incompatible with direct playback. Switch to Transcode.",
        )
    } else {
        (
            "server",
            "Playback could not start. The channel may be off air or all tuner slots are busy.",
        )
    };
    let detail = raw.trim();
    if detail.is_empty() {
        (kind, msg.to_string())
    } else {
        (kind, crate::api::sbuf!(msg, " (", detail, ")"))
    }
}

pub(crate) fn parse_playout_items(raw: &str) -> Result<Vec<Value>, String> {
    let mut items = Vec::new();
    for part in raw.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut it = trimmed.split(':').map(str::trim);
        let (Some(fid), Some(dur_str), extra, None) = (it.next(), it.next(), it.next(), it.next())
        else {
            return Err("Invalid slot format (use id:seconds or id:seconds:filler)".into());
        };
        if fid.is_empty() {
            return Err("Slot media ID cannot be empty".into());
        }
        let filler = match extra {
            None => false,
            Some(f) if f.eq_ignore_ascii_case("filler") || f == "true" || f == "1" => true,
            Some(_) => return Err("Invalid filler flag (use :filler)".into()),
        };
        let Ok(secs) = dur_str.parse::<i64>() else {
            return Err("Slot duration must be a whole number of seconds".into());
        };
        if secs <= 0 {
            return Err("Slot duration must be greater than 0".into());
        }
        items.push(json!({
            "media_file_id": fid,
            "duration_secs": secs,
            "is_filler": filler,
        }));
    }
    if items.is_empty() {
        return Err("Enter at least one schedule slot".into());
    }
    Ok(items)
}

pub(crate) fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = y as i64 - i64::from(m <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = m as u64;
    let doy = (153 * (if mp > 2 { mp - 3 } else { mp + 9 }) + 2) / 5 + d as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

fn nth_sunday_utc(year: i32, month: u32, nth: u32, utc_hour: i64) -> i64 {
    let first = days_from_civil(year, month, 1);
    let dow = (first + 4).rem_euclid(7) as u32;
    let first_sun = 1 + (7 - dow) % 7;
    let day = first_sun + 7 * (nth - 1);
    days_from_civil(year, month, day) * 86_400 + utc_hour * 3600
}

fn last_sunday_utc(year: i32, month: u32, days_in_month: u32, utc_hour: i64) -> i64 {
    let last = days_from_civil(year, month, days_in_month);
    let dow = (last + 4).rem_euclid(7) as u32;
    let day = days_in_month - dow;
    days_from_civil(year, month, day) * 86_400 + utc_hour * 3600
}

pub(crate) fn playout_timezone_spec_for_year(raw: &str, base_year: i32) -> Value {
    let name = raw.trim();
    let name = if name.is_empty() { "UTC" } else { name };
    let (std_off, dst_opt, is_uk) = match name {
        "America/New_York" => (-18_000, Some(-14_400), false),
        "America/Chicago" => (-21_600, Some(-18_000), false),
        "America/Los_Angeles" => (-28_800, Some(-25_200), false),
        "Europe/London" => (0, Some(3_600), true),
        _ => (
            name.strip_prefix("UTC")
                .and_then(|r| r.parse::<i32>().ok())
                .map(|h| h.saturating_mul(3600))
                .unwrap_or(0),
            None,
            false,
        ),
    };
    let mut transitions = Vec::new();
    if let Some(dst_off) = dst_opt {
        for y in base_year..=(base_year + 1) {
            if is_uk {
                transitions.push(json!({
                    "at_utc": last_sunday_utc(y, 3, 31, 1),
                    "offset_secs": dst_off,
                }));
                transitions.push(json!({
                    "at_utc": last_sunday_utc(y, 10, 31, 1),
                    "offset_secs": std_off,
                }));
            } else {
                transitions.push(json!({
                    "at_utc": nth_sunday_utc(y, 3, 2, 2) - std_off as i64,
                    "offset_secs": dst_off,
                }));
                transitions.push(json!({
                    "at_utc": nth_sunday_utc(y, 11, 1, 2) - dst_off as i64,
                    "offset_secs": std_off,
                }));
            }
        }
    }
    json!({
        "name": name,
        "standard_offset_secs": std_off,
        "dst_offset_secs": dst_opt.map(Value::from).unwrap_or(Value::Null),
        "transitions": transitions
    })
}

pub(crate) fn playout_timezone_spec(raw: &str) -> Value {
    let year = js_sys::Date::new_0().get_utc_full_year() as i32;
    playout_timezone_spec_for_year(raw, year)
}

// ---------------------------------------------------------------------------
// Async Helpers (Generation-Guarded, Disposal-Safe)
// ---------------------------------------------------------------------------

fn fetch_result_gen(
    gen_sig: RwSignal<u64>,
    my_gen: u64,
    url: String,
    on_result: Box<dyn FnOnce(Result<Value, crate::api::ApiError>)>,
) {
    spawn_req_res(
        "GET",
        url,
        None,
        Box::new(move |res| {
            if gen_sig.try_get_untracked() != Some(my_gen) {
                return;
            }
            on_result(res);
        }),
    );
}

pub(crate) fn fetch_json_gen(
    gen_sig: RwSignal<u64>,
    my_gen: u64,
    url: String,
    on_ok: Box<dyn FnOnce(Value)>,
    on_err: Box<dyn FnOnce(u16, String)>,
) {
    fetch_result_gen(
        gen_sig,
        my_gen,
        url,
        Box::new(move |res| match res {
            Ok(v) => on_ok(v),
            Err(e) => on_err(e.status, e.message),
        }),
    );
}

/// Keep pagination metadata and distinguish a verified empty list from a missing one.
pub(crate) fn fetch_rows_gen(
    gen_sig: RwSignal<u64>,
    my_gen: u64,
    url: String,
    keys: &'static [&'static str],
    on_ok: Box<dyn FnOnce(Value, Vec<Value>)>,
    on_err: Box<dyn FnOnce(u16, String)>,
) {
    fetch_result_gen(
        gen_sig,
        my_gen,
        url,
        Box::new(move |res| match res {
            Ok(v) => {
                let rows = v
                    .as_array()
                    .or_else(|| keys.iter().find_map(|key| v.get(*key)?.as_array()))
                    .cloned();
                match rows {
                    Some(rows) => on_ok(v, rows),
                    None => on_err(0, "The server returned an invalid list.".into()),
                }
            }
            Err(e) => on_err(e.status, e.message),
        }),
    );
}

pub(crate) fn fetch_json(
    url: String,
    on_ok: Box<dyn FnOnce(Value)>,
    on_err: Option<Box<dyn FnOnce(u16, String)>>,
) {
    spawn_req_res(
        "GET",
        url,
        None,
        Box::new(move |res| match res {
            Ok(v) => on_ok(v),
            Err(e) => {
                if let Some(cb) = on_err {
                    cb(e.status, e.message);
                }
            }
        }),
    );
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_api(
    app: AppState,
    method: &'static str,
    ep: String,
    body: Value,
    ok_msg: &'static str,
    err_prefix: &'static str,
    refresh: bool,
    on_ok: Option<Box<dyn FnOnce(Value)>>,
    on_finally: Option<Box<dyn FnOnce()>>,
) {
    let (http_method, req_body) = match method {
        "PUT" => ("PUT", Some(body)),
        "DELETE" => ("DELETE", None),
        _ => ("POST", Some(body)),
    };
    spawn_req_res(
        http_method,
        ep,
        req_body,
        Box::new(move |res| {
            match res {
                Ok(v) => {
                    if let Some(cb) = on_ok {
                        cb(v);
                    }
                    if !ok_msg.is_empty() {
                        app.toast("ok", ok_msg);
                    }
                    if refresh {
                        app.trigger_refresh();
                    }
                }
                Err(e) => app.toast("danger", crate::api::sbuf!(err_prefix, ": ", e)),
            }
            if let Some(fin) = on_finally {
                fin();
            }
        }),
    );
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn ask_danger(
    app: AppState,
    title: &'static str,
    subtitle: String,
    blast_summary: String,
    confirm_label: &'static str,
    endpoint: String,
    method: &'static str,
    payload: Value,
    on_done_msg: &'static str,
) {
    app.danger_confirm.set(Some(DangerConfirmReq {
        title: title.to_string(),
        subtitle,
        blast_summary,
        confirm_label: confirm_label.to_string(),
        ack_label: None,
        endpoint,
        method: method.to_string(),
        payload,
        on_done_msg: on_done_msg.to_string(),
    }));
}

fn navigate_vod_download(vod_id: &str, episode_id: &str, wt: &str) {
    let mut qs = String::new();
    if !wt.is_empty() {
        qs.push_str(&crate::api::fmt_pre("?wt=", &url_encode(wt)));
    }
    if !episode_id.is_empty() {
        qs.push_str(if qs.is_empty() { "?" } else { "&" });
        qs.push_str(&crate::api::fmt_pre("episode_id=", &url_encode(episode_id)));
    }
    let path = crate::api::sbuf!("/api/v1/livetv/vod/", url_encode(vod_id), "/download", qs);
    let _ = window().location().set_href(&path);
}

pub(crate) fn trigger_vod_download(app: AppState, vod_id: String, episode_id: String) {
    if get_token().is_some() {
        let body = json!({ "scope": "vod_download", "id": vod_id });
        spawn_req_res(
            "POST",
            "/api/v1/livetv/watch-ticket".into(),
            Some(body),
            Box::new(move |res| match res {
                Ok(v) => navigate_vod_download(&vod_id, &episode_id, s_field(&v, &["wt"])),
                Err(e) => app.toast(
                    "danger",
                    crate::api::fmt_pre("Download ticket failed: ", &e),
                ),
            }),
        );
    } else {
        navigate_vod_download(&vod_id, &episode_id, "");
    }
}

pub(crate) fn group_options(
    app: AppState,
    groups: RwSignal<Vec<Value>>,
    empty_lbl: &'static str,
) -> Box<dyn Fn() -> Vec<(String, String)> + Send + Sync> {
    Box::new(move || {
        let incog = app.incognito.get();
        let mut opts = vec![(String::new(), empty_lbl.to_string())];
        for g in groups.get() {
            if !(incog && b_field(&g, &["is_adult", "adult"])) {
                opts.push((
                    s_field(&g, &["id"]).to_string(),
                    s_field(&g, &["name"]).to_string(),
                ));
            }
        }
        opts
    })
}

pub(crate) fn named_options(
    sig: RwSignal<Vec<Value>>,
    empty_lbl: &'static str,
    limit: usize,
) -> Box<dyn Fn() -> Vec<(String, String)> + Send + Sync> {
    Box::new(move || {
        let mut opts = vec![(String::new(), empty_lbl.to_string())];
        for item in sig.get().into_iter().take(limit) {
            opts.push((
                s_field(&item, &["id"]).to_string(),
                s_field(&item, &["name"]).to_string(),
            ));
        }
        opts
    })
}

pub(crate) fn channel_options(
    sig: RwSignal<Vec<Value>>,
    empty_lbl: &'static str,
) -> Box<dyn Fn() -> Vec<(String, String)> + Send + Sync> {
    Box::new(move || {
        let mut opts = vec![(String::new(), empty_lbl.to_string())];
        for ch in sig.get() {
            let id = s_field(&ch, &["id"]).to_string();
            let name = s_field(&ch, &["name"]).to_string();
            let num = crate::api::f_field(&ch, &["channel_number"]);
            let label = if num > 0.0 {
                crate::api::sbuf!(crate::api::fmt_trimmed2(num), " · ", name)
            } else {
                name
            };
            opts.push((id, label));
        }
        opts
    })
}

// ---------------------------------------------------------------------------
// Non-Generic AnyView Primitives (Zero Leptos `style=...` attributes)
// ---------------------------------------------------------------------------

#[inline(never)]
pub(crate) fn view_head(headline: AnyView, actions: Vec<AnyView>) -> AnyView {
    crate::components::dom::el2(
        "workspace-heading lt-view-head",
        headline,
        dom::el("lt-action-row", actions),
    )
}

#[inline(never)]
pub(crate) fn card(kids: Vec<AnyView>) -> AnyView {
    dom::section("card lt-card", kids)
}

pub(crate) fn section_head(
    title: &'static str,
    count_text: String,
    right: Vec<AnyView>,
) -> AnyView {
    let mut kids = vec![dom::h3_t("", title.to_string())];
    if !count_text.is_empty() {
        kids.push(dom::span_t("lt-head-count", count_text));
    }
    if !right.is_empty() {
        kids.push(dom::el("lt-head-actions", right));
    }
    dom::el("sheet-head lt-sheet-head", kids)
}

pub(crate) fn sens(text: String) -> AnyView {
    k::span("sensitive-text", text)
}

pub(crate) fn strong_sens(text: String) -> AnyView {
    dom::strong_cls("sensitive-text", text)
}

pub(crate) fn field(label: &'static str, ctrl: AnyView) -> AnyView {
    dom::label_field("", label, ctrl)
}

pub(crate) fn two_col(a: AnyView, b: AnyView) -> AnyView {
    crate::components::dom::el2("lt-two-col", a, b)
}

pub(crate) fn seg_tab(
    active: Box<dyn Fn() -> bool + Send + Sync>,
    label: &'static str,
    on_click: Box<dyn Fn()>,
) -> AnyView {
    dom::tab_btn_dyn(active, Box::new(move || label.to_string()), on_click)
}

pub(crate) fn btn_d(
    cls: &'static str,
    label: String,
    dis: Box<dyn Fn() -> bool + Send + Sync>,
    on_click: Box<dyn Fn()>,
) -> AnyView {
    dom::btn_dyn_boxed(
        Box::new(move || cls),
        dis,
        Box::new(move || label.clone()),
        on_click,
    )
}

#[inline(never)]
pub(crate) fn btn_kids_pos(
    cls: &'static str,
    left_pct: String,
    width_pct: String,
    title: String,
    on_click: Box<dyn Fn()>,
    kids: Vec<AnyView>,
) -> AnyView {
    let ti = (!title.is_empty()).then_some(title);
    view! {
        <button
            class=cls
            type="button"
            style:left=left_pct
            style:width=width_pct
            title=ti
            on:click=move |_| on_click()
        >{kids}</button>
    }
    .into_any()
}

#[inline(never)]
pub(crate) fn spacer(px: f64) -> AnyView {
    let h = crate::api::fmt_suf(&fmt_fixed0(px.max(0.0)), "px");
    view! { <div class="lt-spacer" style:height=h aria-hidden="true"></div> }.into_any()
}

#[inline(never)]
pub(crate) fn abs_line(cls: &'static str, left_pct: f64) -> AnyView {
    let l = crate::api::fmt_suf(&fmt_fixed2(left_pct.clamp(0.0, 100.0)), "%");
    view! { <div class=cls style:left=l aria-hidden="true"></div> }.into_any()
}

#[inline(never)]
pub(crate) fn row_height(cls: &'static str, h_px: f64, kids: Vec<AnyView>) -> AnyView {
    let h = crate::api::fmt_suf(&fmt_fixed0(h_px), "px");
    view! { <div class=cls style:height=h>{kids}</div> }.into_any()
}

#[inline(never)]
pub(crate) fn progress_meter(pct: f64, tone: &'static str, label: &'static str) -> AnyView {
    let clamped = pct.clamp(0.0, 100.0);
    let w = crate::api::fmt_suf(&fmt_fixed0(clamped), "%");
    let val = fmt_fixed0(clamped);
    let fill_cls = match tone {
        "danger" => "lt-progress-fill danger",
        "warn" => "lt-progress-fill warn",
        "accent" => "lt-progress-fill accent",
        _ => "lt-progress-fill",
    };
    view! {
        <div
            class="lt-progress"
            role="progressbar"
            aria-label=label
            aria-valuemin="0"
            aria-valuemax="100"
            aria-valuenow=val
        >
            <span class=fill_cls style:width=w></span>
        </div>
    }
    .into_any()
}

pub(crate) struct Inp {
    pub ty: &'static str,
    pub cls: &'static str,
    pub ph: &'static str,
    pub ac: &'static str,
    pub min: &'static str,
    pub max: &'static str,
    pub step: &'static str,
    pub sig: RwSignal<String>,
    pub on_extra: Option<Box<dyn Fn()>>,
}

#[inline(never)]
pub(crate) fn input_ac(c: Inp) -> AnyView {
    let ac = (!c.ac.is_empty()).then_some(c.ac);
    let min = (!c.min.is_empty()).then_some(c.min);
    let max = (!c.max.is_empty()).then_some(c.max);
    let step = (!c.step.is_empty()).then_some(c.step);
    let aria = (c.ty == "search" && !c.ph.is_empty()).then_some(c.ph);
    let sig = c.sig;
    let extra = c.on_extra;
    view! {
        <input
            type=c.ty
            class=c.cls
            aria-label=aria
            placeholder=c.ph
            autocomplete=ac
            min=min
            max=max
            step=step
            prop:value=move || sig.get()
            on:input=move |ev| {
                sig.set(event_target_value(&ev));
                if let Some(f) = extra.as_ref() {
                    f();
                }
            }
        />
    }
    .into_any()
}

pub(crate) fn text_inp(cls: &'static str, ph: &'static str, sig: RwSignal<String>) -> AnyView {
    dom::input_sig("text", cls, ph, sig)
}

pub(crate) fn num_inp(
    cls: &'static str,
    ph: &'static str,
    min: &'static str,
    max: &'static str,
    step: &'static str,
    sig: RwSignal<String>,
) -> AnyView {
    input_ac(Inp {
        ty: "number",
        cls,
        ph,
        ac: "",
        min,
        max,
        step,
        sig,
        on_extra: None,
    })
}

pub(crate) fn select_aria(
    cls: &'static str,
    aria: &'static str,
    sig: RwSignal<String>,
    on_extra: Option<Box<dyn Fn()>>,
    opts: Box<dyn Fn() -> Vec<(String, String)> + Send + Sync>,
) -> AnyView {
    dom::select_ex(
        "",
        cls,
        aria,
        Box::new(move || sig.get()),
        Box::new(move |val| {
            sig.set(val);
            if let Some(f) = on_extra.as_ref() {
                f();
            }
        }),
        opts,
    )
}

pub(crate) fn checkbox_only_aria(
    aria_label: String,
    checked: Box<dyn Fn() -> bool + Send + Sync>,
    on_change: Box<dyn Fn(bool)>,
) -> AnyView {
    dom::checkbox_aria(aria_label, checked, on_change)
}

#[inline(never)]
pub(crate) fn error_banner(msg: String, on_retry: Box<dyn Fn()>) -> AnyView {
    dom::el_role(
        "banner warn lt-alert-row",
        "alert",
        String::new(),
        false,
        vec![dom::span_t("f-1", msg), k::btn("btn sm", "Retry", on_retry)],
    )
}

#[inline(never)]
pub(crate) fn loading_box(msg: &'static str) -> AnyView {
    dom::el_role(
        "lt-state-box",
        "status",
        String::new(),
        false,
        vec![
            dom::el_role("lt-spinner", "", String::new(), true, vec![]),
            dom::span_t("", msg.into()),
        ],
    )
}

pub(crate) fn empty_box(
    title: &'static str,
    detail: &'static str,
    action: Option<AnyView>,
) -> AnyView {
    let mut kids = vec![
        dom::icon(IconKind::Info, 20),
        dom::strong_t(title.to_string()),
    ];
    if !detail.is_empty() {
        kids.push(dom::p_t("field-hint", detail.to_string()));
    }
    if let Some(btn) = action {
        kids.push(crate::components::dom::el1("lt-empty-action", btn));
    }
    dom::el("lt-empty", kids)
}

#[inline(never)]
pub(crate) fn channel_avatar(
    name: &str,
    logo_signed_path: &str,
    size_cls: &'static str,
) -> AnyView {
    let mono = channel_monogram(name);
    let safe = safe_logo_src(logo_signed_path);
    let cls = match size_cls {
        "sm" => "lt-logo sm",
        "lg" => "lt-logo lg",
        _ => "lt-logo",
    };
    let Some(src) = safe else {
        return dom::el_role(
            cls,
            "",
            String::new(),
            true,
            vec![dom::span_t("lt-monogram", mono)],
        );
    };
    let broken = crate::components::dom::sig_bool(false);
    dom::el_role(
        cls,
        "",
        String::new(),
        true,
        vec![k::dyn_v(Box::new(move || {
            if broken.get() {
                dom::span_t("lt-monogram", mono.clone())
            } else {
                avatar_img(src.clone(), broken)
            }
        }))],
    )
}

#[inline(never)]
fn avatar_img(src: String, broken: RwSignal<bool>) -> AnyView {
    view! {
        <img
            src=src
            alt=""
            loading="lazy"
            on:error=move |_| {
                let _ = broken.try_set(true);
            }
        />
    }
    .into_any()
}

pub(crate) fn estimate_vlist_height(is_epg: bool) -> f64 {
    let w = window();
    let win_h = w
        .inner_height()
        .ok()
        .and_then(|v| v.as_f64())
        .filter(|h| *h > 0.0)
        .unwrap_or(820.0);
    let win_w = w
        .inner_width()
        .ok()
        .and_then(|v| v.as_f64())
        .filter(|x| *x > 0.0)
        .unwrap_or(1280.0);
    if win_w <= 900.0 {
        (win_h * 0.52).clamp(280.0, 520.0)
    } else if is_epg {
        (win_h - 330.0).min(win_h * 0.74).max(360.0)
    } else {
        (win_h - 310.0).min(win_h * 0.76).max(360.0)
    }
}

fn sync_vlist_height(
    vp_ref: NodeRef<leptos::html::Div>,
    vp_h: RwSignal<f64>,
    fallback_h: Option<f64>,
) {
    let ch = vp_ref
        .try_get_untracked()
        .flatten()
        .map(|el| el.client_height() as f64)
        .filter(|h| *h > 0.0);
    if let Some(h) = ch.or(fallback_h) {
        if vp_h
            .try_get_untracked()
            .is_some_and(|cur| (cur - h).abs() > 0.5)
        {
            let _ = vp_h.try_set(h);
        }
    }
}

#[inline(never)]
pub(crate) fn vlist_viewport(
    extra_cls: &'static str,
    role: &'static str,
    aria: &'static str,
    scroll_top: RwSignal<f64>,
    vp_h: RwSignal<f64>,
    body: AnyView,
) -> AnyView {
    let cls = if extra_cls.is_empty() {
        "vlist-viewport".to_string()
    } else {
        crate::api::fmt_pre("vlist-viewport ", &extra_cls)
    };
    let r = (!role.is_empty()).then_some(role);
    let a = (!aria.is_empty()).then_some(aria);
    let vp_ref = NodeRef::<leptos::html::Div>::new();
    let is_epg = extra_cls.split_whitespace().any(|c| c == "lt-epg-viewport");

    k::effect(Box::new(move || {
        if vp_ref.get().is_some() {
            sync_vlist_height(vp_ref, vp_h, None);
        }
    }));

    let raf_cb = Closure::<dyn FnMut(f64)>::new(move |_ts: f64| {
        sync_vlist_height(vp_ref, vp_h, None);
    });
    let raf_stored = StoredValue::new_local(raf_cb);
    let raf_id = raf_stored
        .with_value(|c| window().request_animation_frame(c.as_ref().unchecked_ref()))
        .ok();

    let on_resize = Closure::<dyn FnMut()>::new(move || {
        sync_vlist_height(vp_ref, vp_h, Some(estimate_vlist_height(is_epg)));
    });
    let resize_stored = StoredValue::new_local(on_resize);
    let _ = resize_stored.with_value(|c| {
        window().add_event_listener_with_callback("resize", c.as_ref().unchecked_ref())
    });

    on_cleanup(move || {
        let _ = resize_stored.with_value(|c| {
            window().remove_event_listener_with_callback("resize", c.as_ref().unchecked_ref())
        });
        resize_stored.dispose();
        if let Some(id) = raf_id {
            let _ = window().cancel_animation_frame(id);
        }
        raf_stored.dispose();
    });

    let scroll_handler = on_virtual_scroll(scroll_top);

    view! {
        <div
            node_ref=vp_ref
            class=cls
            role=r
            aria-label=a
            on:scroll=move |ev| {
                scroll_handler(ev);
                sync_vlist_height(vp_ref, vp_h, None);
            }
        >{body}</div>
    }
    .into_any()
}

#[inline(never)]
pub(crate) fn vlist_option(
    active: bool,
    row_h: f64,
    on_click: Box<dyn Fn()>,
    kids: Vec<AnyView>,
) -> AnyView {
    let cls = if active {
        "vlist-row active clickable"
    } else {
        "vlist-row clickable"
    };
    let click_rc = Rc::new(on_click);
    let key_rc = Rc::clone(&click_rc);
    let h = crate::api::fmt_suf(&fmt_fixed0(row_h), "px");
    view! {
        <div
            class=cls
            style:height=h
            role="option"
            tabindex="0"
            aria-selected=if active { "true" } else { "false" }
            on:click=move |_| click_rc()
            on:keydown=move |ev: web_sys::KeyboardEvent| {
                let key = ev.key();
                if key == "Enter" || key == " " {
                    ev.prevent_default();
                    key_rc();
                }
            }
        >{kids}</div>
    }
    .into_any()
}

#[inline(never)]
pub(crate) fn priority_row(
    idx: usize,
    len: usize,
    aria_lbl: String,
    bound_streams: RwSignal<Vec<Value>>,
    drag_from: RwSignal<Option<usize>>,
    drag_over: RwSignal<Option<usize>>,
    kids: Vec<AnyView>,
) -> AnyView {
    view! {
        <div
            class=move || if drag_over.get() == Some(idx) { "priority-row drag-over" } else { "priority-row" }
            role="listitem"
            tabindex="0"
            draggable="true"
            aria-label=aria_lbl
            on:keydown=move |ev: web_sys::KeyboardEvent| {
                if ev.alt_key() && ev.key() == "ArrowUp" && idx > 0 {
                    ev.prevent_default();
                    bound_streams.update(|l| reorder_vec(l, idx, idx - 1));
                } else if ev.alt_key() && ev.key() == "ArrowDown" && idx + 1 < len {
                    ev.prevent_default();
                    bound_streams.update(|l| reorder_vec(l, idx, idx + 1));
                }
            }
            on:dragstart=move |ev: web_sys::DragEvent| {
                drag_from.set(Some(idx));
                if let Some(dt) = ev.data_transfer() {
                    let _ = dt.set_data("text/plain", &idx.to_string());
                }
            }
            on:dragover=move |ev: web_sys::DragEvent| {
                ev.prevent_default();
                drag_over.set(Some(idx));
            }
            on:drop=move |ev: web_sys::DragEvent| {
                ev.prevent_default();
                if let Some(from) = drag_from.get_untracked() {
                    bound_streams.update(|l| reorder_vec(l, from, idx));
                }
                drag_from.set(None);
                drag_over.set(None);
            }
            on:dragend=move |_| {
                drag_from.set(None);
                drag_over.set(None);
            }
        >{kids}</div>
    }
    .into_any()
}

fn attach_escape_close(open_sig: RwSignal<Option<Value>>) {
    if let Some(app) = use_context::<AppState>() {
        let initial = app.escape_tick.get_untracked();
        k::effect(Box::new(move || {
            let cur = app.escape_tick.get();
            if cur != initial {
                let _ = open_sig.try_set(None);
            }
        }));
    }
}

pub(crate) fn dialog_modal(
    open_sig: RwSignal<Option<Value>>,
    card_cls: &'static str,
    title: String,
    body: Vec<AnyView>,
    foot: Vec<AnyView>,
) -> AnyView {
    attach_escape_close(open_sig);
    let aria_title = title.clone();
    k::modal_shell(
        "backdrop confirm-layer",
        card_cls,
        aria_title,
        Box::new(move || open_sig.set(None)),
        vec![
            dom::h3_t("", title),
            dom::btn_kids(
                "btn sm ghost",
                "Close".to_string(),
                "Close".to_string(),
                Box::new(move || open_sig.set(None)),
                vec![dom::icon(IconKind::Close, 16)],
            ),
        ],
        body,
        Some(foot),
    )
}

pub(crate) fn reveal_modal(
    revealed_secret: RwSignal<Option<Value>>,
    body: Vec<AnyView>,
) -> AnyView {
    attach_escape_close(revealed_secret);
    k::modal_shell(
        "backdrop confirm-layer",
        "modal-card narrow",
        "One-time client secret".to_string(),
        Box::new(move || revealed_secret.set(None)),
        vec![
            crate::components::dom::el2(
                "",
                crate::components::dom::el2(
                    "flex g-6",
                    dom::icon(IconKind::Lock, 17),
                    crate::components::dom::h3_s("", "Save these credentials now"),
                ),
                crate::components::dom::div_s(
                    "card-sub",
                    "Monarr only stores salted hashes. These secrets cannot be viewed again.",
                ),
            ),
            dom::btn_kids(
                "btn sm ghost",
                "Close".to_string(),
                "Close".to_string(),
                Box::new(move || revealed_secret.set(None)),
                vec![dom::icon(IconKind::Close, 16)],
            ),
        ],
        body,
        Some(vec![k::btn(
            "btn primary",
            "I saved these credentials",
            Box::new(move || revealed_secret.set(None)),
        )]),
    )
}

pub(crate) fn provider_setup(app: AppState, title: &'static str, detail: &'static str) -> AnyView {
    dom::empty_state_actions(
        title,
        detail,
        vec![dom::btn(
            "btn primary",
            "Open Sources & Clients",
            move || {
                app.navigate(crate::state::Route::Ops(crate::state::OpsTab::LiveTv(
                    crate::state::LiveTvSubTab::Endpoints,
                )));
            },
        )],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn livetv_reorder_and_adult_filter_helpers() {
        let mut vals = vec![json!("a"), json!("b"), json!("c")];
        reorder_vec(&mut vals, 0, 2);
        assert_eq!(vals, vec![json!("b"), json!("c"), json!("a")]);
        reorder_vec(&mut vals, 5, 1);
        assert_eq!(vals, vec![json!("b"), json!("c"), json!("a")]);

        let groups = vec![
            json!({ "id": "g1", "is_adult": true }),
            json!({ "id": "g2", "adult": false }),
        ];
        let adult = adult_group_ids(&groups);
        assert!(adult.contains("g1"));
        assert!(!adult.contains("g2"));
        assert!(is_channel_adult(&json!({ "group_id": "g1" }), &adult));
        assert!(is_channel_adult(&json!({ "is_adult": true }), &adult));
        assert!(!is_channel_adult(&json!({ "group_id": "g2" }), &adult));
    }

    #[test]
    fn livetv_fmt_bitrate_and_rel_age() {
        assert_eq!(fmt_bitrate(0), "0 kbps");
        assert_eq!(fmt_bitrate(500), "500 bps");
        assert_eq!(fmt_bitrate(450_000), "450 kbps");
        assert_eq!(fmt_bitrate(2_500_000), "2.50 Mbps");

        assert_eq!(fmt_rel_age(0.0, 10_000.0), "Syncing…");
        assert_eq!(fmt_rel_age(10_000.0, 25_000.0), "Updated just now");
        assert_eq!(fmt_rel_age(0.0 + 1.0, 121_000.0), "Updated 2m ago");
        assert_eq!(fmt_rel_age(1.0, 7_201_000.0), "Updated 2h ago");
    }

    #[test]
    fn regex_escape_artwork_guards_and_monogram() {
        assert_eq!(
            escape_regex_literal("Formula 1 (2026) + F1?"),
            r"Formula 1 \(2026\) \+ F1\?"
        );
        assert_eq!(
            unescape_regex_literal(&escape_regex_literal("Formula 1 (2026) + F1?")),
            Some("Formula 1 (2026) + F1?".to_string())
        );
        assert_eq!(
            unescape_regex_literal(r"Evening\ News"),
            Some("Evening News".to_string())
        );
        assert_eq!(unescape_regex_literal("(Formula 1|F1).*Race"), None);
        assert_eq!(unescape_regex_literal(r"Episode\s+\d+"), None);
        assert_eq!(unescape_regex_literal(r"Trailing\"), None);
        assert_eq!(unescape_regex_literal(""), None);
        assert_eq!(channel_monogram("BBC One HD"), "BO");
        assert_eq!(channel_monogram("ESPN"), "E");
        assert_eq!(channel_monogram("---"), "TV");

        assert_eq!(
            safe_logo_src("/livetv/logo/0123456789abcdef0123456789abcdef/ch-1"),
            Some("/livetv/logo/0123456789abcdef0123456789abcdef/ch-1".to_string())
        );
        assert!(safe_logo_src("https://evil.example/a.png").is_none());
        assert!(safe_logo_src("/livetv/logo/../secret").is_none());
        assert!(safe_logo_src("javascript:alert(1)").is_none());
    }

    #[test]
    fn dvr_progress_countdown_and_playout_helpers() {
        assert_eq!(dvr_progress_pct(100, 200, 150), 50.0);
        assert_eq!(dvr_progress_pct(100, 200, 50), 0.0);
        assert_eq!(dvr_progress_pct(100, 200, 300), 100.0);
        assert_eq!(dvr_progress_pct(200, 100, 150), 0.0);
        assert_eq!(dvr_countdown_label("recording", 100, 1900, 100), "30m left");
        assert_eq!(
            dvr_countdown_label("scheduled", 3700, 7300, 100),
            "Starts in 1h"
        );
        assert_eq!(dvr_countdown_label("completed", 100, 200, 300), "");

        let parsed = parse_playout_items("mf-1:30, mf-filler:15:filler").unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0]["duration_secs"], json!(30));
        assert_eq!(parsed[0]["is_filler"], json!(false));
        assert_eq!(parsed[1]["is_filler"], json!(true));
        assert!(parse_playout_items("").is_err());
        assert!(parse_playout_items("mf-1:0").is_err());

        let ny = playout_timezone_spec_for_year("America/New_York", 2026);
        assert_eq!(ny["standard_offset_secs"], json!(-18_000));
        assert_eq!(ny["dst_offset_secs"], json!(-14_400));
        let ny_tr = ny["transitions"].as_array().unwrap();
        assert_eq!(ny_tr.len(), 4);
        assert_eq!(
            ny_tr[0]["at_utc"],
            json!(days_from_civil(2026, 3, 8) * 86_400 + 7 * 3600)
        );
        assert_eq!(
            ny_tr[1]["at_utc"],
            json!(days_from_civil(2026, 11, 1) * 86_400 + 6 * 3600)
        );

        let uk = playout_timezone_spec_for_year("Europe/London", 2026);
        let uk_tr = uk["transitions"].as_array().unwrap();
        assert_eq!(
            uk_tr[0]["at_utc"],
            json!(days_from_civil(2026, 3, 29) * 86_400 + 3600)
        );
        assert_eq!(
            uk_tr[1]["at_utc"],
            json!(days_from_civil(2026, 10, 25) * 86_400 + 3600)
        );

        assert_eq!(
            classify_watch_error("HTTP 422 incompatible").0,
            "unsupported"
        );
        assert_eq!(classify_watch_error("vaapi device lost 502").0, "device");
        assert_eq!(classify_watch_error("MSE codec unsupported").0, "browser");
        assert_eq!(classify_watch_error("HTTP 503 Off Air").0, "server");
    }
}
