use crate::api::{
    api_get, api_patch, api_post, arr_field, b_field, f_field, i_field, s_field, short_iso_time,
    url_encode, ApiError,
};
use crate::components::icons::{Icon, IconKind};
use crate::components::primitives::{
    EmptyState, KpiCard, RawJsonDetails, SensitiveText, StatusBadge,
};
use crate::state::{AppState, DetailTarget, Route, SettingsTab};
use leptos::prelude::*;
use serde_json::{json, Value};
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
        format!(
            "{action} blocked: runtime mutations are locked in Shadow Read-Only mode. Unlock mutations in Settings → Transition Studio or use Dry-Run preview."
        )
    } else {
        format!("{action} failed: {err}")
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
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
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
        format!("{base} ({year})")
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
        Some(title) if !title.is_empty() => format!("{title} (#{key})"),
        _ => format!("Section #{key}"),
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

async fn run_plex_sync_action(app: AppState, syncing: RwSignal<bool>) {
    if syncing.get_untracked() {
        return;
    }
    syncing.set(true);
    match api_post("/api/v1/plex/sync", json!({})).await {
        Ok(rep) => {
            let items = i_field(&rep, &["items_synced"]);
            let secs = i_field(&rep, &["sections_synced"]);
            let msg = if items > 0 || secs > 0 {
                format!("Plex index synced: {items} item(s) across {secs} section(s)")
            } else {
                "Plex library index synced".to_string()
            };
            app.toast("ok", msg);
            app.trigger_refresh();
        }
        Err(e) => {
            app.toast("danger", format_plex_mutation_err("Plex sync", &e));
        }
    }
    let _ = syncing.try_set(false);
}

#[allow(clippy::too_many_arguments)]
async fn run_single_scan(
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
    let mut payload = serde_json::Map::new();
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

    match api_post("/api/v1/plex/scan", Value::Object(payload)).await {
        Ok(res) => {
            let sec_key = s_field(&res, &["section_key"]).to_string();
            let sec_lbl = format_section_label(&sec_key, &sections);
            let plex_path = s_field(&res, &["plex_path"]).to_string();
            let code = i_field(&res, &["status_code"]);
            let err_txt = s_field(&res, &["error"]).trim().to_string();
            let at = short_iso_time(s_field(&res, &["at"]));

            if !err_txt.is_empty() {
                app.toast("warn", format!("Plex scan warning for {title}: {err_txt}"));
                let _ = scan_callout.try_set(Some(ScanCallout {
                    tone: "warn",
                    title: format!("Plex Scan Returned Error — {title}"),
                    summary: format!("{sec_lbl}: {err_txt}"),
                    lines: vec![],
                }));
            } else {
                let toast_msg = if sec_key.is_empty() {
                    format!("Plex scan triggered for {title}")
                } else {
                    format!("Plex scan triggered for {title} ({sec_lbl})")
                };
                app.toast("ok", toast_msg);
                let mut summary_parts = vec![sec_lbl];
                if code > 0 {
                    summary_parts.push(format!("HTTP {code}"));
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
                    title: format!("Plex Scan Triggered — {title}"),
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
                    title: format!("Plex Scan Failed — {title}"),
                    summary: msg,
                    lines: vec![],
                }));
            }
        }
    }
    let _ = scanning_key.try_set(None);
}

