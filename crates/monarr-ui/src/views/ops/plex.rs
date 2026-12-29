use crate::api::{
    api_post, arr_field, b_field, cap_first_ascii, f_field, fmt_fixed0, i_field, s_field,
    short_iso_time, spawn_req_cb, spawn_req_res, url_encode, ApiError,
};
use crate::components::dom::{self as d, IconKind};
use crate::components::modals::ui_kit as ui_k;
use crate::components::verification;
use crate::json_lite::{json, Value};
use crate::state::{AppState, DangerConfirmReq, DetailTarget};
use leptos::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use wasm_bindgen_futures::spawn_local;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DriftBucket {
    MissingInPlex,
    UnmatchedInPlex,
    PlexOnly,
    StaleInPlex,
    Ignored,
}

impl DriftBucket {
    const ALL: [Self; 5] = [
        Self::MissingInPlex,
        Self::UnmatchedInPlex,
        Self::PlexOnly,
        Self::StaleInPlex,
        Self::Ignored,
    ];

    fn json_key(self) -> &'static str {
        match self {
            Self::MissingInPlex => "missing_in_plex",
            Self::UnmatchedInPlex => "unmatched_in_plex",
            Self::PlexOnly => "plex_only",
            Self::StaleInPlex => "stale_in_plex",
            Self::Ignored => "ignored",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::MissingInPlex => "Missing in Plex",
            Self::UnmatchedInPlex => "Unmatched in Plex",
            Self::PlexOnly => "Plex Only",
            Self::StaleInPlex => "Stale in Plex",
            Self::Ignored => "Ignored",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::MissingInPlex => {
                "Files exist in Monarr, but Plex hasn't indexed them yet. Click Scan Path to index them, or Ignore items intentionally kept out of Plex."
            }
            Self::UnmatchedInPlex => {
                "Plex sees these items using a local/none agent or fuzzy match. Click Resolve to Fix Match in Plex, Confirm Link to Monarr, or Ignore non-library entries (e.g. DVR)."
            }
            Self::PlexOnly => {
                "Present in Plex libraries, not tracked in Monarr's catalog. Link to an existing entry, Add to Library, or Ignore intentionally Plex-only items."
            }
            Self::StaleInPlex => {
                "Plex points to file paths that no longer exist on disk. Scan the section or use Empty Trash after confirming files were deleted."
            }
            Self::Ignored => {
                "Items hidden from the active drift audit (persisted per Plex server). Restore any item at any time to audit it again."
            }
        }
    }
}

#[derive(Clone, Debug)]
struct ScanPreviewLine {
    label: String,
    section_key: String,
    plex_path: String,
    error: Option<String>,
}

#[derive(Clone, Debug)]
struct ScanCallout {
    tone: &'static str,
    title: String,
    summary: String,
    lines: Vec<ScanPreviewLine>,
}

fn drawer_toggle_btn(open: Signal<bool>, on_click: Box<dyn Fn()>) -> AnyView {
    super::btn_expanded_kids(
        Box::new(move || {
            if open.get() {
                "ops-drawer-toggle active"
            } else {
                "ops-drawer-toggle"
            }
        }),
        Box::new(move || open.get()),
        on_click,
        vec![
            d::icon(IconKind::Sliders, 14),
            crate::components::dom::span_s("", "Connection Settings"),
        ],
    )
}

fn callout_cls(tone: &'static str) -> &'static str {
    match tone {
        "ok" => "ops-callout ok",
        "warn" => "ops-callout warn",
        "danger" => "ops-callout danger",
        _ => "ops-callout info",
    }
}

fn empty_state_dyn(title: String, detail: String) -> AnyView {
    let mut kids = vec![d::icon(IconKind::Info, 22), d::div_t("fw-600 fg-1", title)];
    if !detail.is_empty() {
        kids.push(d::div_t("field-hint", detail));
    }
    d::el("empty-state", kids)
}

fn plex_field(
    id: &'static str,
    label: &'static str,
    ty: &'static str,
    ph: &'static str,
    sig: RwSignal<String>,
) -> AnyView {
    d::label_field(
        id,
        label,
        d::input_ex(d::InputCfg {
            id,
            cls: "",
            min: "",
            step: "",
            ty: Box::new(move || ty),
            placeholder: Box::new(move || ph.to_string()),
            value: Box::new(move || sig.get()),
            on_input: Box::new(move |v| sig.set(v)),
            on_enter: None,
        }),
    )
}

fn plex_path_cell(
    app: AppState,
    path: String,
    max_w_cls: &'static str,
    row: &Value,
    file: bool,
) -> AnyView {
    let has_file = file && !path.is_empty();
    let path_view = if path.is_empty() {
        crate::components::dom::span_s("field-hint", "—")
    } else {
        let t = path.clone();
        super::div_safe_title(app, max_w_cls, t, path)
    };
    let mut parts = vec![path_view];
    if has_file {
        parts.push(verification::file_badge(row));
    } else {
        // A Plex scan path may be a directory, so only show explicit item status.
        parts.extend(verification::item_badge(verification::flag(row), false));
    }
    d::el("stack g-4 mw-0", parts)
}

fn plex_title_cell(row: &Value, title: String) -> AnyView {
    let mut parts = vec![d::span_t("sensitive-text trunc", title)];
    parts.extend(verification::item_badge(None, verification::tagged(row)));
    d::el("fw-600 mw-0 stack g-4", parts)
}

fn lib_detail_btn(app: AppState, cid: String) -> AnyView {
    d::btn(
        "btn xs",
        "View in Library",
        Box::new(move || open_library_detail(app, cid.clone())),
    )
}

fn safe_http_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))?;
    (!rest.is_empty()).then(|| trimmed.to_string())
}

// A disconnected server can still have playback holds and a cached index.
fn plex_has_server(st: &Value) -> bool {
    b_field(st, &["configured"])
        || is_plex_connected(st)
        || !s_field(st, &["url", "server_url"]).trim().is_empty()
        || !arr_field(st, &["sections"]).is_empty()
        || !arr_field(st, &["active_sessions"]).is_empty()
        || !st["last_sync"].is_null()
        || b_field(st, &["retention_stream_hold"])
}

fn is_plex_connected(st: &Value) -> bool {
    let h = st.get("health");
    h.and_then(|x| x.get("state"))
        .and_then(|x| x.as_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("connected"))
        || b_field(st, &["connected", "ok"])
}

fn format_plex_mutation_err(action: &str, err: &ApiError) -> String {
    let lower = err.message.to_ascii_lowercase();
    if lower.contains("runtime mutations are locked")
        || lower.contains("shadow")
        || lower.contains("mutations_locked")
    {
        crate::api::fmt_suf(&(action), " is unavailable while server changes are locked. You can still preview. Check System & MCP → Server settings for unlocking instructions.")
    } else {
        crate::api::sbuf!(action, " failed: ", err)
    }
}

fn is_mutation_lock_err(err: &ApiError) -> bool {
    let lower = err.message.to_ascii_lowercase();
    lower.contains("runtime mutations are locked") || lower.contains("shadow")
}

fn humanize_artwork_mode(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "fallback" => "Fallback".to_string(),
        "prefer_plex" => "Prefer Plex".to_string(),
        "off" => "Off".to_string(),
        "" => "Unknown".to_string(),
        other => other.replace('_', " "),
    }
}

fn humanize_media_kind(raw: &str) -> (&'static str, String, IconKind) {
    match raw.trim().to_ascii_lowercase().as_str() {
        "tv" | "show" => ("info", "TV".to_string(), IconKind::Tv),
        "movie" => ("accent", "Movie".to_string(), IconKind::Movie),
        "episode" => ("info", "Episode".to_string(), IconKind::Tv),
        "season" => ("info", "Season".to_string(), IconKind::Tv),
        "channel_feed" => ("violet", "Feed".to_string(), IconKind::Youtube),
        "adult" => ("warn", "Adult".to_string(), IconKind::Movie),
        "" => ("info", "Media".to_string(), IconKind::Info),
        other => ("info", humanize_title_words(other), IconKind::Info),
    }
}

fn humanize_title_words(raw: &str) -> String {
    raw.split(['_', '-'])
        .filter(|part| !part.is_empty())
        .map(cap_first_ascii)
        .collect::<Vec<_>>()
        .join(" ")
}

fn humanize_match_confidence(raw: &str, bucket: DriftBucket) -> (&'static str, String) {
    match raw.trim().to_ascii_lowercase().as_str() {
        "exact_guid" => ("ok", "Exact GUID".to_string()),
        "manual" => ("ok", "Manual Link".to_string()),
        "path" => ("info", "Path Match".to_string()),
        "fuzzy" => ("warn", "Fuzzy Match".to_string()),
        "" => match bucket {
            DriftBucket::PlexOnly => ("info", "Untracked".to_string()),
            DriftBucket::Ignored => ("info", "Ignored".to_string()),
            _ => ("danger", "Unmatched".to_string()),
        },
        other => ("info", humanize_title_words(other)),
    }
}

fn plex_web_item_url(status: &Value, rating_key: &str) -> Option<String> {
    let rk = rating_key.trim();
    if rk.is_empty() {
        return None;
    }
    let mid = s_field(status, &["machine_id"]).trim().to_string();
    let mid = if mid.is_empty() {
        status
            .get("health")
            .map(|h| s_field(h, &["machine_id"]).trim().to_string())
            .unwrap_or_default()
    } else {
        mid
    };
    if mid.is_empty() {
        return None;
    }
    let enc_mid = url_encode(&mid);
    let enc_rk = url_encode(rk);
    let base = safe_http_url(s_field(status, &["url"]))
        .map(|u| crate::api::fmt_suf(u.trim_end_matches('/'), "/web/index.html"))
        .unwrap_or_else(|| "https://app.plex.tv/desktop".to_string());
    let full = crate::api::sbuf!(
        base,
        "#!/server/",
        enc_mid,
        "/details?key=%2Flibrary%2Fmetadata%2F",
        enc_rk
    );
    safe_http_url(&full)
}

#[allow(clippy::too_many_arguments)]
fn run_drift_link_action(
    app: AppState,
    row_action_key: RwSignal<Option<String>>,
    busy_key: String,
    rating_key: String,
    catalog_item_id: Option<String>,
    accept_local_agent: bool,
    ok_msg: String,
    on_done: Option<Box<dyn FnOnce()>>,
) {
    if !app.can_review_change() || row_action_key.get_untracked().is_some() {
        return;
    }
    row_action_key.set(Some(busy_key));
    let payload = json!({
        "rating_key": rating_key,
        "catalog_item_id": catalog_item_id.map(Value::String).unwrap_or(Value::Null),
        "accept_local_agent": accept_local_agent,
    });
    spawn_req_res(
        "POST",
        "/api/v1/plex/drift/link".to_string(),
        Some(payload),
        Box::new(move |res| {
            let _ = row_action_key.try_set(None);
            match res {
                Ok(_) => {
                    app.toast("ok", ok_msg);
                    if let Some(cb) = on_done {
                        cb();
                    }
                    app.trigger_refresh();
                }
                Err(e) => app.toast("danger", format_plex_mutation_err("Link update", &e)),
            }
        }),
    );
}

#[allow(clippy::too_many_arguments)]
fn run_drift_ignore_action(
    app: AppState,
    row_action_key: RwSignal<Option<String>>,
    busy_key: String,
    ignore_key: String,
    ignore: bool,
    note: Option<String>,
    ok_msg: String,
    on_done: Option<Box<dyn FnOnce()>>,
) {
    if !app.can_review_change() || row_action_key.get_untracked().is_some() {
        return;
    }
    row_action_key.set(Some(busy_key));
    let payload = json!({
        "key": ignore_key,
        "ignore": ignore,
        "note": note.and_then(|n| {
            let t = n.trim().to_string();
            (!t.is_empty()).then_some(Value::String(t))
        }).unwrap_or(Value::Null),
    });
    spawn_req_res(
        "POST",
        "/api/v1/plex/drift/ignore".to_string(),
        Some(payload),
        Box::new(move |res| {
            let _ = row_action_key.try_set(None);
            match res {
                Ok(_) => {
                    app.toast("ok", ok_msg);
                    if let Some(cb) = on_done {
                        cb();
                    }
                    app.trigger_refresh();
                }
                Err(e) => app.toast("danger", format_plex_mutation_err("Ignore update", &e)),
            }
        }),
    );
}

fn plex_item_kind_compatible(plex_type: &str, catalog_kind: &str) -> bool {
    match catalog_kind.trim().to_ascii_lowercase().as_str() {
        "movie" => plex_type.eq_ignore_ascii_case("movie"),
        "tv" => matches!(
            plex_type.trim().to_ascii_lowercase().as_str(),
            "show" | "season" | "episode"
        ),
        _ => false,
    }
}

fn humanize_session_state(raw: &str) -> (&'static str, String, IconKind) {
    match raw.trim().to_ascii_lowercase().as_str() {
        "playing" => ("ok", "Playing".to_string(), IconKind::Play),
        "paused" => ("warn", "Paused".to_string(), IconKind::Pause),
        "buffering" => ("info", "Buffering".to_string(), IconKind::Clock),
        "" => ("info", "Active".to_string(), IconKind::Play),
        other => ("info", humanize_title_words(other), IconKind::Info),
    }
}

fn format_title_with_year(item: &Value) -> String {
    let title = s_field(item, &["title"]).trim();
    let base = if title.is_empty() {
        "Untitled".to_string()
    } else {
        title.to_string()
    };
    let year = i_field(item, &["year"]);
    if year > 0 {
        crate::api::sbuf!(base, " (", year, ")")
    } else {
        base
    }
}

fn section_title_map(status: &Value) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for sec in arr_field(status, &["sections"]) {
        let key = s_field(sec, &["section_key", "key"]).trim();
        let title = s_field(sec, &["title"]).trim();
        if !key.is_empty() && !title.is_empty() {
            map.insert(key.to_string(), title.to_string());
        }
    }
    map
}

fn format_section_label(section_key: &str, sections: &BTreeMap<String, String>) -> String {
    let key = section_key.trim();
    if key.is_empty() {
        return "No section".to_string();
    }
    match sections.get(key) {
        Some(title) if !title.is_empty() => crate::api::sbuf!(title, " (#", key, ")"),
        _ => crate::api::fmt_pre("Section #", &(key)),
    }
}

fn bucket_count(drift: &Value, bucket: DriftBucket) -> usize {
    let key = bucket.json_key();
    if let Some(cnt) = drift
        .get("counts")
        .and_then(|c| c.get(key))
        .and_then(Value::as_u64)
    {
        return cnt as usize;
    }
    arr_field(drift, &[key]).len()
}

fn contains_ci(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    haystack.to_ascii_lowercase().contains(needle_lower)
}

fn open_library_detail(app: AppState, catalog_item_id: String) {
    if catalog_item_id.trim().is_empty() {
        return;
    }
    app.detail_target.set(Some(DetailTarget {
        item_id: catalog_item_id,
        initial_tab: "overview".to_string(),
    }));
}

fn run_plex_sync_action(app: AppState, syncing: RwSignal<bool>) {
    if syncing.get_untracked() {
        return;
    }
    syncing.set(true);
    spawn_req_res(
        "POST",
        "/api/v1/plex/sync".to_string(),
        Some(json!({})),
        Box::new(move |res| {
            let _ = syncing.try_set(false);
            match res {
                Ok(rep) => {
                    let items = i_field(&rep, &["items_synced"]);
                    let secs = i_field(&rep, &["sections_synced"]);
                    let msg = if items > 0 || secs > 0 {
                        crate::api::sbuf!(
                            "Plex index synced: ",
                            items,
                            " item(s) across ",
                            secs,
                            " section(s)"
                        )
                    } else {
                        "Plex library index synced".to_string()
                    };
                    if rep.get("complete").and_then(Value::as_bool) == Some(false) {
                        app.toast(
                            "warn",
                            crate::api::fmt_suf(&msg, ". Some sections are incomplete."),
                        );
                    } else {
                        app.toast("ok", msg);
                    }
                    app.trigger_refresh();
                }
                Err(e) => {
                    app.toast("danger", format_plex_mutation_err("Plex sync", &e));
                }
            }
        }),
    );
}

