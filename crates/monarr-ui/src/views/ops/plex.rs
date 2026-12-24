use crate::api::{
    api_post, arr_field, b_field, cap_first_ascii, f_field, fmt_fixed0, i_field, s_field,
    short_iso_time, spawn_req_cb, spawn_req_res, url_encode, ApiError,
};
use crate::components::dom::{self as d, IconKind};
use crate::components::verification;
use crate::json_lite::{json, Value};
use crate::state::{AppState, DetailTarget, Route, SettingsTab};
use leptos::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use wasm_bindgen_futures::spawn_local;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DriftBucket {
    MissingInPlex,
    UnmatchedInPlex,
    PlexOnly,
    StaleInPlex,
}

impl DriftBucket {
    const ALL: [Self; 4] = [
        Self::MissingInPlex,
        Self::UnmatchedInPlex,
        Self::PlexOnly,
        Self::StaleInPlex,
    ];

    fn json_key(self) -> &'static str {
        match self {
            Self::MissingInPlex => "missing_in_plex",
            Self::UnmatchedInPlex => "unmatched_in_plex",
            Self::PlexOnly => "plex_only",
            Self::StaleInPlex => "stale_in_plex",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::MissingInPlex => "Missing in Plex",
            Self::UnmatchedInPlex => "Unmatched in Plex",
            Self::PlexOnly => "Plex Only",
            Self::StaleInPlex => "Stale in Plex",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::MissingInPlex => {
                "Files exist on disk / in Monarr, but Plex hasn't indexed them yet. Scan the path in Plex to add them."
            }
            Self::UnmatchedInPlex => {
                "Plex sees these items, but couldn't match them to a Monarr catalog entry (check TVDB/TMDB matching or filenames in Plex)."
            }
            Self::PlexOnly => "Present in Plex libraries, not tracked in Monarr's catalog.",
            Self::StaleInPlex => {
                "Plex points to file paths that no longer exist on disk. Scan the section or empty Plex trash."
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
            d::span_t("", "Connection Settings".to_string()),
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
        d::span_t("field-hint", "—".to_string())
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
        crate::api::fmt_suf(&(action), " blocked: runtime mutations are locked in Shadow Read-Only mode. Unlock mutations in Settings → Transition Studio or use Dry-Run preview.")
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
        "path" => ("info", "Path Match".to_string()),
        "fuzzy" => ("warn", "Fuzzy Match".to_string()),
        "" => match bucket {
            DriftBucket::PlexOnly => ("info", "Untracked".to_string()),
            _ => ("danger", "Unmatched".to_string()),
        },
        other => ("info", humanize_title_words(other)),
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
    if scanning_key.get_untracked().is_some() {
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
    testing: RwSignal<bool>,
    saving: RwSignal<bool>,
    pin_creating: RwSignal<bool>,
    pin_checking: RwSignal<bool>,
    test_result: RwSignal<Option<Value>>,
    pin_info: RwSignal<Option<Value>>,
    pin_check_out: RwSignal<Option<Value>>,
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
}

pub fn plex_workspace() -> AnyView {
    let app = expect_context::<AppState>();

    let status = d::sig_null();
    let status_err = RwSignal::new(Option::<String>::None);
    let sessions_val = d::sig_null();
    let sessions_err = RwSignal::new(Option::<String>::None);
    let drift = d::sig_null();
    let drift_err = RwSignal::new(Option::<String>::None);
    let drift_bucket = RwSignal::new(DriftBucket::MissingInPlex);
    let drift_search = d::sig_str("");

    let plex_url = d::sig_str("");
    let plex_tok = d::sig_str("");
    let settings_override = RwSignal::new(Option::<bool>::None);

    let syncing = d::sig_bool(false);
    let testing = d::sig_bool(false);
    let saving = d::sig_bool(false);
    let pin_creating = d::sig_bool(false);
    let pin_checking = d::sig_bool(false);
    let dry_run_scanning = d::sig_bool(false);
    let scan_progress = RwSignal::new(Option::<(usize, usize)>::None);
    let scan_cancel = d::sig_bool(false);
    let scanning_key = RwSignal::new(Option::<String>::None);

    let test_result = RwSignal::new(Option::<Value>::None);
    let pin_info = RwSignal::new(Option::<Value>::None);
    let pin_check_out = RwSignal::new(Option::<Value>::None);
    let scan_callout = RwSignal::new(Option::<ScanCallout>::None);
    let fetch_seq = RwSignal::new(0u64);

    let is_panel_open = Signal::derive(move || {
        if let Some(forced) = settings_override.get() {
            return forced;
        }
        if !app.module_active("plex") {
            return false;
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
                            && plex_url.try_get_untracked().is_some_and(|s| s.is_empty())
                        {
                            let _ = plex_url.try_set(u);
                        }
                        let _ = status_err.try_set(None);
                        let _ = status.try_set(v);
                    }
                    Err(e) => {
                        let _ = status_err.try_set(Some(e.to_string()));
                    }
                }
            }),
        );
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
    }));

    let disabled_banner = d::show_if_boxed(
        Box::new(move || !app.module_active("plex")),
        Box::new(move || {
            d::el_role(
                "banner info",
                "status",
                String::new(),
                false,
                vec![
                    d::span_t(
                        "",
                        "Plex module is disabled. Enable [modules] plex in Settings → Setup & Modules to sync libraries, audit drift, and monitor playback sessions.".to_string(),
                    ),
                    d::btn(
                        "btn sm primary",
                        "Open Setup & Modules",
                        Box::new(move || app.navigate(Route::Settings(SettingsTab::Setup))),
                    ),
                ],
            )
        }),
    );

    let header_status = d::dyn_v_boxed(Box::new(move || {
        if !app.module_active("plex") {
            return d::status_badge("info", "Disabled".to_string());
        }
        let st = status.get();
        if st.is_null() {
            if let Some(err) = status_err.get() {
                return d::el(
                    "flex wrap mw-0 g-8",
                    vec![
                        d::status_badge("warn", "Check Config".to_string()),
                        d::span_t("field-hint sensitive-text", err),
                    ],
                );
            }
            return d::status_badge("info", "Checking...".to_string());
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
            ("danger", "Check Config".to_string())
        } else {
            ("warn", "Check Config".to_string())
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
        d::el(
            "flex wrap mw-0 g-8-10",
            vec![
                d::status_badge(tone, badge_lbl),
                d::el("flex wrap mw-0 g-6", meta),
            ],
        )
    }));

    let header_bar = d::el(
        "toolbar ops-header-bar",
        vec![
            d::el("flex wrap mw-0 g-10", vec![header_status]),
            d::el(
                "ops-action-bar",
                vec![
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
                ],
            ),
        ],
    );

    let conn_state = PlexConnState {
        status,
        is_panel_open,
        settings_override,
        plex_url,
        plex_tok,
        testing,
        saving,
        pin_creating,
        pin_checking,
        test_result,
        pin_info,
        pin_check_out,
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
            header_bar,
            render_connection_panel(app, conn_state),
            render_kpi_strip(app, status, drift),
            render_sessions_card(app, sessions_val, sessions_err),
            render_drift_workbench(app, drift_state),
            raw_json,
        ],
    )
}