#[component]
pub fn PlexWorkspace() -> impl IntoView {
    let app = expect_context::<AppState>();

    let status = RwSignal::new(Value::Null);
    let status_err = RwSignal::new(Option::<String>::None);
    let sessions_val = RwSignal::new(Value::Null);
    let drift = RwSignal::new(Value::Null);
    let drift_bucket = RwSignal::new(DriftBucket::MissingInPlex);
    let drift_search = RwSignal::new(String::new());

    let plex_url = RwSignal::new(String::new());
    let plex_tok = RwSignal::new(String::new());
    let settings_override = RwSignal::new(Option::<bool>::None);

    let syncing = RwSignal::new(false);
    let testing = RwSignal::new(false);
    let saving = RwSignal::new(false);
    let pin_creating = RwSignal::new(false);
    let pin_checking = RwSignal::new(false);
    let dry_run_scanning = RwSignal::new(false);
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

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let seq = fetch_seq.get_untracked().wrapping_add(1);
        fetch_seq.set(seq);

        if !app.module_active("plex") {
            status.set(Value::Null);
            status_err.set(None);
            sessions_val.set(Value::Null);
            drift.set(Value::Null);
            return;
        }

        spawn_local(async move {
            match api_get("/api/v1/plex/status").await {
                Ok(v) => {
                    if fetch_seq.try_get_untracked() != Some(seq) {
                        return;
                    }
                    let u = s_field(&v, &["url", "server_url"]).to_string();
                    if !u.is_empty() && plex_url.try_get_untracked().is_some_and(|s| s.is_empty()) {
                        let _ = plex_url.try_set(u);
                    }
                    let _ = status_err.try_set(None);
                    let _ = status.try_set(v);
                }
                Err(e) => {
                    if fetch_seq.try_get_untracked() != Some(seq) {
                        return;
                    }
                    let _ = status_err.try_set(Some(e.to_string()));
                }
            }
            if let Ok(v) = api_get("/api/v1/plex/sessions").await {
                if fetch_seq.try_get_untracked() == Some(seq) {
                    let _ = sessions_val.try_set(v);
                }
            }
            if let Ok(v) = api_get("/api/v1/plex/drift").await {
                if fetch_seq.try_get_untracked() == Some(seq) {
                    let _ = drift.try_set(v);
                }
            }
        });
    });

    view! {
        <div class="page-wrap">
            <Show when=move || !app.module_active("plex")>
                <div class="banner info" role="status">
                    <span>"Plex module is disabled. Enable [modules] plex in Settings → Setup & Modules to sync libraries, audit drift, and monitor playback sessions."</span>
                    <button
                        class="btn sm primary"
                        type="button"
                        on:click=move |_| app.navigate(Route::Settings(SettingsTab::Setup))
                    >
                        "Open Setup & Modules"
                    </button>
                </div>
            </Show>

            // Top Header / Action Bar
            <div class="toolbar ops-header-bar">
                <div class="flex wrap" style="min-width:0;gap:10px;">
                    {move || {
                        if !app.module_active("plex") {
                            return view! {
                                <StatusBadge tone="info" label="Disabled".to_string() />
                            }
                            .into_any();
                        }
                        let st = status.get();
                        if st.is_null() {
                            if let Some(err) = status_err.get() {
                                return view! {
                                    <div class="flex wrap" style="min-width:0;gap:8px;">
                                        <StatusBadge tone="warn" label="Check Config".to_string() />
                                        <span class="field-hint sensitive-text">{err}</span>
                                    </div>
                                }
                                .into_any();
                            }
                            return view! {
                                <StatusBadge tone="info" label="Checking...".to_string() />
                            }
                            .into_any();
                        }

                        let h = st.get("health");
                        let health_state = h
                            .and_then(|x| x.get("state"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let connected = is_plex_connected(&st);
                        let lat = h.map(|x| i_field(x, &["latency_ms"])).unwrap_or(0);
                        let ver = h.map(|x| s_field(x, &["version"])).unwrap_or("").trim().to_string();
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
                            ("ok", format!("Connected ({lat} ms)"))
                        } else if connected {
                            ("ok", "Connected".to_string())
                        } else if health_state.eq_ignore_ascii_case("auth_failed") {
                            ("danger", "Check Config".to_string())
                        } else {
                            ("warn", "Check Config".to_string())
                        };

                        let summary_label = if !friendly.is_empty() && !url_str.is_empty() {
                            format!("{friendly} · {url_str}")
                        } else if !url_str.is_empty() {
                            url_str
                        } else if !friendly.is_empty() {
                            friendly
                        } else {
                            "Plex server not configured".to_string()
                        };

                        view! {
                            <div class="flex wrap" style="min-width:0;gap:8px 10px;">
                                <StatusBadge tone=tone label=badge_lbl />
                                <div class="flex wrap" style="min-width:0;gap:6px;">
                                    <SensitiveText text=summary_label class="trunc".to_string() />
                                    {(!ver.is_empty()).then(|| view! {
                                        <span class="badge mono">{format!("v{ver}")}</span>
                                    })}
                                    {(!last_synced_at.is_empty()).then(|| view! {
                                        <span class="field-hint">{format!("Synced {last_synced_at}")}</span>
                                    })}
                                </div>
                            </div>
                        }
                        .into_any()
                    }}
                </div>

                <div class="ops-action-bar">
                    <button
                        class="btn sm primary"
                        type="button"
                        disabled=move || !app.module_active("plex") || syncing.get()
                        on:click=move |_| {
                            spawn_local(run_plex_sync_action(app, syncing));
                        }
                    >
                        <Icon kind=IconKind::Refresh size=14 />
                        <span>{move || if syncing.get() { "Syncing..." } else { "Sync Plex Index" }}</span>
                    </button>

                    <button
                        class=move || {
                            if is_panel_open.get() {
                                "ops-drawer-toggle active"
                            } else {
                                "ops-drawer-toggle"
                            }
                        }
                        type="button"
                        aria-expanded=move || if is_panel_open.get() { "true" } else { "false" }
                        on:click=move |_| {
                            let next = !is_panel_open.get_untracked();
                            settings_override.set(Some(next));
                        }
                    >
                        <Icon kind=IconKind::Sliders size=14 />
                        <span>"Connection Settings"</span>
                    </button>

                    <button
                        class="btn sm"
                        type="button"
                        on:click=move |_| app.trigger_refresh()
                    >
                        <Icon kind=IconKind::Refresh size=14 />
                        <span>"Refresh"</span>
                    </button>
                </div>
            </div>

            // Collapsible Plex Server Connection Panel
            <PlexConnectionPanel
                app=app
                status=status
                is_panel_open=is_panel_open
                settings_override=settings_override
                plex_url=plex_url
                plex_tok=plex_tok
                testing=testing
                saving=saving
                pin_creating=pin_creating
                pin_checking=pin_checking
                test_result=test_result
                pin_info=pin_info
                pin_check_out=pin_check_out
            />

            // 4-Card KPI Strip (shown when last_sync or drift exists)
            <PlexKpiStrip app=app status=status drift=drift />

            // Compact Active Playback Sessions Card
            <PlexSessionsCard app=app sessions_val=sessions_val />

            // Actionable 3-Way Library Drift Triage Workbench
            <PlexDriftWorkbench
                app=app
                status=status
                drift=drift
                drift_bucket=drift_bucket
                drift_search=drift_search
                syncing=syncing
                dry_run_scanning=dry_run_scanning
                scanning_key=scanning_key
                scan_callout=scan_callout
            />

            // Optional Collapsed Raw JSON Fallback
            {move || {
                let st = status.get();
                let ses = sessions_val.get();
                let dr = drift.get();
                (!st.is_null() || !dr.is_null() || !ses.is_null()).then(|| {
                    view! {
                        <RawJsonDetails
                            value=json!({
                                "status": st,
                                "sessions": ses,
                                "drift": dr,
                            })
                            label="Inspect raw Plex telemetry JSON"
                        />
                    }
                })
            }}
        </div>
    }
}