fn defer_policy_enabled(sessions: &Value, status: &Value) -> Option<bool> {
    sessions
        .get("defer_maintenance_during_streams")
        .and_then(Value::as_bool)
        .or_else(|| {
            status
                .get("defer_maintenance_during_streams")
                .and_then(Value::as_bool)
        })
}

fn format_defer_callout_hint(session_count: usize, transcode_count: usize) -> String {
    let noun = if session_count == 1 {
        "stream"
    } else {
        "streams"
    };
    crate::api::sbuf!(
        "No action needed — routine background tasks (transcodes, integrity scans, subtitle recovery, and collection syncs) resume automatically once playback stops (",
        session_count,
        " active ",
        noun,
        ", ",
        transcode_count,
        " transcoding). Destructive cleanup and retention always wait for playback to end."
    )
}

fn run_set_defer_maintenance(
    app: AppState,
    toggling: RwSignal<bool>,
    defer_override: RwSignal<Option<bool>>,
    enabled: bool,
) {
    if toggling.get_untracked() {
        return;
    }
    toggling.set(true);
    spawn_req_res(
        "PATCH",
        "/api/v1/config".to_string(),
        Some(json!({ "plex": { "defer_maintenance_during_streams": enabled } })),
        Box::new(move |res| {
            let _ = toggling.try_set(false);
            match res {
                Ok(_) => {
                    let _ = defer_override.try_set(None);
                    let msg = if enabled {
                        "Routine maintenance will pause during active Plex playback"
                    } else {
                        "Routine maintenance allowed during active Plex playback (cleanup and retention still wait for playback to end)"
                    };
                    app.toast("ok", msg);
                    app.trigger_refresh();
                }
                Err(e) => {
                    app.toast(
                        "danger",
                        format_plex_mutation_err("Update Plex playback deferral", &e),
                    );
                }
            }
        }),
    );
}

#[allow(clippy::too_many_arguments)]
fn run_single_scan(
    app: AppState,
    scanning_key: RwSignal<Option<String>>,
    scan_callout: RwSignal<Option<ScanCallout>>,
    row_key: String,
    title: String,
    section_key: Option<String>,
    path: Option<String>,
    sections: BTreeMap<String, String>,
) {
    if !app.can_review_change() || scanning_key.get_untracked().is_some() {
        return;
    }
    scanning_key.set(Some(row_key));
    let mut payload = crate::json_lite::Map::new();
    payload.insert("dry_run".to_string(), Value::Bool(false));
    if let Some(sk) = section_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        payload.insert("section_key".to_string(), Value::String(sk.to_string()));
    }
    if let Some(p) = path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        payload.insert("path".to_string(), Value::String(p.to_string()));
    }

    spawn_req_res(
        "POST",
        "/api/v1/plex/scan".to_string(),
        Some(Value::Object(payload)),
        Box::new(move |res| {
            let _ = scanning_key.try_set(None);
            match res {
                Ok(res) => {
                    let sec_key = s_field(&res, &["section_key"]).to_string();
                    let sec_lbl = format_section_label(&sec_key, &sections);
                    let plex_path = s_field(&res, &["plex_path"]).to_string();
                    let code = i_field(&res, &["status_code"]);
                    let err_txt = s_field(&res, &["error"]).trim().to_string();
                    let at = short_iso_time(s_field(&res, &["at"]));

                    if !err_txt.is_empty() {
                        app.toast(
                            "warn",
                            crate::api::sbuf!("Plex scan warning for ", title, ": ", err_txt),
                        );
                        let _ = scan_callout.try_set(Some(ScanCallout {
                            tone: "warn",
                            title: crate::api::fmt_pre("Plex Scan Returned Error — ", &(title)),
                            summary: crate::api::sbuf!(sec_lbl, ": ", err_txt),
                            lines: vec![],
                        }));
                    } else {
                        let toast_msg = if sec_key.is_empty() {
                            crate::api::fmt_pre("Plex scan triggered for ", &(title))
                        } else {
                            crate::api::sbuf!("Plex scan triggered for ", title, " (", sec_lbl, ")")
                        };
                        app.toast("ok", toast_msg);
                        let mut summary_parts = vec![sec_lbl];
                        if code > 0 {
                            summary_parts.push(crate::api::fmt_pre("HTTP ", &(code)));
                        }
                        if !at.is_empty() {
                            summary_parts.push(at);
                        }
                        let lines = if !plex_path.is_empty() {
                            vec![ScanPreviewLine {
                                label: title.clone(),
                                section_key: sec_key,
                                plex_path,
                                error: None,
                            }]
                        } else {
                            vec![]
                        };
                        let _ = scan_callout.try_set(Some(ScanCallout {
                            tone: "ok",
                            title: crate::api::fmt_pre("Plex Scan Triggered — ", &(title)),
                            summary: summary_parts.join(" · "),
                            lines,
                        }));
                        app.trigger_refresh();
                    }
                }
                Err(e) => {
                    let msg = format_plex_mutation_err("Plex scan", &e);
                    if is_mutation_lock_err(&e) {
                        app.toast("warn", msg.clone());
                        let _ = scan_callout.try_set(Some(ScanCallout {
                            tone: "warn",
                            title: "Plex Scan Blocked by Shadow Read-Only Policy".to_string(),
                            summary: msg,
                            lines: vec![],
                        }));
                    } else {
                        app.toast("danger", msg.clone());
                        let _ = scan_callout.try_set(Some(ScanCallout {
                            tone: "danger",
                            title: crate::api::fmt_pre("Plex Scan Failed — ", &(title)),
                            summary: msg,
                            lines: vec![],
                        }));
                    }
                }
            }
        }),
    );
}

#[derive(Clone, Copy)]
struct PlexConnState {
    status: RwSignal<Value>,
    is_panel_open: Signal<bool>,
    settings_override: RwSignal<Option<bool>>,
    plex_url: RwSignal<String>,
    plex_tok: RwSignal<String>,
    defer_override: RwSignal<Option<bool>>,
    toggling_defer: RwSignal<bool>,
    testing: RwSignal<bool>,
    saving: RwSignal<bool>,
    pin_creating: RwSignal<bool>,
    pin_checking: RwSignal<bool>,
    test_result: RwSignal<Option<Value>>,
    pin_info: RwSignal<Option<Value>>,
    pin_check_out: RwSignal<Option<Value>>,
}

#[derive(Clone, Copy)]
struct PlexSessionsState {
    status: RwSignal<Value>,
    sessions_val: RwSignal<Value>,
    sessions_err: RwSignal<Option<String>>,
    toggling_defer: RwSignal<bool>,
    defer_override: RwSignal<Option<bool>>,
}

#[derive(Clone, Copy)]
struct PlexDriftState {
    status: RwSignal<Value>,
    drift: RwSignal<Value>,
    drift_bucket: RwSignal<DriftBucket>,
    drift_search: RwSignal<String>,
    syncing: RwSignal<bool>,
    dry_run_scanning: RwSignal<bool>,
    scan_progress: RwSignal<Option<(usize, usize)>>,
    scan_cancel: RwSignal<bool>,
    scanning_key: RwSignal<Option<String>>,
    scan_callout: RwSignal<Option<ScanCallout>>,
    drift_err: RwSignal<Option<String>>,
    resolve_target: RwSignal<Option<Value>>,
    row_action_key: RwSignal<Option<String>>,
}