fn render_connection_panel(app: AppState, s: PlexConnState) -> AnyView {
    d::show_if_boxed(
        Box::new(move || s.is_panel_open.get()),
        Box::new(move || {
            let head = d::el(
                "card-head",
                vec![
                    d::el("mw-0",
                        vec![
                            d::div_t("card-title", "Plex Server Connection".to_string()),
                            d::div_t(
                                "card-sub",
                                "Configure your Plex server URL and X-Plex-Token (sealed in Vault) or link via Plex.tv PIN.".to_string(),
                            ),
                        ],
                    ),
                    d::btn(
                        "btn xs ghost",
                        "Collapse",
                        Box::new(move || {
                            s.plex_tok.set(String::new());
                            s.settings_override.set(Some(false));
                        }),
                    ),
                ],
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
                    vec![d::el(
                        "mw-0 f-240",
                        vec![
                            d::strong_t(title.to_string()),
                            d::div_t("field-hint sensitive-text", last_err),
                        ],
                    )],
                )
            }));

            let fields = d::el(
                "two-col",
                vec![
                    d::el(
                        "sensitive-text",
                        vec![plex_field(
                            "plex-server-url",
                            "Plex Server URL",
                            "url",
                            "http://192.168.1.50:32400",
                            s.plex_url,
                        )],
                    ),
                    plex_field(
                        "plex-server-token",
                        "X-Plex-Token (Vault)",
                        "password",
                        "X-Plex-Token (leave blank to keep Vault secret)",
                        s.plex_tok,
                    ),
                ],
            );

            let actions = d::el(
                "flex wrap",
                vec![
                    d::btn_busy_dis(
                        "btn sm",
                        "Test Connection",
                        "Testing...",
                        Box::new(move || s.testing.get()),
                        Box::new(move || !app.module_active("plex") || s.testing.get()),
                        Box::new(move || {
                            let u = s.plex_url.get_untracked().trim().to_string();
                            let t = s.plex_tok.get_untracked();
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
                                            let lat = id
                                                .map(|x| i_field(x, &["latency_ms"]))
                                                .unwrap_or(0);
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
                        "Save",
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
                            s.saving.set(true);
                            spawn_req_res(
                                "PATCH",
                                "/api/v1/config".to_string(),
                                Some(json!({ "plex": { "url": u, "enabled": true } })),
                                Box::new(move |res| match res {
                                    Ok(_) => {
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
                                                            let _ =
                                                                s.plex_tok.try_set(String::new());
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
                    d::btn_busy_dis(
                        "btn sm",
                        "Sign in with Plex PIN",
                        "Creating PIN...",
                        Box::new(move || s.pin_creating.get()),
                        Box::new(move || !app.module_active("plex") || s.pin_creating.get()),
                        Box::new(move || {
                            s.pin_check_out.set(None);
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
                    ),
                ],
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
                    d::strong_t("Plex PIN Authorization".to_string()),
                    d::span_t("badge mono", code),
                ];
                if !expires.is_empty() {
                    head_row.push(d::span_t(
                        "field-hint",
                        crate::api::fmt_pre("Expires ", &(expires)),
                    ));
                }
                let mut bar_btns = Vec::new();
                if let Some(href) = auth_url {
                    bar_btns.push(d::ext_link("btn xs primary", href, "Open plex.tv/link"));
                }
                bar_btns.push(d::btn_busy_dis(
                    "btn xs",
                    "Check PIN & Apply",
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
                bar_btns.push(d::btn(
                    "btn xs ghost",
                    "Dismiss",
                    Box::new(move || s.pin_info.set(None)),
                ));

                d::el_role(
                    "ops-callout info",
                    "status",
                    String::new(),
                    false,
                    vec![
                        d::el(
                            "stack g-6 f-260 mw-0",
                            vec![
                                d::el("flex wrap g-8", head_row),
                                d::div_t(
                                    "field-hint",
                                    "Authorize the PIN on plex.tv/link, then click Check PIN & Apply to seal the token into Vault.".to_string(),
                                ),
                            ],
                        ),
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
                let mut left = vec![d::strong_t("Plex Account Linked".to_string())];
                if !applied_url.is_empty() {
                    left.push(d::el(
                        "field-hint",
                        vec![
                            d::text("Active server URL: "),
                            d::span_t("sensitive-text mono", applied_url),
                        ],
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
                    let mut p_rows = vec![d::div_t(
                        "field-hint",
                        "Sample path mapping check:".to_string(),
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
                        p_rows.push(d::el(
                            "row fs-12 g-8",
                            vec![
                                d::span_t(
                                    "mono trunc sensitive-text f-200",
                                    crate::api::sbuf!(src, " → ", dst),
                                ),
                                d::status_badge(if ok_map { "ok" } else { "warn" }, lbl),
                            ],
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
                d::el(
                    "stack g-6",
                    vec![
                        d::div_t("field-label", "Synced Library Sections".to_string()),
                        d::el("flex wrap g-6", pills),
                    ],
                )
            }));

            d::el(
                "card",
                vec![
                    head,
                    err_alert,
                    fields,
                    actions,
                    pin_callout,
                    pin_linked,
                    test_callout,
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

                d::el(
                    "kpi-grid",
                    vec![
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
                    ],
                )
            }))
        }),
    )
}

fn render_sessions_card(
    app: AppState,
    sessions_val: RwSignal<Value>,
    sessions_err: RwSignal<Option<String>>,
) -> AnyView {
    d::el(
        "card",
        vec![d::dyn_v_boxed(Box::new(move || {
            let sv = sessions_val.get();
            let err_opt = sessions_err.get();
            let list = arr_field(&sv, &["sessions", "items"]).to_vec();
            let transcode_count = i_field(&sv, &["transcode_count"]).max(0) as usize;
            let defer_msg = s_field(&sv, &["defer_maintenance"]).trim().to_string();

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
            if !list.is_empty() && !defer_msg.is_empty() {
                head_kids.push(d::badge_icon(
                    "warn",
                    "Maintenance Deferred".to_string(),
                    IconKind::Pause,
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
            if !list.is_empty() && !defer_msg.is_empty() {
                card_kids.push(d::el_role(
                    "ops-callout warn",
                    "status",
                    String::new(),
                    false,
                    vec![d::el(
                        "mw-0 f-240",
                        vec![
                            d::strong_t("Maintenance Deferred During Active Playback".to_string()),
                            d::div_t("field-hint", defer_msg),
                        ],
                    )],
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
                            meta.push(d::span_t("", "·".to_string()));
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

                        d::el(
                            "subbox stack g-8 mw-0",
                            vec![
                                d::el(
                                    "row ai-start",
                                    vec![
                                        d::el(
                                            "mw-0 f-160 fw-600",
                                            vec![d::span_t("sensitive-text trunc", display_title)],
                                        ),
                                        d::badge_icon(st_tone, st_label, st_icon),
                                    ],
                                ),
                                d::el("flex wrap field-hint g-6", meta),
                                d::el("row", bot_kids),
                            ],
                        )
                    })
                    .collect();
                card_kids.push(d::el("auto-grid", cards));
            }

            card_kids.into_any()
        }))],
    )
}

fn render_drift_workbench(app: AppState, s: PlexDriftState) -> AnyView {
    let head = d::el(
        "card-head",
        vec![
            d::el("mw-0",
                vec![
                    d::div_t(
                        "card-title",
                        "3-Way Library Drift Audit (Disk ↔ Monarr ↔ Plex)".to_string(),
                    ),
                    d::div_t(
                        "card-sub",
                        "Compare files on disk, Monarr's catalog, and Plex libraries to resolve missing, unmatched, or stale entries.".to_string(),
                    ),
                ],
            ),
            d::dyn_v_boxed(Box::new(move || {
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
            })),
        ],
    );

    let bucket_chips = d::el(
        "chip-bar",
        vec![d::dyn_v_boxed(Box::new(move || {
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
        }))],
    );

    let bucket_note = d::el_role(
        "ops-callout info",
        "note",
        String::new(),
        false,
        vec![d::dyn_v_boxed(Box::new(move || {
            let b = s.drift_bucket.get();
            d::el(
                "mw-0 f-240",
                vec![
                    d::strong_t(b.label().to_string()),
                    d::div_t("field-hint", b.description().to_string()),
                ],
            )
        }))],
    );

    let filter_bar = d::el(
        "ops-filter-bar",
        vec![
            d::el(
                "flex wrap f-240 mw-0 g-6",
                vec![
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
                ],
            ),
            d::el(
                "ops-action-bar",
                vec![d::dyn_v_boxed(Box::new(move || {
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
                                    format!("Scanning {done} / {total}...")
                                } else if s.dry_run_scanning.get() {
                                    "Previewing...".to_string()
                                } else {
                                    "Scan All Missing (Dry-Run)".to_string()
                                }
                            },
                            move || {
                                if s.dry_run_scanning.get_untracked() {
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

                    buttons.push(d::btn_busy_dis(
                        "btn sm",
                        "Re-Sync Plex Index",
                        "Syncing...",
                        Box::new(move || s.syncing.get()),
                        Box::new(move || !app.module_active("plex") || s.syncing.get()),
                        Box::new(move || run_plex_sync_action(app, s.syncing)),
                    ));

                    buttons.into_any()
                }))],
            ),
        ],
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
                        d::el("fw-600", vec![d::span_t("sensitive-text trunc", ln.label)]),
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
                    d::el(
                        "subbox row p-6-10 g-8 fs-12",
                        vec![
                            d::el("mw-0 f-220", ln_left),
                            d::span_t(
                                if has_err {
                                    "badge warn sensitive-text"
                                } else {
                                    "badge ok sensitive-text"
                                },
                                ln.section_key,
                            ),
                        ],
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
                move || format!("Apply Preview ({apply_cnt})"),
                move || {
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
                            format!("Live Plex scan: {ok_c} of {n} sent, {err_c} error(s)"),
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
            return d::el(
                "stack g-8",
                vec![
                    d::div_t("field-hint", count_hint),
                    empty_state_dyn(empty_title, empty_detail),
                ],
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
                        act_btns.push(lib_detail_btn(app, cid));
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

            return d::el(
                "stack g-8",
                vec![
                    d::div_t("field-hint", count_hint),
                    d::table_wrap(
                        &["Title", "Type", "Disk Path", "Actions"],
                        "scroll-lg",
                        rows,
                    ),
                ],
            );
        }

        let rows: Vec<AnyView> = filtered
            .into_iter()
            .map(|it| {
                let rating_key = s_field(&it, &["rating_key"]).trim().to_string();
                let section_key = s_field(&it, &["section_key"]).trim().to_string();
                let sec_label = format_section_label(&section_key, &sec_map);
                let (t_tone, t_label, t_icon) = humanize_media_kind(s_field(&it, &["item_type"]));
                let title_disp = format_title_with_year(&it);
                let file_path = s_field(&it, &["file_path"]).trim().to_string();
                let (c_tone, c_label) =
                    humanize_match_confidence(s_field(&it, &["match_confidence"]), bucket);
                let reason = s_field(&it, &["reason"]).trim().to_string();
                let cid = s_field(&it, &["catalog_item_id"]).trim().to_string();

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

                let mut reason_kids = vec![d::el("", vec![d::status_badge(c_tone, c_label)])];
                if !reason.is_empty() {
                    reason_kids.push(d::div_t("field-hint sensitive-text", reason));
                }

                let mut act_btns = vec![d::btn_busy_dis(
                    "btn xs",
                    "Scan Section",
                    "Scanning...",
                    Box::new(move || s.scanning_key.get().as_deref() == Some(row_key_cmp.as_str())),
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
                )];
                if !cid.is_empty() {
                    act_btns.push(lib_detail_btn(app, cid));
                }

                d::tr_cells(vec![
                    d::td_ex("", String::new(), vec![plex_title_cell(&it, title_disp)]),
                    d::td_ex(
                        "",
                        String::new(),
                        vec![d::el(
                            "flex wrap g-4",
                            vec![
                                d::badge_icon(t_tone, t_label, t_icon),
                                d::span_t("badge mono sensitive-text", sec_label),
                            ],
                        )],
                    ),
                    d::td_ex(
                        "",
                        String::new(),
                        vec![plex_path_cell(
                            app,
                            file_path,
                            "mono trunc sensitive-text maxw-300",
                            &it,
                            true,
                        )],
                    ),
                    d::td_ex(
                        "",
                        String::new(),
                        vec![d::el("stack g-4 mw-0", reason_kids)],
                    ),
                    d::td_ex("", String::new(), vec![d::el("flex wrap g-6", act_btns)]),
                ])
            })
            .collect();

        d::el(
            "stack g-8",
            vec![
                d::div_t("field-hint", count_hint),
                d::table_wrap(
                    &["Title", "Type", "File Path", "Match / Reason", "Actions"],
                    "scroll-lg",
                    rows,
                ),
            ],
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