#[allow(clippy::too_many_arguments)]
#[component]
fn PlexConnectionPanel(
    app: AppState,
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
) -> impl IntoView {
    view! {
        <Show when=move || is_panel_open.get()>
            <div class="card">
                <div class="card-head">
                    <div style="min-width:0;">
                        <div class="card-title">"Plex Server Connection"</div>
                        <div class="card-sub">"Configure your Plex server URL and X-Plex-Token (sealed in Vault) or link via Plex.tv PIN."</div>
                    </div>
                    <button
                        class="btn xs ghost"
                        type="button"
                        on:click=move |_| settings_override.set(Some(false))
                    >
                        "Collapse"
                    </button>
                </div>

                {move || {
                    let st = status.get();
                    let h = st.get("health");
                    let state = h.and_then(|x| x.get("state")).and_then(Value::as_str).unwrap_or("");
                    let last_err = h.map(|x| s_field(x, &["last_error"])).unwrap_or("").trim().to_string();
                    if last_err.is_empty() || state == "connected" {
                        return view! { <span></span> }.into_any();
                    }
                    let (tone, title) = if state == "auth_failed" {
                        ("danger", "Plex Authentication Failed")
                    } else {
                        ("warn", "Plex Connection Degraded")
                    };
                    let cls = format!("ops-callout {tone}");
                    view! {
                        <div class=cls role="alert">
                            <div style="min-width:0;flex:1 1 240px;">
                                <strong>{title}</strong>
                                <div class="field-hint sensitive-text">{last_err}</div>
                            </div>
                        </div>
                    }.into_any()
                }}

                <div class="two-col">
                    <div class="field">
                        <label class="field-label" for="plex-server-url">"Plex Server URL"</label>
                        <input
                            id="plex-server-url"
                            type="url"
                            placeholder="http://192.168.1.50:32400"
                            prop:value=move || plex_url.get()
                            on:input=move |ev| plex_url.set(event_target_value(&ev))
                        />
                    </div>
                    <div class="field">
                        <label class="field-label" for="plex-server-token">"X-Plex-Token (Vault)"</label>
                        <input
                            id="plex-server-token"
                            type="password"
                            placeholder="X-Plex-Token (leave blank to keep Vault secret)"
                            prop:value=move || plex_tok.get()
                            on:input=move |ev| plex_tok.set(event_target_value(&ev))
                        />
                    </div>
                </div>

                <div class="flex wrap">
                    <button
                        class="btn sm"
                        type="button"
                        disabled=move || !app.module_active("plex") || testing.get()
                        on:click=move |_| {
                            let u = plex_url.get_untracked().trim().to_string();
                            let t = plex_tok.get_untracked();
                            testing.set(true);
                            spawn_local(async move {
                                match api_post("/api/v1/plex/test", json!({ "url": u, "token": t })).await {
                                    Ok(v) => {
                                        let id = v.get("identity");
                                        let lat = id.map(|x| i_field(x, &["latency_ms"])).unwrap_or(0);
                                        let secs = arr_field(&v, &["sections"]).len();
                                        let _ = test_result.try_set(Some(v));
                                        app.toast(
                                            "ok",
                                            format!("Plex connection verified ({lat} ms, {secs} sections)"),
                                        );
                                    }
                                    Err(e) => {
                                        let _ = test_result.try_set(None);
                                        app.toast("danger", format!("Plex test failed: {e}"));
                                    }
                                }
                                let _ = testing.try_set(false);
                            });
                        }
                    >
                        {move || if testing.get() { "Testing..." } else { "Test Connection" }}
                    </button>

                    <button
                        class="btn sm primary"
                        type="button"
                        disabled=move || !app.module_active("plex") || saving.get()
                        on:click=move |_| {
                            let u = plex_url.get_untracked().trim().to_string();
                            let t = plex_tok.get_untracked().trim().to_string();
                            if u.is_empty() {
                                app.toast("warn", "Enter a Plex server URL");
                                return;
                            }
                            saving.set(true);
                            spawn_local(async move {
                                if !t.is_empty() {
                                    if let Err(e) = api_post(
                                        &format!("/api/v1/secrets/{}", url_encode("plex.token")),
                                        json!({ "value": t }),
                                    )
                                    .await
                                    {
                                        app.toast("danger", format_plex_mutation_err("Save Plex token", &e));
                                        let _ = saving.try_set(false);
                                        return;
                                    }
                                    let _ = plex_tok.try_set(String::new());
                                }
                                match api_patch("/api/v1/config", json!({ "plex": { "url": u, "enabled": true } })).await {
                                    Ok(_) => {
                                        app.toast("ok", "Plex settings saved");
                                        app.trigger_refresh();
                                    }
                                    Err(e) => {
                                        app.toast("danger", format_plex_mutation_err("Save Plex settings", &e));
                                    }
                                }
                                let _ = saving.try_set(false);
                            });
                        }
                    >
                        {move || if saving.get() { "Saving..." } else { "Save" }}
                    </button>

                    <button
                        class="btn sm"
                        type="button"
                        disabled=move || !app.module_active("plex") || pin_creating.get()
                        on:click=move |_| {
                            pin_creating.set(true);
                            pin_check_out.set(None);
                            spawn_local(async move {
                                match api_post("/api/v1/plex/auth/pin", json!({})).await {
                                    Ok(v) => {
                                        let _ = pin_info.try_set(Some(v));
                                    }
                                    Err(e) => {
                                        app.toast("danger", format!("Failed to create Plex PIN: {e}"));
                                    }
                                }
                                let _ = pin_creating.try_set(false);
                            });
                        }
                    >
                        {move || if pin_creating.get() { "Creating PIN..." } else { "Sign in with Plex PIN" }}
                    </button>
                </div>

                {move || {
                    pin_info.get().map(|pin| {
                        let pin_id = i_field(&pin, &["id", "pin_id"]);
                        let code = s_field(&pin, &["code"]).to_string();
                        let auth_url = safe_http_url(s_field(&pin, &["auth_url", "url"]));
                        let expires = short_iso_time(s_field(&pin, &["expires_at"]));
                        view! {
                            <div class="ops-callout info" role="status">
                                <div class="stack" style="gap:6px;flex:1 1 260px;min-width:0;">
                                    <div class="flex wrap" style="gap:8px;">
                                        <strong>"Plex PIN Authorization"</strong>
                                        <span class="badge mono">{code}</span>
                                        {(!expires.is_empty()).then(|| view! {
                                            <span class="field-hint">{format!("Expires {expires}")}</span>
                                        })}
                                    </div>
                                    <div class="field-hint">"Authorize the PIN on plex.tv/link, then click Check PIN & Apply to seal the token into Vault."</div>
                                </div>
                                <div class="ops-action-bar">
                                    {auth_url.map(|href| view! {
                                        <a class="btn xs primary" href=href target="_blank" rel="noopener noreferrer">
                                            "Open plex.tv/link"
                                        </a>
                                    })}
                                    <button
                                        class="btn xs"
                                        type="button"
                                        disabled={move || pin_checking.get() || pin_id <= 0}
                                        on:click=move |_| {
                                            let u = plex_url.get_untracked().trim().to_string();
                                            pin_checking.set(true);
                                            spawn_local(async move {
                                                let mut ep = format!("/api/v1/plex/auth/pin/{pin_id}?apply=true");
                                                if !u.is_empty() {
                                                    ep.push_str(&format!("&server_url={}", url_encode(&u)));
                                                }
                                                match api_get(&ep).await {
                                                    Ok(res) => {
                                                        let authed = b_field(&res, &["authenticated"]);
                                                        let applied = b_field(&res, &["applied"]);
                                                        let applied_url = s_field(&res, &["applied_url"]).trim().to_string();
                                                        let _ = pin_check_out.try_set(Some(res));
                                                        if !authed {
                                                            app.toast("info", "PIN not authorized yet — authorize at plex.tv/link and check again.");
                                                        } else if applied {
                                                            if !applied_url.is_empty() {
                                                                let _ = plex_url.try_set(applied_url);
                                                            }
                                                            let _ = pin_info.try_set(None);
                                                            app.toast("ok", "Plex PIN authorized and token saved to Vault");
                                                            app.trigger_refresh();
                                                        } else {
                                                            app.toast("warn", "PIN authorized, but no token was returned to apply.");
                                                        }
                                                    }
                                                    Err(e) => {
                                                        app.toast("danger", format_plex_mutation_err("Check & apply Plex PIN", &e));
                                                    }
                                                }
                                                let _ = pin_checking.try_set(false);
                                            });
                                        }
                                    >
                                        {move || if pin_checking.get() { "Checking..." } else { "Check PIN & Apply" }}
                                    </button>
                                    <button
                                        class="btn xs ghost"
                                        type="button"
                                        on:click=move |_| pin_info.set(None)
                                    >
                                        "Dismiss"
                                    </button>
                                </div>
                            </div>
                        }
                    })
                }}

                {move || {
                    pin_check_out.get().filter(|v| b_field(v, &["authenticated"])).map(|res| {
                        let applied_url = s_field(&res, &["applied_url"]).trim().to_string();
                        let servers = arr_field(&res, &["servers"]).to_vec();
                        view! {
                            <div class="ops-callout ok" role="status">
                                <div class="stack" style="gap:6px;flex:1 1 260px;min-width:0;">
                                    <strong>"Plex Account Linked"</strong>
                                    {(!applied_url.is_empty()).then(|| view! {
                                        <div class="field-hint">
                                            "Active server URL: "
                                            <SensitiveText text=applied_url class="mono".to_string() />
                                        </div>
                                    })}
                                    {(!servers.is_empty()).then(|| view! {
                                        <div class="flex wrap" style="gap:6px;">
                                            {servers.into_iter().take(4).map(|srv| {
                                                let name = s_field(&srv, &["name"]).to_string();
                                                let rec = s_field(&srv, &["recommended_url"]).to_string();
                                                let rec_click = rec.clone();
                                                view! {
                                                    <div class="subbox row" style="padding:6px 10px;gap:8px;">
                                                        <SensitiveText text=name class="trunc".to_string() />
                                                        {(!rec.is_empty()).then(|| view! {
                                                            <button
                                                                class="btn xs"
                                                                type="button"
                                                                on:click=move |_| plex_url.set(rec_click.clone())
                                                            >
                                                                "Use URL"
                                                            </button>
                                                        })}
                                                    </div>
                                                }
                                            }).collect_view()}
                                        </div>
                                    })}
                                </div>
                                <button
                                    class="btn xs ghost"
                                    type="button"
                                    on:click=move |_| pin_check_out.set(None)
                                >
                                    "Dismiss"
                                </button>
                            </div>
                        }
                    })
                }}

                {move || {
                    test_result.get().map(|res| {
                        let id = res.get("identity");
                        let name = id.map(|x| s_field(x, &["friendly_name"])).unwrap_or("").trim().to_string();
                        let ver = id.map(|x| s_field(x, &["version"])).unwrap_or("").trim().to_string();
                        let lat = id.map(|x| i_field(x, &["latency_ms"])).unwrap_or(0);
                        let secs = arr_field(&res, &["sections"]).len();
                        let previews = arr_field(&res, &["path_previews"]).to_vec();
                        let heading = if name.is_empty() {
                            format!("Connection Verified ({lat} ms)")
                        } else {
                            format!("Connection Verified — {name} ({lat} ms)")
                        };
                        view! {
                            <div class="ops-callout ok" role="status">
                                <div class="stack" style="gap:6px;flex:1 1 260px;min-width:0;">
                                    <div class="flex wrap" style="gap:8px;">
                                        <strong class="sensitive-text">{heading}</strong>
                                        {(!ver.is_empty()).then(|| view! { <span class="badge mono">{format!("v{ver}")}</span> })}
                                        <span class="badge info">{format!("{secs} library section(s)")}</span>
                                    </div>
                                    {(!previews.is_empty()).then(|| view! {
                                        <div class="stack" style="gap:4px;">
                                            <div class="field-hint">"Sample path mapping check:"</div>
                                            {previews.into_iter().map(|p| {
                                                let src = s_field(&p, &["monarr_path"]).to_string();
                                                let dst = s_field(&p, &["mapped_plex_path"]).to_string();
                                                let sec_t = s_field(&p, &["matched_section_title"]).to_string();
                                                let ok = b_field(&p, &["ok"]);
                                                view! {
                                                    <div class="row" style="font-size:12px;gap:8px;">
                                                        <span class="mono trunc sensitive-text" style="flex:1 1 200px;">{format!("{src} → {dst}")}</span>
                                                        <StatusBadge
                                                            tone={if ok { "ok" } else { "warn" }}
                                                            label={if ok && !sec_t.is_empty() {
                                                                format!("Section: {sec_t}")
                                                            } else if ok {
                                                                "Mapped".to_string()
                                                            } else {
                                                                "Unmapped".to_string()
                                                            }}
                                                        />
                                                    </div>
                                                }
                                            }).collect_view()}
                                        </div>
                                    })}
                                </div>
                                <button
                                    class="btn xs ghost"
                                    type="button"
                                    on:click=move |_| test_result.set(None)
                                >
                                    "Dismiss"
                                </button>
                            </div>
                        }
                    })
                }}

                {move || {
                    let st = status.get();
                    let sections = arr_field(&st, &["sections"]).to_vec();
                    (!sections.is_empty()).then(|| view! {
                        <div class="stack" style="gap:6px;">
                            <div class="field-label">"Synced Library Sections"</div>
                            <div class="flex wrap" style="gap:6px;">
                                {sections.into_iter().map(|sec| {
                                    let key = s_field(&sec, &["section_key", "key"]).to_string();
                                    let title = s_field(&sec, &["title"]).to_string();
                                    let stype = s_field(&sec, &["section_type"]);
                                    let count = i_field(&sec, &["item_count"]);
                                    let (_, type_lbl, icon) = humanize_media_kind(stype);
                                    view! {
                                        <span class="badge">
                                            <Icon kind=icon size=12 />
                                            <span class="sensitive-text">{format!("{title} (#{key})")}</span>
                                            <span class="field-hint">{format!("· {type_lbl} · {count}")}</span>
                                        </span>
                                    }
                                }).collect_view()}
                            </div>
                        </div>
                    })
                }}
            </div>
        </Show>
    }
}