pub fn plex_workspace() -> AnyView {
    let app = expect_context::<AppState>();

    let status = d::sig_null();
    let status_err = crate::components::dom::sig_opt_str();
    let sessions_val = d::sig_null();
    let sessions_err = crate::components::dom::sig_opt_str();
    let drift = d::sig_null();
    let drift_err = crate::components::dom::sig_opt_str();
    let drift_bucket = RwSignal::new(DriftBucket::MissingInPlex);
    let drift_search = d::sig_str("");

    let plex_url = d::sig_str("");
    let plex_tok = d::sig_str("");
    let defer_override = RwSignal::new(Option::<bool>::None);
    let toggling_defer = d::sig_bool(false);
    let settings_override = RwSignal::new(Option::<bool>::None);

    let syncing = d::sig_bool(false);
    let testing = d::sig_bool(false);
    let saving = d::sig_bool(false);
    let pin_creating = d::sig_bool(false);
    let pin_checking = d::sig_bool(false);
    let dry_run_scanning = d::sig_bool(false);
    let scan_progress = RwSignal::new(Option::<(usize, usize)>::None);
    let scan_cancel = d::sig_bool(false);
    let scanning_key = crate::components::dom::sig_opt_str();

    let test_result = crate::components::dom::sig_opt_val();
    ui_k::effect(Box::new(move || {
        plex_url.track();
        plex_tok.track();
        test_result.set(None);
    }));
    let pin_info = crate::components::dom::sig_opt_val();
    let pin_check_out = crate::components::dom::sig_opt_val();
    let scan_callout = RwSignal::new(Option::<ScanCallout>::None);
    let resolve_target = crate::components::dom::sig_opt_val();
    let row_action_key = d::sig_opt_str();
    let fetch_seq = crate::components::dom::sig_u64(0);

    let last_esc = RwSignal::new(app.escape_tick.get_untracked());
    ui_k::effect(Box::new(move || {
        let cur = app.escape_tick.get();
        if cur != last_esc.get_untracked() {
            last_esc.set(cur);
            if !app.incognito.get_untracked() {
                resolve_target.set(None);
            }
        }
    }));

    let configured = Memo::new(move |_| app.module_active("plex") && status.with(plex_has_server));
    let is_panel_open = Signal::derive(move || {
        if !app.module_active("plex") {
            return false;
        }
        if let Some(forced) = settings_override.get() {
            return forced;
        }
        let st = status.get();
        let has_err = status_err.get().is_some();
        (!st.is_null() || has_err) && !is_plex_connected(&st)
    });

    crate::components::modals::ui_kit::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        let seq = fetch_seq.get_untracked().wrapping_add(1);
        fetch_seq.set(seq);

        if !app.module_active("plex") {
            status.set(Value::Null);
            status_err.set(None);
            sessions_val.set(Value::Null);
            sessions_err.set(None);
            drift.set(Value::Null);
            drift_err.set(None);
            return;
        }

        spawn_req_res(
            "GET",
            "/api/v1/plex/status".to_string(),
            None,
            Box::new(move |res| {
                if fetch_seq.try_get_untracked() != Some(seq) {
                    return;
                }
                match res {
                    Ok(v) => {
                        let u = s_field(&v, &["url", "server_url"]).to_string();
                        if !u.is_empty()
                            && status.with_untracked(Value::is_null)
                            && plex_url.try_get_untracked().is_some_and(|s| s.is_empty())
                        {
                            let _ = plex_url.try_set(u);
                        }
                        let _ = status_err.try_set(None);
                        let has_server = plex_has_server(&v);
                        let _ = status.try_set(v);
                        if !has_server {
                            let _ = sessions_val.try_set(Value::Null);
                            let _ = drift.try_set(Value::Null);
                            return;
                        }
                        spawn_req_res(
                            "GET",
                            "/api/v1/plex/sessions".to_string(),
                            None,
                            Box::new(move |res| {
                                if fetch_seq.try_get_untracked() != Some(seq) {
                                    return;
                                }
                                match res {
                                    Ok(v) => {
                                        let _ = sessions_err.try_set(None);
                                        let _ = sessions_val.try_set(v);
                                    }
                                    Err(e) => {
                                        let _ = sessions_err.try_set(Some(e.to_string()));
                                    }
                                }
                            }),
                        );
                        spawn_req_res(
                            "GET",
                            "/api/v1/plex/drift".to_string(),
                            None,
                            Box::new(move |res| {
                                if fetch_seq.try_get_untracked() != Some(seq) {
                                    return;
                                }
                                match res {
                                    Ok(v) => {
                                        let _ = drift_err.try_set(None);
                                        let _ = drift.try_set(v);
                                    }
                                    Err(e) => {
                                        let _ = drift_err.try_set(Some(e.to_string()));
                                    }
                                }
                            }),
                        );
                    }
                    Err(e) => {
                        let _ = status_err.try_set(Some(e.to_string()));
                    }
                }
            }),
        );
    }));

    let disabled_banner = d::dyn_v(move || {
        if app.module_active("plex") {
            d::empty()
        } else {
            super::inactive_feature(
                app,
                "plex",
                "Plex Server",
                "Turn on Plex to sync libraries, review differences and see what’s playing.",
                "Open Plex setup",
            )
        }
    });

    let header_status = d::dyn_v_boxed(Box::new(move || {
        if !app.module_active("plex") {
            return crate::components::dom::badge_s("info", "Disabled");
        }
        let st = status.get();
        if st.is_null() {
            if let Some(err) = status_err.get() {
                return crate::components::dom::el2(
                    "flex wrap mw-0 g-8",
                    crate::components::dom::badge_s("warn", "Check connection"),
                    d::span_t("field-hint sensitive-text", err),
                );
            }
            return crate::components::dom::badge_s("info", "Checking...");
        }

        let h = st.get("health");
        let health_state = h
            .and_then(|x| x.get("state"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let connected = is_plex_connected(&st);
        let lat = h.map(|x| i_field(x, &["latency_ms"])).unwrap_or(0);
        let ver = h
            .map(|x| s_field(x, &["version"]))
            .unwrap_or("")
            .trim()
            .to_string();
        let friendly = h
            .map(|x| s_field(x, &["friendly_name"]))
            .unwrap_or("")
            .trim()
            .to_string();
        let url_str = s_field(&st, &["url", "server_url"]).trim().to_string();
        let last_synced_at = st
            .get("last_sync")
            .map(|s| short_iso_time(s_field(s, &["synced_at"])))
            .unwrap_or_default();

        let (tone, badge_lbl) = if connected && lat > 0 {
            ("ok", crate::api::fmt_wrap("Connected (", &(lat), " ms)"))
        } else if connected {
            ("ok", "Connected".to_string())
        } else if health_state.eq_ignore_ascii_case("auth_failed") {
            ("danger", "Check connection".to_string())
        } else {
            ("warn", "Check connection".to_string())
        };

        let summary_label = if !friendly.is_empty() && !url_str.is_empty() {
            crate::api::sbuf!(friendly, " · ", url_str)
        } else if !url_str.is_empty() {
            url_str
        } else if !friendly.is_empty() {
            friendly
        } else {
            "Plex server not configured".to_string()
        };

        let mut meta = vec![d::span_t("sensitive-text trunc", summary_label)];
        if !ver.is_empty() {
            meta.push(d::span_t("badge mono", crate::api::fmt_pre("v", &(ver))));
        }
        if !last_synced_at.is_empty() {
            meta.push(d::span_t(
                "field-hint",
                crate::api::fmt_pre("Synced ", &(last_synced_at)),
            ));
        }
        crate::components::dom::el2(
            "flex wrap mw-0 g-8-10",
            d::status_badge(tone, badge_lbl),
            d::el("flex wrap mw-0 g-6", meta),
        )
    }));

    let header_bar = crate::components::dom::el2(
        "toolbar ops-header-bar",
        crate::components::dom::el1("flex wrap mw-0 g-10", header_status),
        crate::components::dom::el3(
            "ops-action-bar",
            d::btn_icon_dis(
                "btn sm primary",
                IconKind::Refresh,
                14,
                Box::new(move || {
                    if syncing.get() {
                        "Syncing..."
                    } else {
                        "Sync Plex Index"
                    }
                    .to_string()
                }),
                Box::new(move || !app.module_active("plex") || syncing.get()),
                Box::new(move || run_plex_sync_action(app, syncing)),
            ),
            drawer_toggle_btn(
                is_panel_open,
                Box::new(move || {
                    let next = !is_panel_open.get_untracked();
                    settings_override.set(Some(next));
                }),
            ),
            d::btn_icon("btn sm", IconKind::Refresh, 14, "Refresh", move || {
                app.trigger_refresh()
            }),
        ),
    );

    let conn_state = PlexConnState {
        status,
        is_panel_open,
        settings_override,
        plex_url,
        plex_tok,
        defer_override,
        toggling_defer,
        testing,
        saving,
        pin_creating,
        pin_checking,
        test_result,
        pin_info,
        pin_check_out,
    };

    let sessions_state = PlexSessionsState {
        status,
        sessions_val,
        sessions_err,
        toggling_defer,
        defer_override,
    };

    let drift_state = PlexDriftState {
        status,
        drift,
        drift_bucket,
        drift_search,
        syncing,
        dry_run_scanning,
        scan_progress,
        scan_cancel,
        scanning_key,
        scan_callout,
        drift_err,
        resolve_target,
        row_action_key,
    };

    let raw_json = d::dyn_v_boxed(Box::new(move || {
        let st = status.get();
        let ses = sessions_val.get();
        let dr = drift.get();
        if st.is_null() && dr.is_null() && ses.is_null() {
            return d::empty();
        }
        d::raw_json(
            json!({
                "status": st,
                "sessions": ses,
                "drift": dr,
            }),
            "Inspect raw Plex telemetry JSON",
        )
    }));

    d::el(
        "page-wrap",
        vec![
            disabled_banner,
            d::hide_when(
                Box::new(move || {
                    !app.module_active("plex")
                        || (!configured.get() && is_panel_open.get() && status_err.get().is_none())
                }),
                header_bar,
            ),
            render_connection_panel(app, conn_state),
            d::show_if(
                move || configured.get(),
                move || {
                    d::el(
                        "stack",
                        vec![
                            render_kpi_strip(app, status, drift),
                            render_sessions_card(app, sessions_state),
                            d::show_if(
                                move || !app.incognito.get(),
                                move || render_drift_workbench(app, drift_state),
                            ),
                            d::show_if(
                                move || app.incognito.get(),
                                move || {
                                    d::el2(
                                        "card",
                                        d::div_s(
                                            "field-hint",
                                            "Turn off Private mode to review Plex library differences.",
                                        ),
                                        d::show_if(
                                            move || drift_state.dry_run_scanning.get(),
                                            move || {
                                                d::btn("btn sm", "Cancel Plex scan", move || {
                                                    drift_state.scan_cancel.set(true);
                                                })
                                            },
                                        ),
                                    )
                                },
                            ),
                            render_drift_resolve_modal(app, drift_state),
                        ],
                    )
                },
            ),
            d::hide_when(Box::new(move || !configured.get()), raw_json),
        ],
    )
}

fn render_connection_panel(app: AppState, s: PlexConnState) -> AnyView {
    d::show_if_boxed(
        Box::new(move || s.is_panel_open.get()),
        Box::new(move || {
            let existing = s.status.with_untracked(plex_has_server);
            let head = d::el2(
                "card-head",
                d::el2(
                    "mw-0",
                    d::h2_cls(
                        "card-title",
                        vec![d::text(if existing {
                            "Plex connection"
                        } else {
                            "Connect Plex"
                        })],
                    ),
                    d::div_s(
                        "card-sub",
                        if existing {
                            "Test your connection or update the server address and access token."
                        } else {
                            "Link your Plex account to sync your library and see what’s playing. You’ll approve a PIN on Plex, then return here to finish."
                        },
                    ),
                ),
                d::hide_when(
                    Box::new(move || !s.status.with(plex_has_server)),
                    d::btn(
                        "btn xs ghost",
                        "Close settings",
                        Box::new(move || {
                            s.plex_tok.set(String::new());
                            s.defer_override.set(None);
                            s.settings_override.set(Some(false));
                        }),
                    ),
                ),
            );

            let err_alert = d::dyn_v_boxed(Box::new(move || {
                let st = s.status.get();
                let h = st.get("health");
                let state = h
                    .and_then(|x| x.get("state"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let last_err = h
                    .map(|x| s_field(x, &["last_error"]))
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if last_err.is_empty() || state == "connected" {
                    return d::empty();
                }
                let (tone, title) = if state == "auth_failed" {
                    ("danger", "Plex Authentication Failed")
                } else {
                    ("warn", "Plex Connection Degraded")
                };
                d::el_role(
                    callout_cls(tone),
                    "alert",
                    String::new(),
                    false,
                    vec![crate::components::dom::el2(
                        "mw-0 f-240",
                        d::strong_t(title.to_string()),
                        d::div_t("field-hint sensitive-text", last_err),
                    )],
                )
            }));

            let fields = crate::components::dom::el2(
                "two-col",
                crate::components::dom::el1(
                    "sensitive-text",
                    plex_field(
                        "plex-server-url",
                        "Plex Server URL",
                        "url",
                        "http://192.168.1.50:32400",
                        s.plex_url,
                    ),
                ),
                plex_field(
                    "plex-server-token",
                    "Plex access token (X-Plex-Token)",
                    "password",
                    "Stored in the vault",
                    s.plex_tok,
                ),
            );

            let defer_toggle = crate::components::dom::el2("stack g-4", d::check_ex(
                        "Pause routine maintenance during active Plex playback",
                        Box::new(move || {
                            s.defer_override
                                .get()
                                .or_else(|| {
                                    s.status
                                        .get()
                                        .get("defer_maintenance_during_streams")
                                        .and_then(Value::as_bool)
                                })
                                .unwrap_or(true)
                        }),
                        Box::new(move || {
                            !app.module_active("plex") || s.saving.get() || s.toggling_defer.get()
                        }),
                        Box::new(move |v| s.defer_override.set(Some(v))),
                    ), crate::components::dom::div_s("field-hint", "Automatically pauses transcodes, integrity scans, subtitle recovery, and collection syncs while Plex streams are active, then resumes when playback ends. Destructive cleanup and retention always wait for playback to stop."));

            let actions = crate::components::dom::el2(
                "flex wrap",
                d::btn_busy_dis(
                    "btn sm",
                    "Test connection",
                    "Testing...",
                    Box::new(move || s.testing.get()),
                    Box::new(move || !app.module_active("plex") || s.testing.get()),
                    Box::new(move || {
                        let u = s.plex_url.get_untracked().trim().to_string();
                        if safe_http_url(&u).is_none() {
                            app.toast(
                                "warn",
                                "Enter the server address starting with http:// or https://.",
                            );
                            return;
                        }
                        let t = s.plex_tok.get_untracked().trim().to_string();
                        s.test_result.set(None);
                        s.testing.set(true);
                        spawn_req_res(
                            "POST",
                            "/api/v1/plex/test".to_string(),
                            Some(json!({ "url": u, "token": t })),
                            Box::new(move |res| {
                                let _ = s.testing.try_set(false);
                                match res {
                                    Ok(v) => {
                                        let id = v.get("identity");
                                        let lat =
                                            id.map(|x| i_field(x, &["latency_ms"])).unwrap_or(0);
                                        let secs = arr_field(&v, &["sections"]).len();
                                        let _ = s.test_result.try_set(Some(v));
                                        app.toast(
                                            "ok",
                                            crate::api::sbuf!(
                                                "Plex connection verified (",
                                                lat,
                                                " ms, ",
                                                secs,
                                                " sections)"
                                            ),
                                        );
                                    }
                                    Err(e) => {
                                        let _ = s.test_result.try_set(None);
                                        app.toast(
                                            "danger",
                                            crate::api::fmt_pre("Plex test failed: ", &(e)),
                                        );
                                    }
                                }
                            }),
                        );
                    }),
                ),
                d::btn_busy_dis(
                    "btn sm primary",
                    "Save Plex connection",
                    "Saving...",
                    Box::new(move || s.saving.get()),
                    Box::new(move || !app.module_active("plex") || s.saving.get()),
                    Box::new(move || {
                        let u = s.plex_url.get_untracked().trim().to_string();
                        let t = s.plex_tok.get_untracked().trim().to_string();
                        if u.is_empty() {
                            app.toast("warn", "Enter a Plex server URL");
                            return;
                        }
                        if !u.starts_with("http://") && !u.starts_with("https://") {
                            app.toast(
                                "warn",
                                "Plex server URL must start with http:// or https://",
                            );
                            return;
                        }
                        // Persist URL config BEFORE sealing plex.token so fresh installs do not trip
                        // backend policy rejecting URL changes while a token is already stored (UI-14).
                        let mut plex_patch = crate::json_lite::Map::new();
                        plex_patch.insert("url".to_string(), Value::String(u));
                        plex_patch.insert("enabled".to_string(), Value::Bool(true));
                        if let Some(dm) = s.defer_override.get_untracked().or_else(|| {
                            s.status
                                .get_untracked()
                                .get("defer_maintenance_during_streams")
                                .and_then(Value::as_bool)
                        }) {
                            plex_patch.insert(
                                "defer_maintenance_during_streams".to_string(),
                                Value::Bool(dm),
                            );
                        }
                        s.saving.set(true);
                        spawn_req_res(
                            "PATCH",
                            "/api/v1/config".to_string(),
                            Some(json!({ "plex": Value::Object(plex_patch) })),
                            Box::new(move |res| match res {
                                Ok(_) => {
                                    let _ = s.defer_override.try_set(None);
                                    if t.is_empty() {
                                        let _ = s.saving.try_set(false);
                                        app.toast("ok", "Plex settings saved");
                                        app.trigger_refresh();
                                    } else {
                                        spawn_req_res(
                                            "POST",
                                            crate::api::fmt_pre(
                                                "/api/v1/secrets/",
                                                &(url_encode("plex.token")),
                                            ),
                                            Some(json!({ "value": t })),
                                            Box::new(move |tok_res| {
                                                let _ = s.saving.try_set(false);
                                                match tok_res {
                                                    Ok(_) => {
                                                        let _ = s.plex_tok.try_set(String::new());
                                                        app.toast(
                                                            "ok",
                                                            "Plex settings and token saved",
                                                        );
                                                        app.trigger_refresh();
                                                    }
                                                    Err(e) => {
                                                        app.toast(
                                                                "danger",
                                                                format_plex_mutation_err(
                                                                    "Plex URL saved, but save Plex token",
                                                                    &e,
                                                                ),
                                                            );
                                                    }
                                                }
                                            }),
                                        );
                                    }
                                }
                                Err(e) => {
                                    let _ = s.saving.try_set(false);
                                    app.toast(
                                        "danger",
                                        format_plex_mutation_err("Save Plex settings", &e),
                                    );
                                }
                            }),
                        );
                    }),
                ),
            );
            let sign_in = d::btn_busy_dis(
                if existing { "btn sm" } else { "btn primary" },
                "Sign in with Plex PIN",
                "Creating PIN...",
                Box::new(move || s.pin_creating.get()),
                Box::new(move || {
                    !app.module_active("plex")
                        || s.pin_creating.get()
                        || s.pin_checking.get()
                        || s.testing.get()
                        || s.saving.get()
                }),
                Box::new(move || {
                    s.pin_check_out.set(None);
                    s.pin_info.set(None);
                    spawn_req_cb(
                        app,
                        "POST",
                        "/api/v1/plex/auth/pin".to_string(),
                        Some(json!({})),
                        Some(s.pin_creating),
                        "Failed to create Plex PIN",
                        Box::new(move |v| {
                            let _ = s.pin_info.try_set(Some(v));
                        }),
                    );
                }),
            );

            let pin_callout = d::dyn_v_boxed(Box::new(move || {
                let Some(pin) = s.pin_info.get() else {
                    return d::empty();
                };
                let pin_id = i_field(&pin, &["id", "pin_id"]);
                let code = s_field(&pin, &["code"]).to_string();
                let auth_url = safe_http_url(s_field(&pin, &["auth_url", "url"]));
                let expires = short_iso_time(s_field(&pin, &["expires_at"]));
                let mut head_row = vec![
                    crate::components::dom::strong_s("Plex PIN Authorization"),
                    d::span_t("badge mono sensitive-text", code),
                ];
                if !expires.is_empty() {
                    head_row.push(d::span_t(
                        "field-hint",
                        crate::api::fmt_pre("Expires ", &(expires)),
                    ));
                }
                let destination = s.plex_url.get_untracked();
                if !destination.trim().is_empty() {
                    head_row.push(d::span_t(
                        "field-hint sensitive-text",
                        format!("Server · {destination}"),
                    ));
                }
                let mut bar_btns = Vec::new();
                if let Some(href) = auth_url {
                    bar_btns.push(d::ext_link("btn xs primary", href, "Open plex.tv/link"));
                }
                bar_btns.push(d::btn_busy_dis(
                    "btn xs",
                    "Finish linking Plex",
                    "Checking...",
                    Box::new(move || s.pin_checking.get()),
                    Box::new(move || s.pin_checking.get() || pin_id <= 0),
                    Box::new(move || {
                        let u = s.plex_url.get_untracked().trim().to_string();
                        let poll_ep = crate::api::fmt_pre("/api/v1/plex/auth/pin/", &(pin_id));
                        let apply_ep = crate::api::fmt_wrap("/api/v1/plex/auth/pin/", &(pin_id), "/apply");
                        s.pin_checking.set(true);
                        // Read-only GET poll, followed by explicit POST /apply when claimed (UI-23).
                        spawn_req_res(
                            "GET",
                            poll_ep,
                            None,
                            Box::new(move |res| match res {
                                Ok(chk) => {
                                    let authed = b_field(&chk, &["authenticated"]);
                                    if !authed {
                                        let _ = s.pin_checking.try_set(false);
                                        let _ = s.pin_check_out.try_set(Some(chk));
                                        app.toast(
                                            "info",
                                            "PIN not authorized yet — authorize at plex.tv/link and check again.",
                                        );
                                        return;
                                    }
                                    let apply_body = if u.is_empty() {
                                        json!({})
                                    } else {
                                        json!({ "server_url": u })
                                    };
                                    spawn_req_res(
                                        "POST",
                                        apply_ep,
                                        Some(apply_body),
                                        Box::new(move |apply_res| {
                                            let _ = s.pin_checking.try_set(false);
                                            match apply_res {
                                                Ok(applied_v) => {
                                                    let applied = b_field(&applied_v, &["applied"]);
                                                    let applied_url = s_field(&applied_v, &["applied_url"])
                                                        .trim()
                                                        .to_string();
                                                    let _ = s.pin_check_out.try_set(Some(applied_v));
                                                    if applied {
                                                    let _ = s.plex_tok.try_set(String::new());
                                                    if !applied_url.is_empty() {
                                                            let _ = s.plex_url.try_set(applied_url);
                                                        }
                                                        let _ = s.pin_info.try_set(None);
                                                        app.toast(
                                                            "ok",
                                                            "Plex PIN authorized and token saved to Vault",
                                                        );
                                                        app.trigger_refresh();
                                                    } else {
                                                        app.toast(
                                                            "warn",
                                                            "PIN authorized, but no token was returned to apply.",
                                                        );
                                                    }
                                                }
                                                Err(e) => {
                                                    app.toast(
                                                        "danger",
                                                        format_plex_mutation_err("Apply Plex PIN", &e),
                                                    );
                                                }
                                            }
                                        }),
                                    );
                                }
                                Err(e) => {
                                    let _ = s.pin_checking.try_set(false);
                                    app.toast(
                                        "danger",
                                        format_plex_mutation_err("Check Plex PIN", &e),
                                    );
                                }
                            }),
                        );
                    }),
                ));
                bar_btns.push(d::btn_busy_dis(
                    "btn xs ghost",
                    "Cancel PIN",
                    "Finishing…",
                    Box::new(move || s.pin_checking.get()),
                    Box::new(move || s.pin_checking.get()),
                    Box::new(move || {
                        s.pin_info.set(None);
                        s.pin_check_out.set(None);
                    }),
                ));

                d::el_role(
                    "ops-callout info",
                    "status",
                    String::new(),
                    false,
                    vec![
                        crate::components::dom::el2("stack g-6 f-260 mw-0", d::el("flex wrap g-8", head_row), crate::components::dom::div_s("field-hint", "Approve this PIN on plex.tv/link. Return here and select Finish linking Plex to save the token in the vault.")),
                        d::el("ops-action-bar", bar_btns),
                    ],
                )
            }));

            let pin_linked = d::dyn_v_boxed(Box::new(move || {
                let Some(res) = s
                    .pin_check_out
                    .get()
                    .filter(|v| b_field(v, &["authenticated"]))
                else {
                    return d::empty();
                };
                let applied_url = s_field(&res, &["applied_url"]).trim().to_string();
                let servers = arr_field(&res, &["servers"]).to_vec();
                let mut left = vec![crate::components::dom::strong_s("Plex Account Linked")];
                if !applied_url.is_empty() {
                    left.push(crate::components::dom::el2(
                        "field-hint",
                        d::text("Active server URL: "),
                        d::span_t("sensitive-text mono", applied_url),
                    ));
                }
                if !servers.is_empty() {
                    left.push(d::el(
                        "flex wrap g-6",
                        servers
                            .into_iter()
                            .take(4)
                            .map(|srv| {
                                let name = s_field(&srv, &["name"]).to_string();
                                let rec = s_field(&srv, &["recommended_url"]).to_string();
                                let mut kids = vec![d::span_t("sensitive-text trunc", name)];
                                if !rec.is_empty() {
                                    kids.push(d::btn(
                                        "btn xs",
                                        "Use URL",
                                        Box::new(move || s.plex_url.set(rec.clone())),
                                    ));
                                }
                                d::el("subbox row p-6-10 g-8", kids)
                            })
                            .collect(),
                    ));
                }
                d::el_role(
                    "ops-callout ok",
                    "status",
                    String::new(),
                    false,
                    vec![
                        d::el("stack g-6 f-260 mw-0", left),
                        d::btn(
                            "btn xs ghost",
                            "Dismiss",
                            Box::new(move || s.pin_check_out.set(None)),
                        ),
                    ],
                )
            }));

            let test_callout = d::dyn_v_boxed(Box::new(move || {
                let Some(res) = s.test_result.get() else {
                    return d::empty();
                };
                let id = res.get("identity");
                let name = id
                    .map(|x| s_field(x, &["friendly_name"]))
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let ver = id
                    .map(|x| s_field(x, &["version"]))
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let lat = id.map(|x| i_field(x, &["latency_ms"])).unwrap_or(0);
                let secs = arr_field(&res, &["sections"]).len();
                let previews = arr_field(&res, &["path_previews"]).to_vec();
                let heading = if name.is_empty() {
                    crate::api::fmt_wrap("Connection Verified (", &(lat), " ms)")
                } else {
                    crate::api::sbuf!("Connection Verified — ", name, " (", lat, " ms)")
                };
                let mut top = vec![d::strong_cls("sensitive-text", heading)];
                if !ver.is_empty() {
                    top.push(d::span_t("badge mono", crate::api::fmt_pre("v", &(ver))));
                }
                top.push(d::span_t(
                    "badge info",
                    crate::api::fmt_suf(&(secs), " library section(s)"),
                ));

                let mut body_kids = vec![d::el("flex wrap g-8", top)];
                if !previews.is_empty() {
                    let mut p_rows = vec![crate::components::dom::div_s(
                        "field-hint",
                        "Sample path mapping check:",
                    )];
                    for p in previews {
                        let src = s_field(&p, &["monarr_path"]).to_string();
                        let dst = s_field(&p, &["mapped_plex_path"]).to_string();
                        let sec_t = s_field(&p, &["matched_section_title"]).to_string();
                        let ok_map = b_field(&p, &["ok"]);
                        let lbl = if ok_map && !sec_t.is_empty() {
                            crate::api::fmt_pre("Section: ", &(sec_t))
                        } else if ok_map {
                            "Mapped".to_string()
                        } else {
                            "Unmapped".to_string()
                        };
                        p_rows.push(crate::components::dom::el2(
                            "row fs-12 g-8",
                            d::span_t(
                                "mono trunc sensitive-text f-200",
                                crate::api::sbuf!(src, " → ", dst),
                            ),
                            d::status_badge(if ok_map { "ok" } else { "warn" }, lbl),
                        ));
                    }
                    body_kids.push(d::el("stack g-4", p_rows));
                }

                d::el_role(
                    "ops-callout ok",
                    "status",
                    String::new(),
                    false,
                    vec![
                        d::el("stack g-6 f-260 mw-0", body_kids),
                        d::btn(
                            "btn xs ghost",
                            "Dismiss",
                            Box::new(move || s.test_result.set(None)),
                        ),
                    ],
                )
            }));

            let sections_view = d::dyn_v_boxed(Box::new(move || {
                let st = s.status.get();
                let sections = arr_field(&st, &["sections"]).to_vec();
                if sections.is_empty() {
                    return d::empty();
                }
                let pills: Vec<AnyView> = sections
                    .into_iter()
                    .map(|sec| {
                        let key = s_field(&sec, &["section_key", "key"]).to_string();
                        let title = s_field(&sec, &["title"]).to_string();
                        let stype = s_field(&sec, &["section_type"]);
                        let count = i_field(&sec, &["item_count"]);
                        let (_, type_lbl, icon) = humanize_media_kind(stype);
                        d::span_kids(
                            "badge",
                            vec![
                                d::icon(icon, 12),
                                d::span_t(
                                    "sensitive-text",
                                    crate::api::sbuf!(title, " (#", key, ")"),
                                ),
                                d::span_t(
                                    "field-hint",
                                    crate::api::sbuf!("· ", type_lbl, " · ", count),
                                ),
                            ],
                        )
                    })
                    .collect();
                crate::components::dom::el2(
                    "stack g-6",
                    crate::components::dom::div_s("field-label", "Synced Library Sections"),
                    d::el("flex wrap g-6", pills),
                )
            }));

            let manual = d::fieldset_dis("stack g-12 plex-fields",
                Box::new(move || s.testing.get() || s.saving.get() || s.pin_checking.get()), vec![
                    fields,
                    d::p_s("field-hint", "Use the address Monarr can reach. Leave the token blank to keep a saved one. Test checks the connection without saving changes."),
                    defer_toggle,
                    actions,
                    test_callout,
                ]);
            let manual = if existing {
                manual
            } else {
                d::details_box(
                    "subbox",
                    "field-label",
                    d::text("Use a server URL and token instead"),
                    vec![manual],
                )
            };
            d::el(
                "card stack g-12",
                vec![
                    head,
                    err_alert,
                    d::hide_when(
                        Box::new(move || s.pin_info.with(Option::is_some)),
                        d::el1("flex", sign_in),
                    ),
                    pin_callout,
                    pin_linked,
                    d::hide_when(Box::new(move || s.pin_info.with(Option::is_some)), manual),
                    sections_view,
                ],
            )
        }),
    )
}

fn render_kpi_strip(app: AppState, status: RwSignal<Value>, drift: RwSignal<Value>) -> AnyView {
    d::show_if_boxed(
        Box::new(move || {
            if !app.module_active("plex") {
                return false;
            }
            let st = status.get();
            let has_sync = st.get("last_sync").is_some_and(|v| !v.is_null());
            has_sync || !drift.get().is_null()
        }),
        Box::new(move || {
            d::dyn_v_boxed(Box::new(move || {
                let st = status.get();
                let sync = st.get("last_sync").filter(|v| !v.is_null());
                let dr = drift.get();
                let sections = arr_field(&st, &["sections"]);

                let (items_val, items_detail) = if let Some(s) = sync {
                    let synced = i_field(s, &["items_synced"]).max(0);
                    let secs = i_field(s, &["sections_synced"]).max(0);
                    (
                        synced.to_string(),
                        crate::api::fmt_suf(&(secs), " library sections"),
                    )
                } else if !sections.is_empty() {
                    let cached_sum: i64 = sections
                        .iter()
                        .map(|sec| i_field(sec, &["item_count"]).max(0))
                        .sum();
                    (
                        cached_sum.to_string(),
                        crate::api::fmt_suf(&(sections.len()), " library sections (cached)"),
                    )
                } else {
                    ("—".to_string(), "Run Sync Plex Index".to_string())
                };

                let (match_val, match_detail, match_tone) = if let Some(s) = sync {
                    let synced = i_field(s, &["items_synced"]).max(0);
                    let exact = i_field(s, &["matched_exact_guid"]).max(0);
                    let path_m = i_field(s, &["matched_path"]).max(0);
                    let fuzzy_m = i_field(s, &["matched_fuzzy"]).max(0);
                    let unmatched = i_field(s, &["unmatched_in_plex"]).max(0);
                    let val = if synced > 0 {
                        let pct = (exact as f64 * 100.0) / synced as f64;
                        crate::api::sbuf!(exact, " (", fmt_fixed0(pct), "%)")
                    } else {
                        exact.to_string()
                    };
                    let extra = path_m + fuzzy_m;
                    let detail = if extra > 0 {
                        crate::api::sbuf!(unmatched, " unmatched in Plex · ", extra, " path/fuzzy")
                    } else {
                        crate::api::fmt_suf(&(unmatched), " unmatched in Plex")
                    };
                    let tone = if synced > 0 && unmatched == 0 {
                        "ok"
                    } else if unmatched > 0 {
                        "warn"
                    } else {
                        ""
                    };
                    (val, detail, tone)
                } else {
                    let matched =
                        i_field(dr.get("counts").unwrap_or(&Value::Null), &["total_matched"])
                            .max(0);
                    let missing_c = bucket_count(&dr, DriftBucket::MissingInPlex) as i64;
                    let unmatched_c = bucket_count(&dr, DriftBucket::UnmatchedInPlex);
                    let denom = matched + missing_c;
                    let val = if denom > 0 {
                        let pct = (matched as f64 * 100.0) / denom as f64;
                        crate::api::sbuf!(matched, " (", fmt_fixed0(pct), "%)")
                    } else {
                        matched.to_string()
                    };
                    (
                        val,
                        crate::api::fmt_suf(&(unmatched_c), " unmatched in Plex"),
                        "",
                    )
                };

                let (drift_val, drift_detail, drift_tone) = if dr.is_null() {
                    ("—".to_string(), "Drift report pending".to_string(), "")
                } else {
                    let missing = bucket_count(&dr, DriftBucket::MissingInPlex);
                    let unmatched = bucket_count(&dr, DriftBucket::UnmatchedInPlex);
                    let plex_only = bucket_count(&dr, DriftBucket::PlexOnly);
                    let stale = bucket_count(&dr, DriftBucket::StaleInPlex);
                    let total_drift = missing + unmatched + plex_only + stale;
                    let tone = if total_drift == 0 {
                        "ok"
                    } else if missing > 0 || stale > 0 {
                        "warn"
                    } else {
                        "accent"
                    };
                    let detail = if plex_only > 0 {
                        crate::api::sbuf!(
                            missing,
                            " missing · ",
                            unmatched,
                            " unmatched · ",
                            plex_only,
                            " Plex-only · ",
                            stale,
                            " stale"
                        )
                    } else {
                        crate::api::sbuf!(
                            missing,
                            " missing · ",
                            unmatched,
                            " unmatched · ",
                            stale,
                            " stale"
                        )
                    };
                    (total_drift.to_string(), detail, tone)
                };

                let ver = st
                    .get("health")
                    .map(|h| s_field(h, &["version"]))
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let mode_label = humanize_artwork_mode(s_field(&st, &["artwork_mode"]));

                crate::components::dom::el4(
                    "kpi-grid",
                    d::kpi_card("Plex Items Synced", items_val, items_detail),
                    d::kpi_tone("Catalog Match Rate", match_val, match_detail, match_tone),
                    d::kpi_tone("Library Drift", drift_val, drift_detail, drift_tone),
                    d::kpi_card(
                        "Server & Artwork",
                        if ver.is_empty() {
                            "—".to_string()
                        } else {
                            ver
                        },
                        crate::api::fmt_pre("Artwork mode: ", &(mode_label)),
                    ),
                )
            }))
        }),
    )
}

fn render_sessions_card(app: AppState, s: PlexSessionsState) -> AnyView {
    crate::components::dom::el1(
        "card",
        d::dyn_v_boxed(Box::new(move || {
            let sv = s.sessions_val.get();
            let st = s.status.get();
            let err_opt = s.sessions_err.get();
            let list = arr_field(&sv, &["sessions", "items"]).to_vec();
            let transcode_count = i_field(&sv, &["transcode_count"]).max(0) as usize;
            let defer_msg = s_field(&sv, &["defer_maintenance"]).trim().to_string();
            let defer_enabled = defer_policy_enabled(&sv, &st);
            let defer_active = !list.is_empty() && !defer_msg.is_empty();

            let mut head_left = vec![d::div_t(
                "card-title",
                crate::api::fmt_wrap("Active Playback Sessions (", &(list.len()), ")"),
            )];
            if transcode_count > 0 {
                head_left.push(d::status_badge(
                    "warn",
                    crate::api::fmt_suf(&(transcode_count), " Transcode"),
                ));
            }
            let mut head_kids = vec![d::el("flex wrap mw-0 g-8", head_left)];
            if defer_active {
                head_kids.push(d::badge_icon(
                    "info",
                    "Maintenance Paused".to_string(),
                    IconKind::Pause,
                ));
            } else if defer_enabled == Some(false) && !list.is_empty() {
                head_kids.push(d::badge_icon(
                    "info",
                    "Maintenance Allowed".to_string(),
                    IconKind::Play,
                ));
            } else if defer_enabled == Some(false) {
                head_kids.push(crate::components::dom::el2(
                    "flex wrap g-8",
                    d::badge_icon("info", "Playback Guard Off".to_string(), IconKind::Info),
                    d::btn_busy_dis(
                        "btn xs",
                        "Pause During Playback",
                        "Updating...",
                        Box::new(move || s.toggling_defer.get()),
                        Box::new(move || !app.module_active("plex") || s.toggling_defer.get()),
                        Box::new(move || {
                            run_set_defer_maintenance(app, s.toggling_defer, s.defer_override, true)
                        }),
                    ),
                ));
            }

            let mut card_kids = vec![d::el("card-head", head_kids)];
            if let Some(err) = err_opt.clone() {
                card_kids.push(d::el_role(
                    "banner danger",
                    "alert",
                    String::new(),
                    false,
                    vec![
                        d::span_t(
                            "sensitive-text",
                            crate::api::fmt_pre("Failed to load Plex sessions: ", &err),
                        ),
                        d::btn("btn xs", "Retry", move || app.trigger_refresh()),
                    ],
                ));
            }
            if defer_active {
                card_kids.push(d::el_role(
                    "ops-callout info",
                    "status",
                    String::new(),
                    false,
                    vec![
                        crate::components::dom::el2(
                            "stack g-4 mw-0 f-240",
                            crate::components::dom::strong_s(
                                "Routine Maintenance Paused During Playback",
                            ),
                            d::div_t(
                                "field-hint",
                                format_defer_callout_hint(list.len(), transcode_count),
                            ),
                        ),
                        crate::components::dom::el1(
                            "ops-action-bar",
                            d::btn_busy_dis(
                                "btn xs",
                                "Allow During Playback",
                                "Updating...",
                                Box::new(move || s.toggling_defer.get()),
                                Box::new(move || {
                                    !app.module_active("plex") || s.toggling_defer.get()
                                }),
                                Box::new(move || {
                                    run_set_defer_maintenance(
                                        app,
                                        s.toggling_defer,
                                        s.defer_override,
                                        false,
                                    )
                                }),
                            ),
                        ),
                    ],
                ));
            } else if !list.is_empty() && defer_enabled == Some(false) {
                card_kids.push(d::el_role(
                    "ops-callout info",
                    "status",
                    String::new(),
                    false,
                    vec![
                        crate::components::dom::el2("stack g-4 mw-0 f-240", crate::components::dom::strong_s("Routine Maintenance Allowed During Playback"), crate::components::dom::div_s("field-hint", "Background transcodes, integrity scans, subtitle recovery, and collection syncs may run while Plex streams are active. Destructive cleanup and retention still wait for playback to stop.")),
                        crate::components::dom::el1("ops-action-bar", d::btn_busy_dis(
                                "btn xs",
                                "Pause During Playback",
                                "Updating...",
                                Box::new(move || s.toggling_defer.get()),
                                Box::new(move || {
                                    !app.module_active("plex") || s.toggling_defer.get()
                                }),
                                Box::new(move || {
                                    run_set_defer_maintenance(
                                        app,
                                        s.toggling_defer,
                                        s.defer_override,
                                        true,
                                    )
                                }),
                            )),
                    ],
                ));
            }

            if list.is_empty() {
                if err_opt.is_none() {
                    card_kids.push(d::empty_state(
                        "No active streams",
                        "Direct Play and transcodes on Plex will appear here live.",
                    ));
                }
            } else {
                let cards: Vec<AnyView> = list
                    .into_iter()
                    .map(|s| {
                        let title = s_field(&s, &["title"]).trim().to_string();
                        let gp = s_field(&s, &["grandparent_title"]).trim().to_string();
                        let display_title = match (gp.is_empty(), title.is_empty()) {
                            (false, false) => crate::api::sbuf!(gp, " — ", title),
                            (false, true) => gp,
                            (true, false) => title,
                            (true, true) => "Active Stream".to_string(),
                        };
                        let user = {
                            let u = s_field(&s, &["user", "username"]).trim();
                            if u.is_empty() {
                                "Unknown user".to_string()
                            } else {
                                u.to_string()
                            }
                        };
                        let player = s_field(&s, &["player"]).trim().to_string();
                        let platform = s_field(&s, &["platform"]).trim().to_string();
                        let client_str = match (player.is_empty(), platform.is_empty()) {
                            (false, false) => crate::api::sbuf!(player, " (", platform, ")"),
                            (false, true) => player,
                            (true, false) => platform,
                            (true, true) => String::new(),
                        };
                        let (st_tone, st_label, st_icon) =
                            humanize_session_state(s_field(&s, &["state", "player_state"]));
                        let decision = s_field(&s, &["decision"]).trim().to_ascii_lowercase();
                        let is_transcode =
                            b_field(&s, &["is_transcode"]) || decision == "transcode";
                        let transcode_detail =
                            s_field(&s, &["transcode_detail"]).trim().to_string();
                        let (dec_tone, dec_label) = if is_transcode {
                            ("warn", "Transcode".to_string())
                        } else if super::plex_is_direct_stream(&decision) {
                            ("info", "Direct Stream".to_string())
                        } else {
                            ("ok", "Direct Play".to_string())
                        };
                        let pct = f_field(&s, &["progress_pct"]).clamp(0.0, 100.0);
                        let bitrate = i_field(&s, &["bitrate_kbps"]).max(0);
                        let cid = s_field(&s, &["catalog_item_id"]).trim().to_string();

                        let mut meta = vec![d::span_t("sensitive-text", user)];
                        if !client_str.is_empty() {
                            meta.push(crate::components::dom::span_s("", "·"));
                            meta.push(d::span_t("sensitive-text", client_str));
                        }
                        if pct > 0.0 {
                            meta.push(d::span_t(
                                "",
                                crate::api::fmt_wrap("· ", &(fmt_fixed0(pct)), "%"),
                            ));
                        }
                        if bitrate > 0 {
                            meta.push(d::span_t(
                                "mono",
                                crate::api::fmt_wrap("· ", &(bitrate), " kbps"),
                            ));
                        }

                        let mut dec_kids = vec![d::status_badge(dec_tone, dec_label)];
                        if !transcode_detail.is_empty() {
                            dec_kids.push(d::span_t("field-hint trunc", transcode_detail));
                        }
                        let mut bot_kids = vec![d::el("flex wrap g-6 mw-0", dec_kids)];
                        if !cid.is_empty() {
                            bot_kids.push(lib_detail_btn(app, cid));
                        }

                        crate::components::dom::el3(
                            "subbox stack g-8 mw-0",
                            crate::components::dom::el2(
                                "row ai-start",
                                crate::components::dom::el1(
                                    "mw-0 f-160 fw-600",
                                    d::span_t("sensitive-text trunc", display_title),
                                ),
                                d::badge_icon(st_tone, st_label, st_icon),
                            ),
                            d::el("flex wrap field-hint g-6", meta),
                            d::el("row", bot_kids),
                        )
                    })
                    .collect();
                card_kids.push(d::el("auto-grid", cards));
            }

            card_kids.into_any()
        })),
    )
}

fn render_drift_workbench(app: AppState, s: PlexDriftState) -> AnyView {
    let head = crate::components::dom::el2("card-head", crate::components::dom::el2("mw-0", crate::components::dom::div_s("card-title", "3-Way Library Drift Audit (Disk ↔ Monarr ↔ Plex)"), crate::components::dom::div_s("card-sub", "Compare files on disk, Monarr's catalog, and Plex libraries to resolve missing, unmatched, or stale entries.")), d::dyn_v_boxed(Box::new(move || {
                let dr = s.drift.get();
                if dr.is_null() {
                    return d::empty();
                }
                let matched =
                    i_field(dr.get("counts").unwrap_or(&Value::Null), &["total_matched"]).max(0);
                d::status_badge(
                    if matched > 0 { "ok" } else { "info" },
                    crate::api::fmt_suf(&(matched), " Matched"),
                )
            })));

    let bucket_chips = crate::components::dom::el1(
        "chip-bar",
        d::dyn_v_boxed(Box::new(move || {
            let dr = s.drift.get();
            DriftBucket::ALL
                .into_iter()
                .map(|bucket| {
                    let count = bucket_count(&dr, bucket);
                    let label = crate::api::sbuf!(bucket.label(), " (", count, ")");
                    d::chip_btn_dyn(
                        Box::new(move || s.drift_bucket.get() == bucket),
                        Box::new(move || label.clone()),
                        Box::new(move || s.drift_bucket.set(bucket)),
                    )
                })
                .collect::<Vec<AnyView>>()
                .into_any()
        })),
    );

    let bucket_note = d::el_role(
        "ops-callout info",
        "note",
        String::new(),
        false,
        vec![d::dyn_v_boxed(Box::new(move || {
            let b = s.drift_bucket.get();
            crate::components::dom::el2(
                "mw-0 f-240",
                d::strong_t(b.label().to_string()),
                d::div_t("field-hint", b.description().to_string()),
            )
        }))],
    );

    let filter_bar = crate::components::dom::el2(
        "ops-filter-bar",
        crate::components::dom::el2(
            "flex wrap f-240 mw-0 g-6",
            d::input_sig(
                "search",
                "input-sm",
                "Filter title, path, or reason...",
                s.drift_search,
            ),
            d::show_if_boxed(
                Box::new(move || !s.drift_search.get().is_empty()),
                Box::new(move || {
                    d::btn(
                        "btn xs ghost",
                        "Clear",
                        Box::new(move || s.drift_search.set(String::new())),
                    )
                }),
            ),
        ),
        crate::components::dom::el1(
            "ops-action-bar",
            d::dyn_v_boxed(Box::new(move || {
                let bucket = s.drift_bucket.get();
                let dr = s.drift.get();
                let st = s.status.get();
                let sec_map = section_title_map(&st);
                let raw_items = arr_field(&dr, &[bucket.json_key()]).to_vec();
                let mut buttons: Vec<AnyView> = Vec::new();

                if bucket == DriftBucket::MissingInPlex && !raw_items.is_empty() {
                    let items_for_dry = raw_items.clone();
                    let sec_map_dry = sec_map.clone();
                    buttons.push(d::btn_dyn(
                        || "btn sm primary",
                        move || {
                            !app.module_active("plex")
                                || s.dry_run_scanning.get()
                                || s.scanning_key.get().is_some()
                        },
                        move || {
                            if let Some((done, total)) = s.scan_progress.get() {
                                crate::api::sbuf!("Scanning ", done, " / ", total, "...")
                            } else if s.dry_run_scanning.get() {
                                "Previewing...".to_string()
                            } else {
                                "Scan All Missing (Dry-Run)".to_string()
                            }
                        },
                        move || {
                            if !app.can_review_change() || s.dry_run_scanning.get_untracked() {
                                return;
                            }
                            let items = items_for_dry.clone();
                            let sec_lookup = sec_map_dry.clone();
                            s.scan_cancel.set(false);
                            s.dry_run_scanning.set(true);
                            s.scan_progress.set(None);
                            spawn_local(async move {
                                let mut seen_paths = BTreeSet::new();
                                let mut unique_targets: Vec<(String, String)> = Vec::new();
                                for it in &items {
                                    let path = s_field(it, &["scan_path"]).trim().to_string();
                                    if path.is_empty() || !seen_paths.insert(path.clone()) {
                                        continue;
                                    }
                                    unique_targets.push((format_title_with_year(it), path));
                                }
                                let total_unique = unique_targets.len();
                                let batch_limit = 25usize;
                                let planned = total_unique.min(batch_limit);
                                let mut lines = Vec::new();
                                let mut ok_cnt = 0usize;
                                let mut err_cnt = 0usize;
                                let mut cancelled = false;

                                for (idx, (title, path)) in
                                    unique_targets.into_iter().take(batch_limit).enumerate()
                                {
                                    if s.scan_cancel.try_get_untracked() == Some(true) {
                                        cancelled = true;
                                        break;
                                    }
                                    let _ = s.scan_progress.try_set(Some((idx + 1, planned)));
                                    match api_post(
                                        "/api/v1/plex/scan",
                                        json!({ "path": path, "dry_run": true }),
                                    )
                                    .await
                                    {
                                        Ok(res) => {
                                            let sk_val =
                                                s_field(&res, &["section_key"]).to_string();
                                            let mp = s_field(&res, &["plex_path"]).to_string();
                                            let err_s =
                                                s_field(&res, &["error"]).trim().to_string();
                                            if err_s.is_empty() {
                                                ok_cnt += 1;
                                                lines.push(ScanPreviewLine {
                                                    label: title,
                                                    section_key: format_section_label(
                                                        &sk_val,
                                                        &sec_lookup,
                                                    ),
                                                    plex_path: mp,
                                                    error: None,
                                                });
                                            } else {
                                                err_cnt += 1;
                                                lines.push(ScanPreviewLine {
                                                    label: title,
                                                    section_key: format_section_label(
                                                        &sk_val,
                                                        &sec_lookup,
                                                    ),
                                                    plex_path: mp,
                                                    error: Some(err_s),
                                                });
                                            }
                                        }
                                        Err(e) => {
                                            err_cnt += 1;
                                            lines.push(ScanPreviewLine {
                                                label: title,
                                                section_key: "Unresolved".to_string(),
                                                plex_path: path,
                                                error: Some(e.to_string()),
                                            });
                                        }
                                    }
                                }

                                let truncated_note = if cancelled {
                                    " (cancelled by operator)".to_string()
                                } else if total_unique > batch_limit {
                                    crate::api::sbuf!(
                                        " (previewed first ",
                                        batch_limit,
                                        " of ",
                                        total_unique,
                                        " unique paths)"
                                    )
                                } else {
                                    String::new()
                                };
                                let tone = if cancelled || err_cnt > 0 {
                                    "warn"
                                } else {
                                    "info"
                                };
                                let _ = s.scan_callout.try_set(Some(ScanCallout {
                                    tone,
                                    title: crate::api::sbuf!(
                                        "Dry-Run Scan Preview — ",
                                        lines.len(),
                                        " path(s)",
                                        truncated_note
                                    ),
                                    summary: crate::api::sbuf!(
                                        ok_cnt,
                                        " resolved to Plex sections · ",
                                        err_cnt,
                                        " unresolved/error(s). No live scans were sent."
                                    ),
                                    lines,
                                }));
                                app.toast(
                                    tone,
                                    crate::api::sbuf!(
                                        if cancelled {
                                            "Dry-run cancelled: "
                                        } else {
                                            "Dry-run resolved "
                                        },
                                        ok_cnt,
                                        " path(s), ",
                                        err_cnt,
                                        " error(s)"
                                    ),
                                );
                                let _ = s.scan_progress.try_set(None);
                                let _ = s.scan_cancel.try_set(false);
                                let _ = s.dry_run_scanning.try_set(false);
                            });
                        },
                    ));
                    if s.dry_run_scanning.get() {
                        buttons.push(d::btn("btn sm danger", "Cancel", move || {
                            s.scan_cancel.set(true);
                        }));
                    }
                }

                let mut bucket_sections: BTreeSet<String> = BTreeSet::new();
                if bucket == DriftBucket::MissingInPlex {
                    for key in sec_map.keys() {
                        bucket_sections.insert(key.clone());
                    }
                } else {
                    for it in &raw_items {
                        let sec_k = s_field(it, &["section_key"]).trim();
                        if !sec_k.is_empty() {
                            bucket_sections.insert(sec_k.to_string());
                        }
                    }
                }

                for sec_k in bucket_sections.into_iter().take(3) {
                    let lbl = format_section_label(&sec_k, &sec_map);
                    let btn_lbl = crate::api::fmt_pre("Scan ", &(lbl));
                    let row_k = crate::api::fmt_pre("section:", &(sec_k));
                    let row_k_cmp = row_k.clone();
                    let sk_send = sec_k;
                    let title_send = lbl;
                    let sec_map_send = sec_map.clone();
                    buttons.push(d::btn_dyn(
                        || "btn sm sensitive-text",
                        move || !app.module_active("plex") || s.scanning_key.get().is_some(),
                        move || {
                            if s.scanning_key.get().as_deref() == Some(row_k_cmp.as_str()) {
                                "Scanning...".to_string()
                            } else {
                                btn_lbl.clone()
                            }
                        },
                        move || {
                            run_single_scan(
                                app,
                                s.scanning_key,
                                s.scan_callout,
                                row_k.clone(),
                                title_send.clone(),
                                Some(sk_send.clone()),
                                None,
                                sec_map_send.clone(),
                            );
                        },
                    ));
                }

                if bucket == DriftBucket::StaleInPlex {
                    let mut stale_sections: BTreeSet<String> = BTreeSet::new();
                    for it in &raw_items {
                        let sk = s_field(it, &["section_key"]).trim();
                        if !sk.is_empty() {
                            stale_sections.insert(sk.to_string());
                        }
                    }
                    for sec_k in stale_sections.into_iter().take(3) {
                        let lbl = format_section_label(&sec_k, &sec_map);
                        let btn_lbl = crate::api::fmt_wrap("Empty Trash (", &lbl, ")");
                        let sk_send = sec_k;
                        let lbl_confirm = lbl;
                        buttons.push(d::btn_dyn(
                            || "btn sm danger",
                            move || !app.module_active("plex"),
                            move || btn_lbl.clone(),
                            move || {
                                if !app.can_review_change() {
                                    return;
                                }
                                app.danger_confirm.set(Some(DangerConfirmReq {
                                    title: "Empty Plex Section Trash?".to_string(),
                                    subtitle: lbl_confirm.clone(),
                                    blast_summary: crate::api::fmt_wrap(
                                        "Permanently removes unavailable/deleted entries from ",
                                        &lbl_confirm,
                                        " in Plex. Verify disconnected drives are mounted first.",
                                    ),
                                    confirm_label: "Empty Trash".to_string(),
                                    ack_label: None,
                                    endpoint: crate::api::fmt_wrap(
                                        "/api/v1/plex/sections/",
                                        &url_encode(&sk_send),
                                        "/empty-trash",
                                    ),
                                    method: "POST".to_string(),
                                    payload: json!({}),
                                    on_done_msg: "Plex section trash emptied".to_string(),
                                }));
                            },
                        ));
                    }
                }

                buttons.push(d::btn_busy_dis(
                    "btn sm",
                    "Re-Sync Plex Index",
                    "Syncing...",
                    Box::new(move || s.syncing.get()),
                    Box::new(move || !app.module_active("plex") || s.syncing.get()),
                    Box::new(move || run_plex_sync_action(app, s.syncing)),
                ));

                buttons.into_any()
            })),
        ),
    );

    let callout_view = d::dyn_v_boxed(Box::new(move || {
        let Some(callout) = s.scan_callout.get() else {
            return d::empty();
        };
        let resolved_paths: Vec<String> = callout
            .lines
            .iter()
            .filter(|ln| ln.error.is_none() && !ln.plex_path.is_empty())
            .map(|ln| ln.plex_path.clone())
            .collect();
        let mut left = vec![
            d::strong_cls("sensitive-text", callout.title),
            d::div_t("field-hint sensitive-text", callout.summary),
        ];
        if !callout.lines.is_empty() {
            let line_views: Vec<AnyView> = callout
                .lines
                .into_iter()
                .map(|ln| {
                    let has_err = ln.error.is_some();
                    let err_msg = ln.error.unwrap_or_default();
                    let plex_title = ln.plex_path.clone();
                    let mut ln_left = vec![
                        crate::components::dom::el1(
                            "fw-600",
                            d::span_t("sensitive-text trunc", ln.label),
                        ),
                        super::div_safe_title(
                            app,
                            "mono trunc sensitive-text field-hint",
                            plex_title,
                            ln.plex_path,
                        ),
                    ];
                    if has_err {
                        ln_left.push(d::div_t("field-hint sensitive-text", err_msg));
                    }
                    crate::components::dom::el2(
                        "subbox row p-6-10 g-8 fs-12",
                        d::el("mw-0 f-220", ln_left),
                        d::span_t(
                            if has_err {
                                "badge warn sensitive-text"
                            } else {
                                "badge ok sensitive-text"
                            },
                            ln.section_key,
                        ),
                    )
                })
                .collect();
            left.push(d::el("ops-scroll-list scroll-xs", line_views));
        }
        let mut right_btns = Vec::new();
        if !resolved_paths.is_empty() {
            let apply_cnt = resolved_paths.len();
            right_btns.push(d::btn_dyn(
                || "btn xs primary",
                move || !app.module_active("plex") || s.dry_run_scanning.get(),
                move || crate::api::fmt_wrap("Apply Preview (", &apply_cnt, ")"),
                move || {
                    if !app.can_review_change() || s.dry_run_scanning.get_untracked() {
                        return;
                    }
                    let paths = resolved_paths.clone();
                    let n = paths.len();
                    s.scan_cancel.set(false);
                    s.dry_run_scanning.set(true);
                    spawn_local(async move {
                        let mut ok_c = 0usize;
                        let mut err_c = 0usize;
                        for (idx, p) in paths.into_iter().enumerate() {
                            if s.scan_cancel.try_get_untracked() == Some(true) {
                                break;
                            }
                            let _ = s.scan_progress.try_set(Some((idx + 1, n)));
                            match api_post(
                                "/api/v1/plex/scan",
                                json!({ "path": p, "dry_run": false }),
                            )
                            .await
                            {
                                Ok(_) => ok_c += 1,
                                Err(_) => err_c += 1,
                            }
                        }
                        app.toast(
                            if ok_c < n { "warn" } else { "ok" },
                            crate::api::sbuf!(
                                "Live Plex scan: ",
                                ok_c,
                                " of ",
                                n,
                                " sent, ",
                                err_c,
                                " error(s)"
                            ),
                        );
                        let _ = s.scan_progress.try_set(None);
                        let _ = s.scan_cancel.try_set(false);
                        let _ = s.dry_run_scanning.try_set(false);
                        app.trigger_refresh();
                    });
                },
            ));
        }
        right_btns.push(d::btn(
            "btn xs ghost",
            "Dismiss",
            Box::new(move || s.scan_callout.set(None)),
        ));
        d::el_role(
            callout_cls(callout.tone),
            "status",
            String::new(),
            false,
            vec![
                d::el("stack g-6 f-280 mw-0", left),
                d::el("flex wrap g-6", right_btns),
            ],
        )
    }));

    let table_view = d::dyn_v_boxed(Box::new(move || {
        if !app.module_active("plex") {
            return d::empty_state(
                "Plex module is disabled",
                "Enable the Plex module in Settings → Setup & Modules to audit library drift.",
            );
        }
        let dr = s.drift.get();
        if dr.is_null() {
            if let Some(err) = s.drift_err.get() {
                return d::el_role(
                    "banner danger",
                    "alert",
                    String::new(),
                    false,
                    vec![
                        d::span_t(
                            "sensitive-text",
                            crate::api::fmt_pre("Failed to load Plex drift report: ", &err),
                        ),
                        d::btn("btn xs", "Retry", move || app.trigger_refresh()),
                    ],
                );
            }
            return d::empty_state(
                "Drift report not loaded yet",
                "Click Refresh or Sync Plex Index to audit Disk ↔ Monarr ↔ Plex.",
            );
        }

        let bucket = s.drift_bucket.get();
        let query = s.drift_search.get().trim().to_ascii_lowercase();
        let total_bucket = bucket_count(&dr, bucket);
        let items = arr_field(&dr, &[bucket.json_key()]);
        let sec_map = section_title_map(&s.status.get());

        let filtered: Vec<Value> = items
            .iter()
            .filter(|it| {
                if query.is_empty() {
                    return true;
                }
                let title = s_field(it, &["title"]);
                let path = s_field(it, &["scan_path", "file_path"]);
                let reason = s_field(it, &["reason"]);
                let sec = s_field(it, &["section_key"]);
                let sec_name = sec_map.get(sec).map(String::as_str).unwrap_or("");
                contains_ci(title, &query)
                    || contains_ci(path, &query)
                    || contains_ci(reason, &query)
                    || contains_ci(sec, &query)
                    || contains_ci(sec_name, &query)
            })
            .cloned()
            .collect();

        let count_hint = if total_bucket > items.len() {
            crate::api::sbuf!(
                "Showing ",
                filtered.len(),
                " of ",
                items.len(),
                " loaded item(s) (",
                total_bucket,
                " total in Plex drift report)"
            )
        } else {
            crate::api::sbuf!("Showing ", filtered.len(), " of ", items.len(), " item(s)")
        };

        if filtered.is_empty() {
            let (empty_title, empty_detail) = if !query.is_empty() {
                (
                    "No drift items match your filter".to_string(),
                    "Clear the search box to inspect all items in this bucket.".to_string(),
                )
            } else {
                (
                    crate::api::fmt_pre("Zero items in ", &(bucket.label())),
                    bucket.description().to_string(),
                )
            };
            return crate::components::dom::el2(
                "stack g-8",
                d::div_t("field-hint", count_hint),
                empty_state_dyn(empty_title, empty_detail),
            );
        }

        if bucket == DriftBucket::MissingInPlex {
            let rows: Vec<AnyView> = filtered
                .into_iter()
                .map(|it| {
                    let cid = s_field(&it, &["catalog_item_id"]).trim().to_string();
                    let title_disp = format_title_with_year(&it);
                    let (k_tone, k_label, k_icon) = humanize_media_kind(s_field(&it, &["kind"]));
                    let scan_path = s_field(&it, &["scan_path"]).trim().to_string();
                    let row_key = if !cid.is_empty() {
                        crate::api::fmt_pre("missing:", &(cid))
                    } else {
                        crate::api::fmt_pre("missing:", &(scan_path))
                    };
                    let row_key_cmp = row_key.clone();
                    let path_send = scan_path.clone();
                    let title_send = title_disp.clone();
                    let sec_map_send = sec_map.clone();
                    let has_path = !scan_path.is_empty();

                    let mut act_btns = vec![d::btn_busy_dis(
                        "btn xs primary",
                        "Scan Path in Plex",
                        "Scanning...",
                        Box::new(move || {
                            s.scanning_key.get().as_deref() == Some(row_key_cmp.as_str())
                        }),
                        Box::new(move || !has_path || s.scanning_key.get().is_some()),
                        Box::new(move || {
                            run_single_scan(
                                app,
                                s.scanning_key,
                                s.scan_callout,
                                row_key.clone(),
                                title_send.clone(),
                                None,
                                Some(path_send.clone()),
                                sec_map_send.clone(),
                            );
                        }),
                    )];
                    if !cid.is_empty() {
                        act_btns.push(lib_detail_btn(app, cid.clone()));
                        let ig_key = crate::api::fmt_pre("missing:", &cid);
                        let busy_k = ig_key.clone();
                        let busy_cmp = busy_k.clone();
                        act_btns.push(d::btn_busy_dis(
                            "btn xs ghost",
                            "Ignore",
                            "Saving...",
                            Box::new(move || {
                                s.row_action_key.get().as_deref() == Some(busy_cmp.as_str())
                            }),
                            Box::new(move || s.row_action_key.get().is_some()),
                            Box::new(move || {
                                run_drift_ignore_action(
                                    app,
                                    s.row_action_key,
                                    busy_k.clone(),
                                    ig_key.clone(),
                                    true,
                                    Some("Excluded from Plex drift audit".to_string()),
                                    "Hidden from drift audit".to_string(),
                                    None,
                                );
                            }),
                        ));
                    }

                    d::tr_cells(vec![
                        d::td_ex("", String::new(), vec![plex_title_cell(&it, title_disp)]),
                        d::td_ex(
                            "",
                            String::new(),
                            vec![d::badge_icon(k_tone, k_label, k_icon)],
                        ),
                        d::td_ex(
                            "",
                            String::new(),
                            vec![plex_path_cell(
                                app,
                                scan_path,
                                "mono trunc sensitive-text maxw-340",
                                &it,
                                false,
                            )],
                        ),
                        d::td_ex("", String::new(), vec![d::el("flex wrap g-6", act_btns)]),
                    ])
                })
                .collect();

            return crate::components::dom::el2(
                "stack g-8",
                d::div_t("field-hint", count_hint),
                d::table_wrap(
                    &["Title", "Type", "Disk Path", "Actions"],
                    "scroll-lg",
                    rows,
                ),
            );
        }

        if bucket == DriftBucket::Ignored {
            let rows: Vec<AnyView> = filtered
                .into_iter()
                .map(|it| {
                    let ig_key = s_field(&it, &["key"]).trim().to_string();
                    let title_disp = s_field(&it, &["title"]).trim().to_string();
                    let bkt_raw = s_field(&it, &["bucket"]).trim().to_string();
                    let note = s_field(&it, &["note"]).trim().to_string();
                    let created = short_iso_time(s_field(&it, &["created_at"]));
                    let bkt_lbl = humanize_title_words(&bkt_raw);
                    let busy_k = crate::api::fmt_pre("restore:", &ig_key);
                    let busy_cmp = busy_k.clone();
                    let mut note_kids = vec![d::div_t(
                        "field-hint sensitive-text",
                        if note.is_empty() {
                            "Manually ignored".to_string()
                        } else {
                            note
                        },
                    )];
                    if !created.is_empty() {
                        note_kids.push(d::span_t("field-hint mono", created));
                    }
                    d::tr_cells(vec![
                        d::td_ex("", String::new(), vec![plex_title_cell(&it, title_disp)]),
                        d::td_ex("", String::new(), vec![d::status_badge("info", bkt_lbl)]),
                        d::td_ex("", String::new(), vec![d::el("stack g-4 mw-0", note_kids)]),
                        d::td_ex(
                            "",
                            String::new(),
                            vec![d::btn_busy_dis(
                                "btn xs primary",
                                "Restore",
                                "Restoring...",
                                Box::new(move || {
                                    s.row_action_key.get().as_deref() == Some(busy_cmp.as_str())
                                }),
                                Box::new(move || s.row_action_key.get().is_some()),
                                Box::new(move || {
                                    run_drift_ignore_action(
                                        app,
                                        s.row_action_key,
                                        busy_k.clone(),
                                        ig_key.clone(),
                                        false,
                                        None,
                                        "Restored item to drift audit".to_string(),
                                        None,
                                    );
                                }),
                            )],
                        ),
                    ])
                })
                .collect();

            return crate::components::dom::el2(
                "stack g-8",
                d::div_t("field-hint", count_hint),
                d::table_wrap(
                    &["Title", "Bucket", "Reason / Note", "Actions"],
                    "scroll-lg",
                    rows,
                ),
            );
        }

        let status_snap = s.status.get();
        let rows: Vec<AnyView> = filtered
            .into_iter()
            .map(|it| {
                let rating_key = s_field(&it, &["rating_key"]).trim().to_string();
                let section_key = s_field(&it, &["section_key"]).trim().to_string();
                let sec_label = format_section_label(&section_key, &sec_map);
                let (t_tone, t_label, t_icon) = humanize_media_kind(s_field(&it, &["item_type"]));
                let title_raw = s_field(&it, &["title"]).trim().to_string();
                let title_disp = format_title_with_year(&it);
                let file_path = s_field(&it, &["file_path"]).trim().to_string();
                let catalog_path = s_field(&it, &["catalog_path"]).trim().to_string();
                let (c_tone, c_label) =
                    humanize_match_confidence(s_field(&it, &["match_confidence"]), bucket);
                let reason = s_field(&it, &["reason"]).trim().to_string();
                let cid = s_field(&it, &["catalog_item_id"]).trim().to_string();
                let cat_title = s_field(&it, &["catalog_title"]).trim().to_string();
                let cat_year = i_field(&it, &["catalog_year"]);
                let guids: Vec<String> = arr_field(&it, &["guids"])
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|g| g.trim().to_string())
                    .filter(|g| !g.is_empty())
                    .collect();
                let cat_ext_ids: Vec<String> = arr_field(&it, &["catalog_external_ids"])
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|g| g.trim().to_string())
                    .filter(|g| !g.is_empty())
                    .collect();
                let plex_url = plex_web_item_url(&status_snap, &rating_key);

                let row_key = crate::api::sbuf!(
                    "plex:",
                    bucket.json_key(),
                    ":",
                    rating_key,
                    ":",
                    section_key
                );
                let row_key_cmp = row_key.clone();
                let has_section = !section_key.is_empty();
                let sec_send = section_key;
                let dir_path = super::parent_dir_for_plex_scan(&file_path);
                let path_send = (!dir_path.is_empty()).then_some(dir_path);
                let title_send = title_disp.clone();
                let sec_map_send = sec_map.clone();

                let path_cell = if !file_path.is_empty() {
                    plex_path_cell(
                        app,
                        file_path,
                        "mono trunc sensitive-text maxw-300",
                        &it,
                        true,
                    )
                } else if !catalog_path.is_empty() {
                    let cp_title = catalog_path.clone();
                    crate::components::dom::el2(
                        "stack g-4 mw-0",
                        super::div_safe_title(
                            app,
                            "mono trunc sensitive-text maxw-300",
                            cp_title,
                            catalog_path,
                        ),
                        crate::components::dom::span_s("field-hint", "Monarr folder"),
                    )
                } else {
                    plex_path_cell(
                        app,
                        String::new(),
                        "mono trunc sensitive-text maxw-300",
                        &it,
                        true,
                    )
                };

                let mut reason_kids = vec![crate::components::dom::el1(
                    "",
                    d::status_badge(c_tone, c_label),
                )];
                if !reason.is_empty() {
                    reason_kids.push(d::div_t("field-hint sensitive-text", reason));
                }
                if !guids.is_empty() {
                    let pills: Vec<AnyView> = guids
                        .iter()
                        .take(2)
                        .map(|g| d::span_t("badge mono sensitive-text", g.clone()))
                        .collect();
                    reason_kids.push(d::el("plex-guid-row", pills));
                }
                if !cat_title.is_empty() {
                    let linked_lbl = if cat_year > 0 {
                        crate::api::sbuf!("Monarr: ", cat_title, " (", cat_year, ")")
                    } else {
                        crate::api::fmt_pre("Monarr: ", &cat_title)
                    };
                    reason_kids.push(d::div_t("plex-drift-meta sensitive-text", linked_lbl));
                }
                if !cat_ext_ids.is_empty() {
                    let pills: Vec<AnyView> = cat_ext_ids
                        .iter()
                        .take(3)
                        .map(|g| d::span_t("badge mono", g.clone()))
                        .collect();
                    reason_kids.push(d::el("plex-guid-row", pills));
                }

                let mut act_btns: Vec<AnyView> = Vec::new();
                match bucket {
                    DriftBucket::UnmatchedInPlex => {
                        let tgt_item = it.clone();
                        let rk_ok = !rating_key.is_empty();
                        act_btns.push(d::btn_dyn(
                            || "btn xs primary",
                            move || !rk_ok,
                            || "Resolve".to_string(),
                            move || {
                                if !app.can_review_change() {
                                    return;
                                }
                                let mut payload = tgt_item.clone();
                                if let Some(obj) = payload.as_object_mut() {
                                    obj.set_val(
                                        "_bucket",
                                        Value::String("unmatched_in_plex".into()),
                                    );
                                    obj.set_val("_tab", Value::String("match".into()));
                                }
                                s.resolve_target.set(Some(payload));
                            },
                        ));
                        if !cid.is_empty() {
                            let busy_k = crate::api::fmt_pre("confirm:", &rating_key);
                            let busy_cmp = busy_k.clone();
                            let rk_send = rating_key.clone();
                            let cid_send = cid.clone();
                            act_btns.push(d::btn_busy_dis(
                                "btn xs",
                                "Confirm Link",
                                "Linking...",
                                Box::new(move || {
                                    s.row_action_key.get().as_deref() == Some(busy_cmp.as_str())
                                }),
                                Box::new(move || s.row_action_key.get().is_some()),
                                Box::new(move || {
                                    run_drift_link_action(
                                        app,
                                        s.row_action_key,
                                        busy_k.clone(),
                                        rk_send.clone(),
                                        Some(cid_send.clone()),
                                        true,
                                        "Manual link confirmed and cleared from Unmatched"
                                            .to_string(),
                                        None,
                                    );
                                }),
                            ));
                            act_btns.push(lib_detail_btn(app, cid));
                        } else {
                            let busy_k = crate::api::fmt_pre("ignore:", &rating_key);
                            let busy_cmp = busy_k.clone();
                            let ig_key = crate::api::fmt_pre("plex:", &rating_key);
                            act_btns.push(d::btn_busy_dis(
                                "btn xs ghost",
                                "Ignore",
                                "Saving...",
                                Box::new(move || {
                                    s.row_action_key.get().as_deref() == Some(busy_cmp.as_str())
                                }),
                                Box::new(move || {
                                    rating_key.is_empty() || s.row_action_key.get().is_some()
                                }),
                                Box::new(move || {
                                    run_drift_ignore_action(
                                        app,
                                        s.row_action_key,
                                        busy_k.clone(),
                                        ig_key.clone(),
                                        true,
                                        Some("Ignored from Plex drift audit".to_string()),
                                        "Hidden from drift audit".to_string(),
                                        None,
                                    );
                                }),
                            ));
                            if let Some(href) = plex_url {
                                act_btns.push(d::ext_link("btn xs", href, "Open in Plex"));
                            }
                        }
                    }
                    DriftBucket::PlexOnly => {
                        let tgt_item = it.clone();
                        let rk_ok = !rating_key.is_empty();
                        act_btns.push(d::btn_dyn(
                            || "btn xs primary",
                            move || !rk_ok,
                            || "Link".to_string(),
                            move || {
                                if !app.can_review_change() {
                                    return;
                                }
                                let mut payload = tgt_item.clone();
                                if let Some(obj) = payload.as_object_mut() {
                                    obj.set_val("_bucket", Value::String("plex_only".into()));
                                    obj.set_val("_tab", Value::String("link".into()));
                                }
                                s.resolve_target.set(Some(payload));
                            },
                        ));
                        let q_add = title_raw;
                        act_btns.push(d::btn(
                            "btn xs",
                            "Add to Library",
                            Box::new(move || app.open_find_add(q_add.clone())),
                        ));
                        let busy_k = crate::api::fmt_pre("ignore:", &rating_key);
                        let busy_cmp = busy_k.clone();
                        let ig_key = crate::api::fmt_pre("plex:", &rating_key);
                        act_btns.push(d::btn_busy_dis(
                            "btn xs ghost",
                            "Ignore",
                            "Saving...",
                            Box::new(move || {
                                s.row_action_key.get().as_deref() == Some(busy_cmp.as_str())
                            }),
                            Box::new(move || !rk_ok || s.row_action_key.get().is_some()),
                            Box::new(move || {
                                run_drift_ignore_action(
                                    app,
                                    s.row_action_key,
                                    busy_k.clone(),
                                    ig_key.clone(),
                                    true,
                                    Some("Intentionally Plex-only".to_string()),
                                    "Hidden from drift audit".to_string(),
                                    None,
                                );
                            }),
                        ));
                    }
                    _ => {
                        act_btns.push(d::btn_busy_dis(
                            "btn xs",
                            "Scan Section",
                            "Scanning...",
                            Box::new(move || {
                                s.scanning_key.get().as_deref() == Some(row_key_cmp.as_str())
                            }),
                            Box::new(move || !has_section || s.scanning_key.get().is_some()),
                            Box::new(move || {
                                run_single_scan(
                                    app,
                                    s.scanning_key,
                                    s.scan_callout,
                                    row_key.clone(),
                                    title_send.clone(),
                                    Some(sec_send.clone()),
                                    path_send.clone(),
                                    sec_map_send.clone(),
                                );
                            }),
                        ));
                        if let Some(href) = plex_url {
                            act_btns.push(d::ext_link("btn xs", href, "Open in Plex"));
                        }
                        if !rating_key.is_empty() {
                            let busy_k = crate::api::fmt_pre("ignore:", &rating_key);
                            let busy_cmp = busy_k.clone();
                            let ig_key = crate::api::fmt_pre("plex:", &rating_key);
                            act_btns.push(d::btn_busy_dis(
                                "btn xs ghost",
                                "Ignore",
                                "Saving...",
                                Box::new(move || {
                                    s.row_action_key.get().as_deref() == Some(busy_cmp.as_str())
                                }),
                                Box::new(move || s.row_action_key.get().is_some()),
                                Box::new(move || {
                                    run_drift_ignore_action(
                                        app,
                                        s.row_action_key,
                                        busy_k.clone(),
                                        ig_key.clone(),
                                        true,
                                        Some("Ignored stale Plex entry".to_string()),
                                        "Hidden from drift audit".to_string(),
                                        None,
                                    );
                                }),
                            ));
                        }
                    }
                }

                d::tr_cells(vec![
                    d::td_ex("", String::new(), vec![plex_title_cell(&it, title_disp)]),
                    d::td_ex(
                        "",
                        String::new(),
                        vec![crate::components::dom::el2(
                            "flex wrap g-4",
                            d::badge_icon(t_tone, t_label, t_icon),
                            d::span_t("badge mono sensitive-text", sec_label),
                        )],
                    ),
                    d::td_ex("", String::new(), vec![path_cell]),
                    d::td_ex(
                        "",
                        String::new(),
                        vec![d::el("stack g-4 mw-0", reason_kids)],
                    ),
                    d::td_ex("", String::new(), vec![d::el("flex wrap g-6", act_btns)]),
                ])
            })
            .collect();

        crate::components::dom::el2(
            "stack g-8",
            d::div_t("field-hint", count_hint),
            d::table_wrap(
                &["Title", "Type", "File Path", "Match / Reason", "Actions"],
                "scroll-lg",
                rows,
            ),
        )
    }));

    d::el(
        "card",
        vec![
            head,
            bucket_chips,
            bucket_note,
            filter_bar,
            callout_view,
            table_view,
        ],
    )
}

fn render_drift_resolve_modal(app: AppState, s: PlexDriftState) -> AnyView {
    let tab = d::sig_str("match");
    let match_q = d::sig_str("");
    let match_yr = d::sig_str("");
    let match_loading = d::sig_bool(false);
    let match_err = d::sig_str("");
    let match_cands = d::sig_vals();
    let applying_guid = d::sig_opt_str();
    let refreshing_meta = d::sig_bool(false);
    let lib_items = d::sig_vals();
    let lib_loaded = d::sig_bool(false);
    let lib_loading = d::sig_bool(false);
    let lib_q = d::sig_str("");
    let accept_local = d::sig_bool(true);
    let ignore_note = d::sig_str("");
    let last_rk = d::sig_str("");

    let run_match_search = move |rk: String, q: String, yr_raw: String| {
        if rk.is_empty() {
            return;
        }
        match_loading.set(true);
        match_err.set(String::new());
        let mut qs = Vec::new();
        let qt = q.trim();
        if !qt.is_empty() {
            qs.push(crate::api::fmt_pre("title=", &url_encode(qt)));
        }
        if let Ok(y) = yr_raw.trim().parse::<u16>() {
            if y > 0 {
                qs.push(crate::api::fmt_pre("year=", &y));
            }
        }
        let ep = if qs.is_empty() {
            crate::api::fmt_wrap("/api/v1/plex/items/", &url_encode(&rk), "/matches")
        } else {
            crate::api::sbuf!(
                "/api/v1/plex/items/",
                url_encode(&rk),
                "/matches?",
                qs.join("&")
            )
        };
        spawn_req_res(
            "GET",
            ep,
            None,
            Box::new(move |res| {
                let _ = match_loading.try_set(false);
                match res {
                    Ok(v) => {
                        let _ = match_cands.try_set(arr_field(&v, &["candidates"]).to_vec());
                    }
                    Err(e) => {
                        let _ = match_cands.try_set(Vec::new());
                        let _ =
                            match_err.try_set(format_plex_mutation_err("Search Plex matches", &e));
                    }
                }
            }),
        );
    };

    ui_k::effect(Box::new(move || {
        if app.incognito.get() {
            return;
        }
        let Some(tgt) = s.resolve_target.get() else {
            return;
        };
        let rk = s_field(&tgt, &["rating_key"]).trim().to_string();
        if rk.is_empty() || last_rk.get_untracked() == rk {
            return;
        }
        last_rk.set(rk.clone());
        let init_tab = match s_field(&tgt, &["_tab"]) {
            "link" => "link",
            "ignore" => "ignore",
            _ => "match",
        };
        tab.set(init_tab.to_string());
        let cat_t = s_field(&tgt, &["catalog_title"]).trim();
        let q_init = if !cat_t.is_empty() {
            cat_t.to_string()
        } else {
            s_field(&tgt, &["title"]).trim().to_string()
        };
        let yr_num = {
            let cy = i_field(&tgt, &["catalog_year"]);
            if cy > 0 {
                cy
            } else {
                i_field(&tgt, &["year"])
            }
        };
        let yr_init = if yr_num > 0 {
            yr_num.to_string()
        } else {
            String::new()
        };
        match_q.set(q_init.clone());
        match_yr.set(yr_init.clone());
        match_err.set(String::new());
        match_cands.set(Vec::new());
        lib_q.set(q_init.clone());
        accept_local.set(true);
        ignore_note.set(String::new());

        if init_tab == "match" {
            run_match_search(rk, q_init, yr_init);
        }
    }));

    ui_k::effect(Box::new(move || {
        if app.incognito.get()
            || s.resolve_target.get().is_none()
            || tab.get() != "link"
            || lib_loaded.get_untracked()
            || lib_loading.get_untracked()
        {
            return;
        }
        lib_loading.set(true);
        spawn_req_res(
            "GET",
            "/api/v1/library".to_string(),
            None,
            Box::new(move |res| {
                let _ = lib_loading.try_set(false);
                let _ = lib_loaded.try_set(true);
                if let Ok(v) = res {
                    let _ = lib_items.try_set(arr_field(&v, &["items"]).to_vec());
                }
            }),
        );
    }));

    // Keep the draft signals alive while removing the dialog and its focus trap.
    d::show_if_boxed(
        Box::new(move || !app.incognito.get() && s.resolve_target.with(Option::is_some)),
        Box::new(move || {
            let Some(tgt) = s.resolve_target.get() else {
                return d::empty();
            };
            let rk = s_field(&tgt, &["rating_key"]).trim().to_string();
            let sec_key = s_field(&tgt, &["section_key"]).trim().to_string();
            let item_type = s_field(&tgt, &["item_type"]).trim().to_string();
            let title_disp = format_title_with_year(&tgt);
            let file_path = s_field(&tgt, &["file_path"]).trim().to_string();
            let cat_path = s_field(&tgt, &["catalog_path"]).trim().to_string();
            let cid = s_field(&tgt, &["catalog_item_id"]).trim().to_string();
            let cat_title = s_field(&tgt, &["catalog_title"]).trim().to_string();
            let cat_yr = i_field(&tgt, &["catalog_year"]);
            let guids: Vec<String> = arr_field(&tgt, &["guids"])
                .iter()
                .filter_map(Value::as_str)
                .map(|g| g.trim().to_string())
                .filter(|g| !g.is_empty())
                .collect();
            let (t_tone, t_label, t_icon) = humanize_media_kind(&item_type);
            let sec_map = section_title_map(&s.status.get());
            let sec_lbl = format_section_label(&sec_key, &sec_map);
            let plex_url = plex_web_item_url(&s.status.get(), &rk);

            let mut head_right = Vec::new();
            if let Some(href) = plex_url {
                head_right.push(d::ext_link("btn sm", href, "Open in Plex"));
            }
            head_right.push(d::btn_kids(
                "btn sm ghost",
                "Close".to_string(),
                "Close".to_string(),
                Box::new(move || {
                    last_rk.set(String::new());
                    s.resolve_target.set(None);
                }),
                vec![d::icon(IconKind::Close, 15)],
            ));

            let head = vec![
                crate::components::dom::el2("mw-0 stack g-4", crate::components::dom::el3("flex wrap g-8", d::h3_t("sensitive-text trunc", title_disp.clone()), d::badge_icon(t_tone, t_label, t_icon), d::span_t("badge mono sensitive-text", sec_lbl)), crate::components::dom::div_s("card-sub", "Fix metadata matching in Plex, link directly to Monarr, or ignore in drift audits.")),
                d::el("flex wrap g-6", head_right),
            ];

            let mut summary_kids = vec![d::el(
                "plex-guid-row",
                if guids.is_empty() {
                    vec![crate::components::dom::span_s("badge warn", "No Plex GUID")]
                } else {
                    guids
                        .iter()
                        .take(3)
                        .map(|g| d::span_t("badge mono sensitive-text", g.clone()))
                        .collect()
                },
            )];
            if !cid.is_empty() {
                let lbl = if !cat_title.is_empty() && cat_yr > 0 {
                    crate::api::sbuf!("Linked Monarr: ", cat_title, " (", cat_yr, ") [", cid, "]")
                } else if !cat_title.is_empty() {
                    crate::api::sbuf!("Linked Monarr: ", cat_title, " [", cid, "]")
                } else {
                    crate::api::fmt_pre("Linked Monarr: ", &cid)
                };
                summary_kids.push(d::div_t("plex-drift-meta sensitive-text", lbl));
            }
            let shown_path = if !file_path.is_empty() {
                file_path.clone()
            } else {
                cat_path
            };
            if !shown_path.is_empty() {
                summary_kids.push(d::div_t("field-hint mono trunc sensitive-text", shown_path));
            }

            let tabs_bar = crate::components::dom::el3(
                "segmented plex-resolve-tabs",
                d::tab_btn_dyn(
                    Box::new(move || tab.get() == "match"),
                    Box::new(|| "Fix Match in Plex".to_string()),
                    Box::new(move || tab.set("match".to_string())),
                ),
                d::tab_btn_dyn(
                    Box::new(move || tab.get() == "link"),
                    Box::new(|| "Link to Monarr".to_string()),
                    Box::new(move || tab.set("link".to_string())),
                ),
                d::tab_btn_dyn(
                    Box::new(move || tab.get() == "ignore"),
                    Box::new(|| "Ignore".to_string()),
                    Box::new(move || tab.set("ignore".to_string())),
                ),
            );

            let rk_for_tabs = rk.clone();
            let cid_for_tabs = cid.clone();
            let cat_t_for_tabs = cat_title;
            let itype_for_tabs = item_type;
            let tab_body = d::dyn_v_boxed(Box::new(move || match tab.get().as_str() {
                "link" => {
                    let mut kids = Vec::new();
                    if !cid_for_tabs.is_empty() {
                        let rk_c = rk_for_tabs.clone();
                        let rk_u = rk_for_tabs.clone();
                        let cid_c = cid_for_tabs.clone();
                        let lbl = if cat_t_for_tabs.is_empty() {
                            cid_for_tabs.clone()
                        } else {
                            cat_t_for_tabs.clone()
                        };
                        kids.push(d::el_role(
                            "ops-callout info",
                            "status",
                            String::new(),
                            false,
                            vec![
                                crate::components::dom::el2("mw-0 stack g-4", d::strong_cls(
                                            "sensitive-text",
                                            crate::api::fmt_pre("Currently linked to ", &lbl),
                                        ), crate::components::dom::div_s("field-hint", "Confirm to accept a local Plex agent for this link and clear it from Unmatched.")),
                                crate::components::dom::el2("flex wrap g-6", d::btn_busy_dis(
                                            "btn xs primary",
                                            "Confirm This Link",
                                            "Saving...",
                                            Box::new(move || {
                                                s.row_action_key.get().as_deref() == Some("modal-link")
                                            }),
                                            Box::new(move || s.row_action_key.get().is_some()),
                                            Box::new(move || {
                                                run_drift_link_action(
                                                    app,
                                                    s.row_action_key,
                                                    "modal-link".to_string(),
                                                    rk_c.clone(),
                                                    Some(cid_c.clone()),
                                                    true,
                                                    "Link confirmed".to_string(),
                                                    Some(Box::new(move || {
                                                        last_rk.set(String::new());
                                                        s.resolve_target.set(None);
                                                    })),
                                                );
                                            }),
                                        ), d::btn_busy_dis(
                                            "btn xs danger",
                                            "Unlink",
                                            "Unlinking...",
                                            Box::new(move || {
                                                s.row_action_key.get().as_deref() == Some("modal-unlink")
                                            }),
                                            Box::new(move || s.row_action_key.get().is_some()),
                                            Box::new(move || {
                                                run_drift_link_action(
                                                    app,
                                                    s.row_action_key,
                                                    "modal-unlink".to_string(),
                                                    rk_u.clone(),
                                                    None,
                                                    false,
                                                    "Manual link removed".to_string(),
                                                    Some(Box::new(move || {
                                                        last_rk.set(String::new());
                                                        s.resolve_target.set(None);
                                                    })),
                                                );
                                            }),
                                        )),
                            ],
                        ));
                    }
                    kids.push(d::input_sig(
                        "search",
                        "input-sm",
                        "Filter Monarr catalog by title...",
                        lib_q,
                    ));
                    kids.push(d::checkbox_row(
                        "check-row",
                        "Accept local Plex agent (clear from Unmatched)",
                        accept_local,
                    ));
                    let q_low = lib_q.get().trim().to_ascii_lowercase();
                    let matches: Vec<Value> = lib_items
                        .get()
                        .into_iter()
                        .filter(|it| {
                            plex_item_kind_compatible(&itype_for_tabs, s_field(it, &["kind"]))
                        })
                        .filter(|it| {
                            q_low.is_empty() || contains_ci(s_field(it, &["title"]), &q_low)
                        })
                        .take(30)
                        .collect();
                    if lib_loading.get() {
                        kids.push(crate::components::dom::div_s(
                            "field-hint",
                            "Loading Monarr catalog...",
                        ));
                    } else if matches.is_empty() {
                        kids.push(crate::components::dom::div_s(
                            "field-hint",
                            "No compatible catalog items match your search.",
                        ));
                    } else {
                        let cards: Vec<AnyView> = matches
                            .into_iter()
                            .map(|it| {
                                let m_cid = s_field(&it, &["id"]).to_string();
                                let m_title = format_title_with_year(&it);
                                let rk_l = rk_for_tabs.clone();
                                let busy_k = crate::api::fmt_pre("modal-link:", &m_cid);
                                let busy_cmp = busy_k.clone();
                                crate::components::dom::el2(
                                    "plex-match-card",
                                    crate::components::dom::el2(
                                        "mw-0 stack g-4",
                                        d::span_t("fw-600 sensitive-text trunc", m_title),
                                        d::span_t("field-hint mono", m_cid.clone()),
                                    ),
                                    d::btn_busy_dis(
                                        "btn xs primary",
                                        "Link",
                                        "Linking...",
                                        Box::new(move || {
                                            s.row_action_key.get().as_deref()
                                                == Some(busy_cmp.as_str())
                                        }),
                                        Box::new(move || s.row_action_key.get().is_some()),
                                        Box::new(move || {
                                            run_drift_link_action(
                                                app,
                                                s.row_action_key,
                                                busy_k.clone(),
                                                rk_l.clone(),
                                                Some(m_cid.clone()),
                                                accept_local.get_untracked(),
                                                "Linked Plex item to Monarr catalog".to_string(),
                                                Some(Box::new(move || {
                                                    last_rk.set(String::new());
                                                    s.resolve_target.set(None);
                                                })),
                                            );
                                        }),
                                    ),
                                )
                            })
                            .collect();
                        kids.push(d::el("plex-match-list", cards));
                    }
                    d::el("stack g-10", kids)
                }
                "ignore" => {
                    let ig_key = crate::api::fmt_pre("plex:", &rk_for_tabs);
                    let presets: Vec<AnyView> = [
                        "DVR / Non-library folder",
                        "Home video / No TVDB entry",
                        "Intentionally Plex-only",
                    ]
                    .into_iter()
                    .map(|p| d::btn("chip", p, Box::new(move || ignore_note.set(p.to_string()))))
                    .collect();
                    crate::components::dom::el4("stack g-10", crate::components::dom::div_s("field-hint", "Ignore hides this item from active drift audits until you restore it from the Ignored tab."), d::el("chip-bar", presets), d::input_sig(
                                "text",
                                "",
                                "Optional note explaining why this item is ignored...",
                                ignore_note,
                            ), crate::components::dom::el1("flex wrap g-6", d::btn_busy_dis(
                                    "btn sm primary",
                                    "Ignore in Audit",
                                    "Saving...",
                                    Box::new(move || {
                                        s.row_action_key.get().as_deref() == Some("modal-ignore")
                                    }),
                                    Box::new(move || s.row_action_key.get().is_some()),
                                    Box::new(move || {
                                        run_drift_ignore_action(
                                            app,
                                            s.row_action_key,
                                            "modal-ignore".to_string(),
                                            ig_key.clone(),
                                            true,
                                            Some(ignore_note.get_untracked()),
                                            "Ignored in drift audit".to_string(),
                                            Some(Box::new(move || {
                                                last_rk.set(String::new());
                                                s.resolve_target.set(None);
                                            })),
                                        );
                                    }),
                                )))
                }
                _ => {
                    let rk_s = rk_for_tabs.clone();
                    let search_bar = crate::components::dom::el3(
                        "ops-filter-bar",
                        d::input_sig("text", "input-sm", "Title to search in Plex...", match_q),
                        d::input_sig("text", "input-sm plex-year-inp", "Year", match_yr),
                        d::btn_busy_dis(
                            "btn sm primary",
                            "Search Plex",
                            "Searching...",
                            Box::new(move || match_loading.get()),
                            Box::new(move || match_loading.get()),
                            Box::new(move || {
                                run_match_search(
                                    rk_s.clone(),
                                    match_q.get_untracked(),
                                    match_yr.get_untracked(),
                                );
                            }),
                        ),
                    );
                    let mut kids = vec![search_bar];
                    let err_txt = match_err.get();
                    if !err_txt.is_empty() {
                        kids.push(d::el_role(
                            "banner danger",
                            "alert",
                            String::new(),
                            false,
                            vec![d::span_t("sensitive-text", err_txt)],
                        ));
                    }
                    let cands = match_cands.get();
                    if match_loading.get() {
                        kids.push(crate::components::dom::div_s(
                            "field-hint",
                            "Searching Plex metadata agents...",
                        ));
                    } else if cands.is_empty() {
                        kids.push(crate::components::dom::div_s("field-hint", "No Plex match candidates returned yet. Adjust the title/year and click Search Plex, or switch to Link to Monarr / Ignore."));
                    } else {
                        let cards: Vec<AnyView> = cands
                            .into_iter()
                            .map(|c| {
                                let c_guid = s_field(&c, &["guid"]).to_string();
                                let c_name = s_field(&c, &["name"]).to_string();
                                let c_yr = i_field(&c, &["year"]);
                                let c_score = c.get("score").and_then(Value::as_i64);
                                let c_sum = s_field(&c, &["summary"]).to_string();
                                let disp = if c_yr > 0 {
                                    crate::api::sbuf!(c_name, " (", c_yr, ")")
                                } else {
                                    c_name.clone()
                                };
                                let mut top = vec![d::span_t("fw-600 sensitive-text", disp)];
                                if let Some(sc) = c_score {
                                    top.push(d::status_badge(
                                        if sc >= 90 { "ok" } else { "info" },
                                        crate::api::fmt_suf(&sc, "%"),
                                    ));
                                }
                                let mut left = vec![
                                    d::el("flex wrap g-6", top),
                                    d::span_t("field-hint mono trunc sensitive-text", c_guid.clone()),
                                ];
                                if !c_sum.is_empty() {
                                    left.push(d::div_t("field-hint trunc sensitive-text", c_sum));
                                }
                                let rk_a = rk_for_tabs.clone();
                                let guid_cmp = c_guid.clone();
                                let guid_send = c_guid;
                                let name_send = c_name;
                                crate::components::dom::el2("plex-match-card", d::el("mw-0 stack g-4", left), d::btn_busy_dis(
                                            "btn xs primary",
                                            "Apply Match",
                                            "Applying...",
                                            Box::new(move || {
                                                applying_guid.get().as_deref()
                                                    == Some(guid_cmp.as_str())
                                            }),
                                            Box::new(move || applying_guid.get().is_some()),
                                            Box::new(move || {
                                                if !app.can_review_change() || applying_guid.get_untracked().is_some() {
                                                    return;
                                                }
                                                let g = guid_send.clone();
                                                let n = name_send.clone();
                                                let y = (c_yr > 0).then_some(c_yr as u16);
                                                applying_guid.set(Some(g.clone()));
                                                spawn_req_res(
                                                    "POST",
                                                    crate::api::fmt_wrap(
                                                        "/api/v1/plex/items/",
                                                        &url_encode(&rk_a),
                                                        "/match",
                                                    ),
                                                    Some(json!({
                                                        "guid": g,
                                                        "name": n,
                                                        "year": y,
                                                    })),
                                                    Box::new(move |res| {
                                                        let _ = applying_guid.try_set(None);
                                                        match res {
                                                            Ok(_) => {
                                                                app.toast(
                                                                    "ok",
                                                                    "Applied Plex match and queued refresh",
                                                                );
                                                                let _ = last_rk.try_set(String::new());
                                                                let _ = s.resolve_target.try_set(None);
                                                                app.trigger_refresh();
                                                            }
                                                            Err(e) => app.toast(
                                                                "danger",
                                                                format_plex_mutation_err(
                                                                    "Apply match",
                                                                    &e,
                                                                ),
                                                            ),
                                                        }
                                                    }),
                                                );
                                            }),
                                        ))
                            })
                            .collect();
                        kids.push(d::el("plex-match-list", cards));
                    }
                    d::el("stack g-10", kids)
                }
            }));

            let rk_ref = rk;
            let rk_ref_dis = rk_ref.clone();
            let sec_ref = sec_key;
            let fp_ref = file_path;
            let sec_map_ref = section_title_map(&s.status.get());
            let foot = vec![
                d::btn_busy_dis(
                    "btn sm",
                    "Refresh Metadata",
                    "Refreshing...",
                    Box::new(move || refreshing_meta.get()),
                    Box::new(move || refreshing_meta.get() || rk_ref_dis.is_empty()),
                    Box::new(move || {
                        if !app.can_review_change() || refreshing_meta.get_untracked() {
                            return;
                        }
                        refreshing_meta.set(true);
                        spawn_req_res(
                            "POST",
                            crate::api::fmt_wrap(
                                "/api/v1/plex/items/",
                                &url_encode(&rk_ref),
                                "/refresh",
                            ),
                            Some(json!({})),
                            Box::new(move |res| {
                                let _ = refreshing_meta.try_set(false);
                                match res {
                                    Ok(_) => {
                                        app.toast("ok", "Plex metadata refresh triggered");
                                        app.trigger_refresh();
                                    }
                                    Err(e) => app.toast(
                                        "danger",
                                        format_plex_mutation_err("Refresh metadata", &e),
                                    ),
                                }
                            }),
                        );
                    }),
                ),
                d::btn(
                    "btn sm",
                    "Scan Section",
                    Box::new(move || {
                        let dir = super::parent_dir_for_plex_scan(&fp_ref);
                        let path_opt = (!dir.is_empty()).then_some(dir);
                        run_single_scan(
                            app,
                            s.scanning_key,
                            s.scan_callout,
                            crate::api::fmt_pre("modal-scan:", &sec_ref),
                            title_disp.clone(),
                            (!sec_ref.is_empty()).then(|| sec_ref.clone()),
                            path_opt,
                            sec_map_ref.clone(),
                        );
                    }),
                ),
                d::btn(
                    "btn sm ghost",
                    "Close",
                    Box::new(move || {
                        last_rk.set(String::new());
                        s.resolve_target.set(None);
                    }),
                ),
            ];

            ui_k::modal_shell(
                "backdrop confirm-layer",
                "modal-card wide",
                "Resolve Plex Drift Item".to_string(),
                Box::new(move || {
                    last_rk.set(String::new());
                    s.resolve_target.set(None);
                }),
                head,
                vec![d::el("subbox stack g-6", summary_kids), tabs_bar, tab_body],
                Some(foot),
            )
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defer_policy_enabled_prefers_sessions_and_falls_back_to_status() {
        assert_eq!(defer_policy_enabled(&Value::Null, &Value::Null), None);
        assert_eq!(
            defer_policy_enabled(
                &Value::Null,
                &json!({ "defer_maintenance_during_streams": true }),
            ),
            Some(true)
        );
        assert_eq!(
            defer_policy_enabled(
                &json!({ "defer_maintenance_during_streams": false }),
                &json!({ "defer_maintenance_during_streams": true }),
            ),
            Some(false)
        );
        assert_eq!(
            defer_policy_enabled(
                &json!({ "defer_maintenance_during_streams": true }),
                &json!({ "defer_maintenance_during_streams": false }),
            ),
            Some(true)
        );
    }

    #[test]
    fn format_defer_callout_hint_handles_singular_plural_and_safety_copy() {
        let single = format_defer_callout_hint(1, 0);
        assert!(single.contains("(1 active stream, 0 transcoding)"));
        assert!(single.contains("resume automatically"));
        assert!(single.contains("cleanup and retention always wait"));

        let multi = format_defer_callout_hint(2, 1);
        assert!(multi.contains("(2 active streams, 1 transcoding)"));
        assert!(multi.contains("resume automatically"));
        assert!(multi.contains("cleanup and retention always wait"));
    }
}