#[component]
fn PlexKpiStrip(app: AppState, status: RwSignal<Value>, drift: RwSignal<Value>) -> impl IntoView {
    let has_kpi_data = move || {
        if !app.module_active("plex") {
            return false;
        }
        let st = status.get();
        let has_sync = st.get("last_sync").is_some_and(|v| !v.is_null());
        has_sync || !drift.get().is_null()
    };

    view! {
        <Show when=has_kpi_data>
            {move || {
                let st = status.get();
                let sync = st.get("last_sync").filter(|v| !v.is_null());
                let dr = drift.get();
                let sections = arr_field(&st, &["sections"]);

                // Card 1: Plex Items Synced
                let (items_val, items_detail) = if let Some(s) = sync {
                    let synced = i_field(s, &["items_synced"]).max(0);
                    let secs = i_field(s, &["sections_synced"]).max(0);
                    (synced.to_string(), format!("{secs} library sections"))
                } else if !sections.is_empty() {
                    let cached_sum: i64 = sections.iter().map(|sec| i_field(sec, &["item_count"]).max(0)).sum();
                    (
                        cached_sum.to_string(),
                        format!("{} library sections (cached)", sections.len()),
                    )
                } else {
                    ("—".to_string(), "Run Sync Plex Index".to_string())
                };

                // Card 2: Catalog Match Rate
                let (match_val, match_detail, match_tone) = if let Some(s) = sync {
                    let synced = i_field(s, &["items_synced"]).max(0);
                    let exact = i_field(s, &["matched_exact_guid"]).max(0);
                    let path_m = i_field(s, &["matched_path"]).max(0);
                    let fuzzy_m = i_field(s, &["matched_fuzzy"]).max(0);
                    let unmatched = i_field(s, &["unmatched_in_plex"]).max(0);
                    let val = if synced > 0 {
                        let pct = (exact as f64 * 100.0) / synced as f64;
                        format!("{exact} ({pct:.0}%)")
                    } else {
                        exact.to_string()
                    };
                    let extra = path_m + fuzzy_m;
                    let detail = if extra > 0 {
                        format!("{unmatched} unmatched in Plex · {extra} path/fuzzy")
                    } else {
                        format!("{unmatched} unmatched in Plex")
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
                    let matched = i_field(dr.get("counts").unwrap_or(&Value::Null), &["total_matched"]).max(0);
                    let missing_c = bucket_count(&dr, DriftBucket::MissingInPlex) as i64;
                    let unmatched_c = bucket_count(&dr, DriftBucket::UnmatchedInPlex);
                    let denom = matched + missing_c;
                    let val = if denom > 0 {
                        let pct = (matched as f64 * 100.0) / denom as f64;
                        format!("{matched} ({pct:.0}%)")
                    } else {
                        matched.to_string()
                    };
                    (val, format!("{unmatched_c} unmatched in Plex"), "")
                };

                // Card 3: Library Drift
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
                        format!("{missing} missing · {unmatched} unmatched · {plex_only} Plex-only · {stale} stale")
                    } else {
                        format!("{missing} missing · {unmatched} unmatched · {stale} stale")
                    };
                    (total_drift.to_string(), detail, tone)
                };

                // Card 4: Server & Artwork
                let ver = st
                    .get("health")
                    .map(|h| s_field(h, &["version"]))
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let mode_label = humanize_artwork_mode(s_field(&st, &["artwork_mode"]));

                view! {
                    <div class="kpi-grid">
                        <KpiCard
                            label="Plex Items Synced".to_string()
                            value=items_val
                            detail=items_detail
                        />
                        <KpiCard
                            label="Catalog Match Rate".to_string()
                            value=match_val
                            detail=match_detail
                            tone=match_tone
                        />
                        <KpiCard
                            label="Library Drift".to_string()
                            value=drift_val
                            detail=drift_detail
                            tone=drift_tone
                        />
                        <KpiCard
                            label="Server & Artwork".to_string()
                            value={if ver.is_empty() { "—".to_string() } else { ver }}
                            detail=format!("Artwork mode: {mode_label}")
                        />
                    </div>
                }
            }}
        </Show>
    }
}

#[component]
fn PlexSessionsCard(app: AppState, sessions_val: RwSignal<Value>) -> impl IntoView {
    view! {
        <div class="card">
            {move || {
                let sv = sessions_val.get();
                let list = arr_field(&sv, &["sessions", "items"]).to_vec();
                let transcode_count = i_field(&sv, &["transcode_count"]).max(0) as usize;
                let defer_msg = s_field(&sv, &["defer_maintenance"]).trim().to_string();

                view! {
                    <div class="card-head">
                        <div class="flex wrap" style="min-width:0;gap:8px;">
                            <div class="card-title">{format!("Active Playback Sessions ({})", list.len())}</div>
                            {(transcode_count > 0).then(|| view! {
                                <StatusBadge tone="warn" label=format!("{transcode_count} Transcode") />
                            })}
                        </div>
                        {(!list.is_empty() && !defer_msg.is_empty()).then(|| view! {
                            <StatusBadge
                                tone="warn"
                                icon=IconKind::Pause
                                label="Maintenance Deferred".to_string()
                            />
                        })}
                    </div>

                    {(!list.is_empty() && !defer_msg.is_empty()).then(|| view! {
                        <div class="ops-callout warn" role="status">
                            <div style="min-width:0;flex:1 1 240px;">
                                <strong>"Maintenance Deferred During Active Playback"</strong>
                                <div class="field-hint">{defer_msg}</div>
                            </div>
                        </div>
                    })}

                    {if list.is_empty() {
                        view! {
                            <EmptyState
                                title="No active streams".to_string()
                                detail="Direct Play and transcodes on Plex will appear here live.".to_string()
                            />
                        }
                        .into_any()
                    } else {
                        view! {
                            <div class="auto-grid">
                                {list.into_iter().map(|s| {
                                    let title = s_field(&s, &["title"]).trim().to_string();
                                    let gp = s_field(&s, &["grandparent_title"]).trim().to_string();
                                    let display_title = match (gp.is_empty(), title.is_empty()) {
                                        (false, false) => format!("{gp} — {title}"),
                                        (false, true) => gp,
                                        (true, false) => title,
                                        (true, true) => "Active Stream".to_string(),
                                    };
                                    let user = {
                                        let u = s_field(&s, &["user", "username"]).trim();
                                        if u.is_empty() { "Unknown user".to_string() } else { u.to_string() }
                                    };
                                    let player = s_field(&s, &["player"]).trim().to_string();
                                    let platform = s_field(&s, &["platform"]).trim().to_string();
                                    let client_str = match (player.is_empty(), platform.is_empty()) {
                                        (false, false) => format!("{player} ({platform})"),
                                        (false, true) => player,
                                        (true, false) => platform,
                                        (true, true) => String::new(),
                                    };

                                    let (st_tone, st_label, st_icon) =
                                        humanize_session_state(s_field(&s, &["state", "player_state"]));

                                    let decision = s_field(&s, &["decision"]).trim().to_ascii_lowercase();
                                    let is_transcode = b_field(&s, &["is_transcode"]) || decision == "transcode";
                                    let transcode_detail = s_field(&s, &["transcode_detail"]).trim().to_string();
                                    let (dec_tone, dec_label) = if is_transcode {
                                        ("warn", "Transcode".to_string())
                                    } else if decision == "copy" || decision == "directstream" {
                                        ("info", "Direct Stream".to_string())
                                    } else {
                                        ("ok", "Direct Play".to_string())
                                    };

                                    let pct = f_field(&s, &["progress_pct"]).clamp(0.0, 100.0);
                                    let bitrate = i_field(&s, &["bitrate_kbps"]).max(0);
                                    let cid = s_field(&s, &["catalog_item_id"]).trim().to_string();
                                    let has_cid = !cid.is_empty();

                                    view! {
                                        <div class="subbox stack" style="gap:8px;min-width:0;">
                                            <div class="row" style="align-items:flex-start;">
                                                <div style="min-width:0;flex:1 1 160px;font-weight:600;">
                                                    <SensitiveText text=display_title class="trunc".to_string() />
                                                </div>
                                                <StatusBadge tone=st_tone icon=st_icon label=st_label />
                                            </div>
                                            <div class="flex wrap field-hint" style="gap:6px;">
                                                <SensitiveText text=user />
                                                {(!client_str.is_empty()).then(|| view! {
                                                    <span>"·"</span>
                                                    <SensitiveText text=client_str />
                                                })}
                                                {(pct > 0.0).then(|| view! {
                                                    <span>{format!("· {pct:.0}%")}</span>
                                                })}
                                                {(bitrate > 0).then(|| view! {
                                                    <span class="mono">{format!("· {bitrate} kbps")}</span>
                                                })}
                                            </div>
                                            <div class="row">
                                                <div class="flex wrap" style="gap:6px;min-width:0;">
                                                    <StatusBadge tone=dec_tone label=dec_label />
                                                    {(!transcode_detail.is_empty()).then(|| view! {
                                                        <span class="field-hint trunc">{transcode_detail}</span>
                                                    })}
                                                </div>
                                                {has_cid.then(move || {
                                                    let cid_open = cid;
                                                    view! {
                                                        <button
                                                            class="btn xs"
                                                            type="button"
                                                            on:click=move |_| open_library_detail(app, cid_open.clone())
                                                        >
                                                            "View in Library"
                                                        </button>
                                                    }
                                                })}
                                            </div>
                                        </div>
                                    }
                                }).collect_view()}
                            </div>
                        }
                        .into_any()
                    }}
                }
            }}
        </div>
    }
}

#[allow(clippy::too_many_arguments)]
#[component]
fn PlexDriftWorkbench(
    app: AppState,
    status: RwSignal<Value>,
    drift: RwSignal<Value>,
    drift_bucket: RwSignal<DriftBucket>,
    drift_search: RwSignal<String>,
    syncing: RwSignal<bool>,
    dry_run_scanning: RwSignal<bool>,
    scanning_key: RwSignal<Option<String>>,
    scan_callout: RwSignal<Option<ScanCallout>>,
) -> impl IntoView {
    view! {
        <div class="card">
            <div class="card-head">
                <div style="min-width:0;">
                    <div class="card-title">"3-Way Library Drift Audit (Disk ↔ Monarr ↔ Plex)"</div>
                    <div class="card-sub">"Compare files on disk, Monarr's catalog, and Plex libraries to resolve missing, unmatched, or stale entries."</div>
                </div>
                {move || {
                    let dr = drift.get();
                    if dr.is_null() {
                        return view! { <span></span> }.into_any();
                    }
                    let matched = i_field(dr.get("counts").unwrap_or(&Value::Null), &["total_matched"]).max(0);
                    let badge_tone = if matched > 0 { "ok" } else { "info" };
                    view! {
                        <StatusBadge
                            tone=badge_tone
                            label=format!("{matched} Matched")
                        />
                    }
                    .into_any()
                }}
            </div>

            // Segmented Bucket Chips with Live Counts
            <div class="chip-bar">
                {move || {
                    let dr = drift.get();
                    DriftBucket::ALL
                        .into_iter()
                        .map(|bucket| {
                            let count = bucket_count(&dr, bucket);
                            let label = format!("{} ({count})", bucket.label());
                            view! {
                                <button
                                    class=move || if drift_bucket.get() == bucket { "chip active" } else { "chip" }
                                    type="button"
                                    on:click=move |_| drift_bucket.set(bucket)
                                >
                                    {label}
                                </button>
                            }
                        })
                        .collect_view()
                }}
            </div>

            // Active Bucket Explanation
            <div class="ops-callout info" role="note">
                <div style="min-width:0;flex:1 1 240px;">
                    <strong>{move || drift_bucket.get().label()}</strong>
                    <div class="field-hint">{move || drift_bucket.get().description()}</div>
                </div>
            </div>

            // Filter Bar & Bucket-Level Actions
            <div class="ops-filter-bar">
                <div class="flex wrap" style="flex:1 1 240px;min-width:0;gap:6px;">
                    <input
                        type="search"
                        class="input-sm"
                        placeholder="Filter title, path, or reason..."
                        prop:value=move || drift_search.get()
                        on:input=move |ev| drift_search.set(event_target_value(&ev))
                    />
                    <Show when=move || !drift_search.get().is_empty()>
                        <button
                            class="btn xs ghost"
                            type="button"
                            on:click=move |_| drift_search.set(String::new())
                        >
                            "Clear"
                        </button>
                    </Show>
                </div>

                <div class="ops-action-bar">
                    {move || {
                        let bucket = drift_bucket.get();
                        let dr = drift.get();
                        let st = status.get();
                        let sec_map = section_title_map(&st);
                        let raw_items = arr_field(&dr, &[bucket.json_key()]).to_vec();
                        let mut buttons: Vec<AnyView> = Vec::new();

                        if bucket == DriftBucket::MissingInPlex && !raw_items.is_empty() {
                            let items_for_dry = raw_items.clone();
                            let sec_map_dry = sec_map.clone();
                            buttons.push(
                                view! {
                                    <button
                                        class="btn sm primary"
                                        type="button"
                                        disabled=move || !app.module_active("plex") || dry_run_scanning.get() || scanning_key.get().is_some()
                                        on:click=move |_| {
                                            if dry_run_scanning.get_untracked() {
                                                return;
                                            }
                                            let items = items_for_dry.clone();
                                            let sec_lookup = sec_map_dry.clone();
                                            dry_run_scanning.set(true);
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
                                                let mut lines = Vec::new();
                                                let mut ok_cnt = 0usize;
                                                let mut err_cnt = 0usize;

                                                for (title, path) in unique_targets.into_iter().take(batch_limit) {
                                                    match api_post(
                                                        "/api/v1/plex/scan",
                                                        json!({ "path": path, "dry_run": true }),
                                                    )
                                                    .await
                                                    {
                                                        Ok(res) => {
                                                            let sk = s_field(&res, &["section_key"]).to_string();
                                                            let mp = s_field(&res, &["plex_path"]).to_string();
                                                            let err_s = s_field(&res, &["error"]).trim().to_string();
                                                            if err_s.is_empty() {
                                                                ok_cnt += 1;
                                                                lines.push(ScanPreviewLine {
                                                                    label: title,
                                                                    section_key: format_section_label(&sk, &sec_lookup),
                                                                    plex_path: mp,
                                                                    error: None,
                                                                });
                                                            } else {
                                                                err_cnt += 1;
                                                                lines.push(ScanPreviewLine {
                                                                    label: title,
                                                                    section_key: format_section_label(&sk, &sec_lookup),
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

                                                let truncated_note = if total_unique > batch_limit {
                                                    format!(" (previewed first {batch_limit} of {total_unique} unique paths)")
                                                } else {
                                                    String::new()
                                                };
                                                let tone = if err_cnt > 0 { "warn" } else { "info" };
                                                let _ = scan_callout.try_set(Some(ScanCallout {
                                                    tone,
                                                    title: format!(
                                                        "Dry-Run Scan Preview — {} path(s){truncated_note}",
                                                        lines.len()
                                                    ),
                                                    summary: format!(
                                                        "{ok_cnt} resolved to Plex sections · {err_cnt} unresolved/error(s). No live scans were sent."
                                                    ),
                                                    lines,
                                                }));
                                                app.toast(
                                                    tone,
                                                    format!("Dry-run resolved {ok_cnt} path(s), {err_cnt} error(s)"),
                                                );
                                                let _ = dry_run_scanning.try_set(false);
                                            });
                                        }
                                    >
                                        {move || if dry_run_scanning.get() { "Previewing..." } else { "Scan All Missing (Dry-Run)" }}
                                    </button>
                                }
                                .into_any(),
                            );
                        }

                        // Collect unique section keys relevant to this bucket (or synced sections for Missing)
                        let mut bucket_sections: BTreeSet<String> = BTreeSet::new();
                        if bucket == DriftBucket::MissingInPlex {
                            for key in sec_map.keys() {
                                bucket_sections.insert(key.clone());
                            }
                        } else {
                            for it in &raw_items {
                                let sk = s_field(it, &["section_key"]).trim();
                                if !sk.is_empty() {
                                    bucket_sections.insert(sk.to_string());
                                }
                            }
                        }

                        for sk in bucket_sections.into_iter().take(3) {
                            let lbl = format_section_label(&sk, &sec_map);
                            let btn_lbl = format!("Scan {lbl}");
                            let row_k = format!("section:{sk}");
                            let row_k_cmp = row_k.clone();
                            let sk_send = sk;
                            let title_send = lbl;
                            let sec_map_send = sec_map.clone();
                            buttons.push(
                                view! {
                                    <button
                                        class="btn sm"
                                        type="button"
                                        disabled=move || !app.module_active("plex") || scanning_key.get().is_some()
                                        on:click=move |_| {
                                            spawn_local(run_single_scan(
                                                app,
                                                scanning_key,
                                                scan_callout,
                                                row_k.clone(),
                                                title_send.clone(),
                                                Some(sk_send.clone()),
                                                None,
                                                sec_map_send.clone(),
                                            ));
                                        }
                                    >
                                        {move || {
                                            if scanning_key.get().as_deref() == Some(row_k_cmp.as_str()) {
                                                "Scanning...".to_string()
                                            } else {
                                                btn_lbl.clone()
                                            }
                                        }}
                                    </button>
                                }
                                .into_any(),
                            );
                        }

                        buttons.push(
                            view! {
                                <button
                                    class="btn sm"
                                    type="button"
                                    disabled=move || !app.module_active("plex") || syncing.get()
                                    on:click=move |_| {
                                        spawn_local(run_plex_sync_action(app, syncing));
                                    }
                                >
                                    {move || if syncing.get() { "Syncing..." } else { "Re-Sync Plex Index" }}
                                </button>
                            }
                            .into_any(),
                        );

                        buttons.collect_view()
                    }}
                </div>
            </div>

            // Inline Scan Result / Dry-Run Preview Callout
            {move || {
                scan_callout.get().map(|callout| {
                    let cls = format!("ops-callout {}", callout.tone);
                    let has_lines = !callout.lines.is_empty();
                    view! {
                        <div class=cls role="status">
                            <div class="stack" style="gap:6px;flex:1 1 280px;min-width:0;">
                                <strong>{callout.title}</strong>
                                <div class="field-hint">{callout.summary}</div>
                                {has_lines.then(|| view! {
                                    <div class="ops-scroll-list" style="max-height:180px;">
                                        {callout.lines.into_iter().map(|ln| {
                                            let has_err = ln.error.is_some();
                                            let err_msg = ln.error.unwrap_or_default();
                                            let plex_title = ln.plex_path.clone();
                                            view! {
                                                <div class="subbox row" style="padding:6px 10px;gap:8px;font-size:12px;">
                                                    <div style="min-width:0;flex:1 1 220px;">
                                                        <div style="font-weight:600;">
                                                            <SensitiveText text=ln.label class="trunc".to_string() />
                                                        </div>
                                                        <div class="mono trunc sensitive-text field-hint" title=plex_title>
                                                            {ln.plex_path}
                                                        </div>
                                                        {has_err.then(|| view! {
                                                            <div class="field-hint">{err_msg}</div>
                                                        })}
                                                    </div>
                                                    <StatusBadge
                                                        tone={if has_err { "warn" } else { "ok" }}
                                                        label=ln.section_key
                                                    />
                                                </div>
                                            }
                                        }).collect_view()}
                                    </div>
                                })}
                            </div>
                            <button
                                class="btn xs ghost"
                                type="button"
                                on:click=move |_| scan_callout.set(None)
                            >
                                "Dismiss"
                            </button>
                        </div>
                    }
                })
            }}

            // Drift Table / Empty States
            {move || {
                if !app.module_active("plex") {
                    return view! {
                        <EmptyState
                            title="Plex module is disabled".to_string()
                            detail="Enable the Plex module in Settings → Setup & Modules to audit library drift.".to_string()
                        />
                    }
                    .into_any();
                }

                let dr = drift.get();
                if dr.is_null() {
                    return view! {
                        <EmptyState
                            title="Drift report not loaded yet".to_string()
                            detail="Click Refresh or Sync Plex Index to audit Disk ↔ Monarr ↔ Plex.".to_string()
                        />
                    }
                    .into_any();
                }

                let bucket = drift_bucket.get();
                let query = drift_search.get().trim().to_ascii_lowercase();
                let total_bucket = bucket_count(&dr, bucket);
                let items = arr_field(&dr, &[bucket.json_key()]);
                let sec_map = section_title_map(&status.get());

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
                    format!(
                        "Showing {} of {} loaded item(s) ({} total in Plex drift report)",
                        filtered.len(),
                        items.len(),
                        total_bucket
                    )
                } else {
                    format!("Showing {} of {} item(s)", filtered.len(), items.len())
                };

                if filtered.is_empty() {
                    let (empty_title, empty_detail) = if !query.is_empty() {
                        (
                            "No drift items match your filter".to_string(),
                            "Clear the search box to inspect all items in this bucket.".to_string(),
                        )
                    } else {
                        (
                            format!("Zero items in {}", bucket.label()),
                            bucket.description().to_string(),
                        )
                    };
                    return view! {
                        <div class="stack" style="gap:8px;">
                            <div class="field-hint">{count_hint}</div>
                            <EmptyState title=empty_title detail=empty_detail />
                        </div>
                    }
                    .into_any();
                }

                if bucket == DriftBucket::MissingInPlex {
                    return view! {
                        <div class="stack" style="gap:8px;">
                            <div class="field-hint">{count_hint}</div>
                            <div class="table-wrap" style="max-height:480px;">
                                <table>
                                    <thead>
                                        <tr>
                                            <th>"Title"</th>
                                            <th>"Type"</th>
                                            <th>"Disk Path"</th>
                                            <th>"Actions"</th>
                                        </tr>
                                    </thead>
                                    <tbody>
                                        {filtered.into_iter().map(|it| {
                                            let cid = s_field(&it, &["catalog_item_id"]).trim().to_string();
                                            let title_disp = format_title_with_year(&it);
                                            let kind_raw = s_field(&it, &["kind"]);
                                            let (k_tone, k_label, k_icon) = humanize_media_kind(kind_raw);
                                            let scan_path = s_field(&it, &["scan_path"]).trim().to_string();

                                            let row_key = if !cid.is_empty() {
                                                format!("missing:{cid}")
                                            } else {
                                                format!("missing:{scan_path}")
                                            };
                                            let row_key_cmp = row_key.clone();
                                            let path_send = scan_path.clone();
                                            let title_send = title_disp.clone();
                                            let sec_map_send = sec_map.clone();
                                            let has_cid = !cid.is_empty();
                                            let cid_lib = cid;
                                            let has_path = !scan_path.is_empty();

                                            view! {
                                                <tr>
                                                    <td>
                                                        <div style="font-weight:600;min-width:0;">
                                                            <SensitiveText text=title_disp class="trunc".to_string() />
                                                        </div>
                                                    </td>
                                                    <td>
                                                        <StatusBadge tone=k_tone icon=k_icon label=k_label />
                                                    </td>
                                                    <td>
                                                        {if has_path {
                                                            let scan_title = scan_path.clone();
                                                            view! {
                                                                <div
                                                                    class="mono trunc sensitive-text"
                                                                    style="max-width:340px;"
                                                                    title=scan_title
                                                                >
                                                                    {scan_path}
                                                                </div>
                                                            }.into_any()
                                                        } else {
                                                            view! { <span class="field-hint">"—"</span> }.into_any()
                                                        }}
                                                    </td>
                                                    <td>
                                                        <div class="flex wrap" style="gap:6px;">
                                                            <button
                                                                class="btn xs primary"
                                                                type="button"
                                                                disabled=move || !has_path || scanning_key.get().is_some()
                                                                on:click=move |_| {
                                                                    spawn_local(run_single_scan(
                                                                        app,
                                                                        scanning_key,
                                                                        scan_callout,
                                                                        row_key.clone(),
                                                                        title_send.clone(),
                                                                        None,
                                                                        Some(path_send.clone()),
                                                                        sec_map_send.clone(),
                                                                    ));
                                                                }
                                                            >
                                                                {move || {
                                                                    if scanning_key.get().as_deref() == Some(row_key_cmp.as_str()) {
                                                                        "Scanning..."
                                                                    } else {
                                                                        "Scan Path in Plex"
                                                                    }
                                                                }}
                                                            </button>
                                                            {has_cid.then(move || view! {
                                                                <button
                                                                    class="btn xs"
                                                                    type="button"
                                                                    on:click=move |_| open_library_detail(app, cid_lib.clone())
                                                                >
                                                                    "View in Library"
                                                                </button>
                                                            })}
                                                        </div>
                                                    </td>
                                                </tr>
                                            }
                                        }).collect_view()}
                                    </tbody>
                                </table>
                            </div>
                        </div>
                    }
                    .into_any();
                }

                // Unmatched in Plex / Plex Only / Stale in Plex (DriftPlexEntry)
                view! {
                    <div class="stack" style="gap:8px;">
                        <div class="field-hint">{count_hint}</div>
                        <div class="table-wrap" style="max-height:480px;">
                            <table>
                                <thead>
                                    <tr>
                                        <th>"Title"</th>
                                        <th>"Type"</th>
                                        <th>"File Path"</th>
                                        <th>"Match / Reason"</th>
                                        <th>"Actions"</th>
                                    </tr>
                                </thead>
                                <tbody>
                                    {filtered.into_iter().map(|it| {
                                        let rating_key = s_field(&it, &["rating_key"]).trim().to_string();
                                        let section_key = s_field(&it, &["section_key"]).trim().to_string();
                                        let sec_label = format_section_label(&section_key, &sec_map);
                                        let item_type = s_field(&it, &["item_type"]);
                                        let (t_tone, t_label, t_icon) = humanize_media_kind(item_type);
                                        let title_disp = format_title_with_year(&it);
                                        let file_path = s_field(&it, &["file_path"]).trim().to_string();
                                        let conf = s_field(&it, &["match_confidence"]);
                                        let (c_tone, c_label) = humanize_match_confidence(conf, bucket);
                                        let reason = s_field(&it, &["reason"]).trim().to_string();
                                        let cid = s_field(&it, &["catalog_item_id"]).trim().to_string();

                                        let row_key = format!("plex:{}:{rating_key}:{section_key}", bucket.json_key());
                                        let row_key_cmp = row_key.clone();
                                        let has_section = !section_key.is_empty();
                                        let sec_send = section_key;
                                        let path_send = (!file_path.is_empty()).then(|| file_path.clone());
                                        let title_send = title_disp.clone();
                                        let sec_map_send = sec_map.clone();
                                        let has_cid = !cid.is_empty();
                                        let cid_lib = cid;

                                        view! {
                                            <tr>
                                                <td>
                                                    <div style="font-weight:600;min-width:0;">
                                                        <SensitiveText text=title_disp class="trunc".to_string() />
                                                    </div>
                                                </td>
                                                <td>
                                                    <div class="flex wrap" style="gap:4px;">
                                                        <StatusBadge tone=t_tone icon=t_icon label=t_label />
                                                        <span class="badge mono">{sec_label}</span>
                                                    </div>
                                                </td>
                                                <td>
                                                    {if !file_path.is_empty() {
                                                        let file_title = file_path.clone();
                                                        view! {
                                                            <div
                                                                class="mono trunc sensitive-text"
                                                                style="max-width:300px;"
                                                                title=file_title
                                                            >
                                                                {file_path}
                                                            </div>
                                                        }.into_any()
                                                    } else {
                                                        view! { <span class="field-hint">"—"</span> }.into_any()
                                                    }}
                                                </td>
                                                <td>
                                                    <div class="stack" style="gap:4px;min-width:0;">
                                                        <div>
                                                            <StatusBadge tone=c_tone label=c_label />
                                                        </div>
                                                        {(!reason.is_empty()).then(|| view! {
                                                            <div class="field-hint">{reason}</div>
                                                        })}
                                                    </div>
                                                </td>
                                                <td>
                                                    <div class="flex wrap" style="gap:6px;">
                                                        <button
                                                            class="btn xs"
                                                            type="button"
                                                            disabled=move || !has_section || scanning_key.get().is_some()
                                                            on:click=move |_| {
                                                                spawn_local(run_single_scan(
                                                                    app,
                                                                    scanning_key,
                                                                    scan_callout,
                                                                    row_key.clone(),
                                                                    title_send.clone(),
                                                                    Some(sec_send.clone()),
                                                                    path_send.clone(),
                                                                    sec_map_send.clone(),
                                                                ));
                                                            }
                                                        >
                                                            {move || {
                                                                if scanning_key.get().as_deref() == Some(row_key_cmp.as_str()) {
                                                                    "Scanning..."
                                                                } else {
                                                                    "Scan Section"
                                                                }
                                                            }}
                                                        </button>
                                                        {has_cid.then(move || view! {
                                                            <button
                                                                class="btn xs"
                                                                type="button"
                                                                on:click=move |_| open_library_detail(app, cid_lib.clone())
                                                            >
                                                                "View in Library"
                                                            </button>
                                                        })}
                                                    </div>
                                                </td>
                                            </tr>
                                        }
                                    }).collect_view()}
                                </tbody>
                            </table>
                        </div>
                    </div>
                }
                .into_any()
            }}
        </div>
    }
}
