mod goals;
use crate::api::{
    arr_field, b_field, f_field, fetch_qbit_instances, fetch_qbit_ip_audit, fmt_fixed1, i_field,
    join_arr_str, qbit_freshness_visual, qbit_vpn_visual, s_field, spawn_req_cb, spawn_req_res,
    str_list, url_encode,
};
use crate::components::dom::{self as d, IconKind};
use crate::json_lite::{json, Value};
use crate::state::{
    canonical_mod_id, parse_module_status, AppState, LibraryTab, ModuleStatus, OpsTab, PipelineTab,
    Route, SettingsTab,
};
use crate::views::library::{is_catalog_module, ALL_MEDIA_FILTER};
use crate::views::qbit_drawers::{
    is_valid_qbit_api_key_fmt, render_instance_diag, render_ip_audit_card,
    render_path_verify_report, render_whitelist_badges,
};
use goals::Goal;
use leptos::prelude::*;

/// Temporary bridge while remaining view files migrate to `crate::components::dom`.
pub(crate) mod set_kit {
    use crate::components::dom::{self, IconKind};
    use crate::json_lite::Value;
    use leptos::prelude::*;

    pub fn badge_icon(tone: &'static str, label: String, icon: IconKind) -> AnyView {
        dom::badge_icon(tone, label, icon)
    }

    pub fn div_role(
        cls: &'static str,
        _style: &'static str,
        role: &'static str,
        aria_label: &'static str,
        kids: Vec<AnyView>,
    ) -> AnyView {
        dom::el_role(cls, role, aria_label.to_string(), false, kids)
    }

    pub fn span_ex(
        cls: &'static str,
        _style: &'static str,
        title: String,
        text: String,
    ) -> AnyView {
        dom::span_t_title(cls, title, text)
    }

    pub fn num_field(
        label: &'static str,
        min: &'static str,
        step: &'static str,
        ph: &'static str,
        sig: RwSignal<String>,
    ) -> AnyView {
        dom::num_field(label, min, step, ph, sig)
    }

    pub fn check_ex(
        label: &'static str,
        checked: Box<dyn Fn() -> bool + Send + Sync>,
        disabled: Box<dyn Fn() -> bool + Send + Sync>,
        on_change: Box<dyn Fn(bool)>,
    ) -> AnyView {
        dom::check_ex(label, checked, disabled, on_change)
    }

    pub fn select_ex(
        id: &'static str,
        cls: &'static str,
        _style: &'static str,
        val: Box<dyn Fn() -> String + Send + Sync>,
        on_change: Box<dyn Fn(String)>,
        opts: Box<dyn Fn() -> Vec<(String, String)> + Send + Sync>,
    ) -> AnyView {
        dom::select_ex(id, cls, "", val, on_change, opts)
    }

    pub fn btn_busy_lbl(
        cls: &'static str,
        idle: &'static str,
        busy_lbl: &'static str,
        busy: Box<dyn Fn() -> bool + Send + Sync>,
        on_click: Box<dyn Fn()>,
    ) -> AnyView {
        dom::btn_busy_lbl(cls, idle, busy_lbl, busy, on_click)
    }

    pub fn btn_busy_dis(
        cls: &'static str,
        idle: &'static str,
        busy_lbl: &'static str,
        busy: Box<dyn Fn() -> bool + Send + Sync>,
        disabled: Box<dyn Fn() -> bool + Send + Sync>,
        on_click: Box<dyn Fn()>,
    ) -> AnyView {
        dom::btn_busy_dis(cls, idle, busy_lbl, busy, disabled, on_click)
    }

    pub fn seg_btn(active: RwSignal<String>, val: &'static str, label: &'static str) -> AnyView {
        dom::seg_btn(active, val, label)
    }

    pub fn table_raw(
        headers: &'static [&'static str],
        _max_h: &'static str,
        rows: Vec<AnyView>,
    ) -> AnyView {
        dom::table_wrap(headers, "", rows)
    }

    pub(crate) fn sig_str(s: &str) -> RwSignal<String> {
        dom::sig_str(s)
    }

    pub(crate) fn sig_bool(v: bool) -> RwSignal<bool> {
        dom::sig_bool(v)
    }

    pub(crate) fn sig_vals() -> RwSignal<Vec<Value>> {
        dom::sig_vals()
    }

    pub(crate) fn sig_null() -> RwSignal<Value> {
        dom::sig_null()
    }
}

const MODULE_GROUPS: &[(&str, &str)] = &[
    ("catalog_acquisition", "Library & feeds"),
    ("discovery_and_signal", "Search, announcements & calendar"),
    ("transport_and_lifecycle", "Downloads, sharing & seeding"),
    ("post_import_ops", "Subtitles, files & collections"),
    ("policy_and_scoring", "Release rules & scoring"),
    (
        "requests_and_ops",
        "Requests, notifications & server features",
    ),
];

fn pct_of(done: i64, total: i64) -> f64 {
    if total <= 0 {
        0.0
    } else {
        ((done.max(0) as f64 / total as f64) * 100.0).clamp(0.0, 100.0)
    }
}

fn human_sidecar_policy(raw: &str) -> &'static str {
    match raw {
        "read_write" => "Read & Write",
        "read_only" => "Read-Only",
        "write_only" => "Write-Only",
        "disabled" => "Disabled",
        _ => "Default",
    }
}

#[inline(never)]
fn mod_matches_query(m: &Value, group_names: &[&str], q: &str) -> bool {
    if q.is_empty() {
        return true;
    }
    if q.eq_ignore_ascii_case(ALL_MEDIA_FILTER) {
        return is_catalog_module(module_id(m));
    }
    if module_id(m).eq_ignore_ascii_case(q)
        || group_names
            .iter()
            .any(|name| name.to_ascii_lowercase().contains(q))
    {
        return true;
    }
    for key in [
        "id",
        "name",
        "display_name",
        "description",
        "shared_foundation",
        "archetype",
    ] {
        if s_field(m, &[key]).to_ascii_lowercase().contains(q) {
            return true;
        }
    }
    for key in ["aliases", "upstream_projects", "supported_kinds"] {
        if arr_field(m, &[key])
            .iter()
            .filter_map(Value::as_str)
            .any(|s| s.to_ascii_lowercase().contains(q))
        {
            return true;
        }
    }
    false
}

struct EcoGroup {
    title: String,
    modules: Vec<(Value, ModuleStatus)>,
}

#[inline(never)]
fn merge_module_with_live(eco_mod: &Value, live_opt: Option<&Value>) -> Value {
    let mut merged = eco_mod.clone();
    if let (Some(dst), Some(src)) = (merged.as_object_mut(), live_opt.and_then(Value::as_object)) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    merged
}

fn module_id(row: &Value) -> &str {
    canonical_mod_id(s_field(row, &["id", "name"]))
}

#[inline(never)]
fn build_ecosystem_groups(eco: &Value, live_modules: &[Value], query: &str) -> Vec<EcoGroup> {
    let q = query.trim().to_ascii_lowercase();
    let arches = arr_field(eco, &["archetypes"]);
    let mut groups = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for a in arches {
        let slug = s_field(a, &["archetype"]);
        let heading = s_field(a, &["display_name"]);
        let title = MODULE_GROUPS
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(slug))
            .map_or(heading, |(_, label)| *label);
        let mut modules = Vec::new();
        for row in arr_field(a, &["modules"]) {
            let id = module_id(row);
            seen.insert(id);
            let live = live_modules
                .iter()
                .find(|m| module_id(m).eq_ignore_ascii_case(id));
            let m = merge_module_with_live(row, live);
            if mod_matches_query(&m, &[title, slug, heading], &q) {
                let st = parse_module_status(&m);
                modules.push((m, st));
            }
        }
        groups.push(EcoGroup {
            title: title.into(),
            modules,
        });
    }

    // The live service list can arrive before the catalog or contain a newer feature.
    // Always keep those controls reachable, even when group metadata is missing.
    for m in live_modules {
        if seen.iter().any(|id| id.eq_ignore_ascii_case(module_id(m))) {
            continue;
        }
        let slug = s_field(m, &["archetype"]);
        let title = MODULE_GROUPS
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(slug))
            .map_or("Other features", |(_, label)| *label);
        if !mod_matches_query(m, &[title, slug], &q) {
            continue;
        }
        let entry = (m.clone(), parse_module_status(m));
        if let Some(group) = groups.iter_mut().find(|group| group.title == title) {
            group.modules.push(entry);
        } else {
            groups.push(EcoGroup {
                title: title.into(),
                modules: vec![entry],
            });
        }
    }

    // Exact IDs from shortcuts take priority over text in group names and descriptions.
    if !q.is_empty()
        && groups
            .iter()
            .flat_map(|g| &g.modules)
            .any(|(m, _)| module_id(m).eq_ignore_ascii_case(&q))
    {
        for group in &mut groups {
            group
                .modules
                .retain(|(m, _)| module_id(m).eq_ignore_ascii_case(&q));
        }
    }
    groups
}

fn ptr_str(v: &Value, ptr: &str) -> String {
    v.pointer(ptr)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn ptr_i64_or(v: &Value, ptr: &str, fallback_key: &'static str) -> i64 {
    v.pointer(ptr)
        .and_then(Value::as_i64)
        .unwrap_or_else(|| i_field(v, &[fallback_key]))
}

/// A config save keeps every key it is not sent, so an emptied field is sent as null.
fn insert_or_clear(obj: &mut crate::json_lite::Map, key: &str, val: &str) {
    let val = if val.is_empty() {
        Value::Null
    } else {
        json!(val)
    };
    obj.insert(key.into(), val);
}

fn fetch_get_cb(app: AppState, path: String, on_ok: Box<dyn Fn(Value)>) {
    spawn_req_cb(app, "GET", path, None, None, "", on_ok);
}

fn fetch_get_sig(app: AppState, path: String, sig: RwSignal<Value>) {
    fetch_get_cb(
        app,
        path,
        Box::new(move |v| {
            let _ = sig.try_set(v);
        }),
    );
}

fn warn_banner_pre(prefix: &'static str, err: &str) -> AnyView {
    d::div_t("banner warn fs-12", crate::api::fmt_pre(prefix, err))
}

fn bool_badge(
    cond: bool,
    t_tone: &'static str,
    f_tone: &'static str,
    t_lbl: &'static str,
    f_lbl: &'static str,
) -> AnyView {
    d::status_badge(
        if cond { t_tone } else { f_tone },
        if cond { t_lbl } else { f_lbl }.to_string(),
    )
}

fn opt_title_div(
    app: AppState,
    val: String,
    empty_msg: &'static str,
    non_empty_cls: &'static str,
) -> AnyView {
    if val.is_empty() {
        d::div_t("field-hint", empty_msg.to_string())
    } else {
        let title = val.clone();
        crate::views::ops::div_safe_title(app, non_empty_cls, title, val)
    }
}

fn nav_btn(cls: &'static str, label: &'static str, app: AppState, route: Route) -> AnyView {
    d::btn_boxed(
        cls,
        label.to_string(),
        false,
        Box::new(move || app.navigate(route.clone())),
    )
}

fn nav_footer(cls: &'static str, label: &'static str, app: AppState, route: Route) -> AnyView {
    crate::components::dom::el1("mt-a", nav_btn(cls, label, app, route))
}

struct ReadinessMeter {
    title: &'static str,
    badge_tone: &'static str,
    badge_lbl: String,
    pct: f64,
    bar_tone: &'static str,
    now: i64,
    max: i64,
    hint: &'static str,
}

fn readiness_meter_tile(m: ReadinessMeter) -> AnyView {
    crate::components::dom::el3(
        "subbox stack",
        crate::components::dom::el2(
            "row",
            d::strong_t(m.title.to_string()),
            d::status_badge(m.badge_tone, m.badge_lbl),
        ),
        d::progress_bar(m.pct, "progress-track", m.bar_tone, m.now, m.max),
        d::div_t("field-hint", m.hint.to_string()),
    )
}

fn readiness_tile(
    title: &'static str,
    badge: AnyView,
    mut body: Vec<AnyView>,
    footer: AnyView,
) -> AnyView {
    let mut kids = Vec::with_capacity(body.len() + 2);
    kids.push(crate::components::dom::el2(
        "row",
        d::strong_t(title.to_string()),
        badge,
    ));
    kids.append(&mut body);
    kids.push(footer);
    d::el("subbox stack", kids)
}

#[inline(never)]
fn render_module_row(
    m: &Value,
    include_err: bool,
    mut right_kids: Vec<AnyView>,
) -> (String, AnyView) {
    let id = s_field(m, &["id", "name"]).to_string();
    let dn = s_field(m, &["display_name"]);
    let name = if dn.is_empty() { id.as_str() } else { dn };
    let key = canonical_mod_id(&id);
    let desc = s_field(m, &["description", "shared_foundation"]);
    let purpose = match key {
        "indexers" => "Search connected sites for releases.",
        "bt-external" => "Send torrents to qBittorrent or Transmission and track downloads.",
        "usenet" => "Download releases from a Usenet provider using NZB files.",
        "media-tv" => "Track series and find missing episodes or upgrades.",
        "media-movies" => "Find, download and organize movies.",
        "media-subtitles" => "Find subtitles for movies and episodes.",
        "media-feeds" => "Import videos and podcasts from feeds.",
        "media-music" => "Organize artists, albums and tracks.",
        "media-books" => "Organize books and audiobooks.",
        "media-illustrated" => "Organize comics and manga.",
        "cross-seed" => "Share files you already have on other trackers.",
        "guardian" => "Protect downloads that still need to seed or have linked library files.",
        "racer" => "Match tracker announcements in IRC chat to your download filters.",
        "transcode" => "Convert media files to other formats.",
        "integrity" => "Check for damaged or unreadable files.",
        "collections" => "Group titles into collections and sync them with Plex.",
        "policy-sync" => "Apply shared quality settings and release preferences.",
        "requests" => "Let people request movies or TV seasons and report playback problems.",
        "retention" => "Review older titles for cleanup using watch history and seeding rules.",
        "notifications" => "Send alerts about downloads, requests and other activity.",
        "live-tv" => "Watch live channels and browse the program guide.",
        "horizon" => "Track upcoming premieres and new releases.",
        "media-server" => "Stream files directly from your library.",
        "plex" => "Sync your Plex library and see what’s playing.",
        "web" => "Run this dashboard and connect other apps to Monarr.",
        "mcp" => "Let an assistant use Monarr tools with the permissions you grant.",
        "swarm" => "Share files with trusted peers in a private group.",
        _ => desc,
    };
    let mut body = vec![d::strong_t(name.to_owned())];
    if !purpose.is_empty() {
        body.push(d::div_t("field-hint", purpose.to_owned()));
    }
    if m["operationally_qualified"].as_bool() == Some(false) {
        let caution = match key {
            "usenet" => {
                "Experimental. Archive extraction and repair have limited support. Restart Monarr after changing server settings."
            }
            "media-music" | "media-books" | "media-illustrated" => {
                "Preview only. Automatic downloads are off."
            }
            "retention" => "Cleanup moves are reversible. Permanent deletion is off.",
            "media-feeds" => "Scheduled cleanup only previews what would be removed.",
            "swarm" => "Preview only. Some features are still in development.",
            _ => match s_field(m, &["qualification_note"]) {
                "" => "Preview only.",
                note => note,
            },
        };
        body.push(d::div_t("field-hint fg-warn", caution.to_owned()));
    }
    if b_field(m, &["restart_required"]) && key != "swarm" {
        body.push(d::div_s(
            "field-hint fg-warn",
            "Restart Monarr to apply changes.",
        ));
    }
    let err = s_field(m, &["last_error"]);
    if include_err && !err.is_empty() {
        body.push(d::div_t("field-hint fg-danger", err.to_owned()));
    }

    let mut details = vec![d::div_t("mono", crate::api::fmt_pre("Module ID · ", &id))];
    for (field, label) in [
        ("aliases", "Other names · "),
        ("upstream_projects", "Related projects · "),
        ("restart_triggers", "Restart after changing · "),
    ] {
        let values = join_arr_str(m, field);
        if !values.is_empty() {
            details.push(d::div_t("", crate::api::fmt_pre(label, &values)));
        }
    }
    let qualification = s_field(m, &["qualification_status"]);
    if !qualification.is_empty() {
        details.push(d::div_t(
            "mono",
            crate::api::fmt_pre("Qualification · ", qualification),
        ));
    }
    for field in ["description", "qualification_note", "lifecycle_note"] {
        let value = s_field(m, &[field]);
        if !value.is_empty() && value != purpose {
            details.push(d::div_t("", value.to_owned()));
        }
    }
    right_kids.push(d::details_box(
        "setup-paths field-hint mw-0",
        "",
        d::text("Technical details"),
        vec![d::el("stack g-4", details)],
    ));
    body.push(d::el("row g-6", right_kids));
    (id, d::el("subbox stack g-4 brk-word", body))
}

fn module_block(m: &Value, st: ModuleStatus, locked: bool) -> Option<String> {
    let enabled = m.get("enabled").and_then(Value::as_bool);
    let id = canonical_mod_id(s_field(m, &["id"]));
    if st == ModuleStatus::NotCompiled {
        Some("Not included in this build".into())
    } else if id == "swarm" {
        let value = if enabled == Some(true) {
            "false"
        } else {
            "true"
        };
        Some(format!("Restart required. Set swarm = {value} under [modules] in monarr.toml, then restart Monarr."))
    } else if id == "web" || b_field(m, &["stop_requires_daemon_shutdown"]) {
        Some("Web keeps this console available and must stay on.".into())
    } else if m.get("runtime_toggleable").and_then(Value::as_bool) != Some(true)
        || enabled.is_none()
    {
        Some("Runtime control unavailable".into())
    } else if locked {
        Some("Read-only access".into())
    } else if matches!(st, ModuleStatus::Starting | ModuleStatus::Stopping) {
        Some("Waiting for state change".into())
    } else if enabled == Some(false)
        && m.get("dependency_satisfied").and_then(Value::as_bool) == Some(false)
    {
        Some(format!(
            "Enable dependencies first · {}",
            join_arr_str(m, "blocked_dependencies")
        ))
    } else {
        None
    }
}

pub(crate) fn refresh_modules(app: AppState) {
    if app.module_change.get_untracked().is_some() {
        return;
    }
    app.module_epoch.update(|e| *e += 1);
    let epoch = app.module_epoch.get_untracked();
    spawn_req_res(
        "GET",
        "/api/v1/modules".into(),
        None,
        Box::new(move |res| {
            if app.module_epoch.try_get_untracked() != Some(epoch) {
                return;
            }
            match res {
                Ok(v) => app.modules.set(arr_field(&v, &["modules"]).to_vec()),
                Err(e) => app.toast("danger", format!("Module refresh failed · {e}")),
            }
        }),
    );
}

pub(crate) fn runtime_locked(status: &Value) -> bool {
    status
        .get("runtime_mutations_locked")
        .and_then(Value::as_bool)
        != Some(false)
        || ["mutations_locked", "shadow_read_only", "read_only"]
            .iter()
            .any(|k| b_field(status, &[*k]))
}

pub(crate) fn module_actions(app: AppState, m: &Value, st: ModuleStatus) -> AnyView {
    fn module_name(row: &Value) -> &str {
        match s_field(row, &["display_name"]) {
            "" => s_field(row, &["id", "name"]),
            name => name,
        }
    }

    let id = s_field(m, &["id", "name"]).to_string();
    let enabled = b_field(m, &["enabled"]);
    let locked = !app.auth.get().is_admin || app.status.with(runtime_locked);
    let mut kids = Vec::new();
    if st != ModuleStatus::NotCompiled {
        let label = if st == ModuleStatus::Degraded {
            "Running with issues"
        } else {
            st.label()
        };
        kids.push(d::status_badge(st.badge_tone(), label.to_owned()));
    }
    let blocked = str_list(m, "blocked_dependencies");
    let mut required = str_list(m, "dependencies");
    for dep in &blocked {
        if !required.contains(dep) {
            required.push(dep.clone());
        }
    }
    for dep in required {
        let name = app.modules.with_untracked(|rows| {
            rows.iter()
                .find(|r| canonical_mod_id(s_field(r, &["id", "name"])) == canonical_mod_id(&dep))
                .map(module_name)
                .unwrap_or(&dep)
                .to_owned()
        });
        if blocked.contains(&dep) {
            kids.push(d::div_t(
                "field-hint fg-warn",
                format!("Requires {name} to be running."),
            ));
        } else {
            kids.push(d::div_t("field-hint", format!("Requires {name}.")));
        }
    }
    if let Some(reason) = module_block(m, st, locked) {
        if blocked.is_empty() || !reason.starts_with("Enable dependencies first") {
            kids.push(d::span_t("field-hint", reason));
        }
    } else {
        let name = module_name(m).to_owned();
        let impacted = app.modules.with_untracked(|rows| {
            rows.iter()
                .filter(|row| {
                    b_field(row, &["enabled"])
                        && str_list(row, "dependencies")
                            .iter()
                            .any(|d| canonical_mod_id(d) == canonical_mod_id(&id))
                })
                .map(module_name)
                .collect::<Vec<_>>()
                .join(", ")
        });
        let warning = if !enabled {
            String::new()
        } else if canonical_mod_id(&id) == "mcp" {
            "This disconnects MCP tools.".into()
        } else if canonical_mod_id(&id) == "bt-external" {
            "External torrent access, Cross-Seed and Guardian may stop working.".into()
        } else if !impacted.is_empty() {
            format!("May interrupt {impacted}.")
        } else {
            "No other modules were found that require this service.".into()
        };
        let target = id.clone();
        let action = if enabled { "Disable" } else { "Enable" };
        let label = format!("{action} {name}");
        kids.push(view! {
            <button type="button" class="btn xs" aria-label=label
                disabled=move || app.module_change.get().is_some()
                on:click=move |_| {
                    if app.module_change.get_untracked().is_some() || !app.auth.get_untracked().is_admin
                        || app.status.with_untracked(runtime_locked) { return; }
                    if enabled {
                        let key = target.clone();
                        app.danger_confirm.set(Some(crate::state::DangerConfirmReq {
                            title: format!("Disable {name}?"),
                            subtitle: "This stops the service immediately.".into(),
                            blast_summary: warning.clone(),
                            confirm_label: "Disable Module".to_string(),
                            ack_label: Some("I understand disabling this module stops its active service.".to_string()),
                            endpoint: crate::api::fmt_wrap("/api/v1/modules/", &url_encode(&key), "/toggle"),
                            method: "POST".to_string(),
                            payload: json!({ "enabled": false }),
                            on_done_msg: format!("{name} disabled"),
                        }));
                        return;
                    }
                    let key = target.clone();
                    app.module_change.set(Some(key.clone()));
                    app.module_feedback.set(None);
                    app.module_epoch.update(|e| *e += 1);
                    let epoch = app.module_epoch.get_untracked();
                    wasm_bindgen_futures::spawn_local(async move {
                        let url = crate::api::fmt_wrap("/api/v1/modules/", &url_encode(&key), "/toggle");
                        let update = crate::api::api_post(&url, json!({"enabled": !enabled})).await;
                        let fresh = crate::api::api_get("/api/v1/modules").await;
                        if app.module_epoch.try_get_untracked() != Some(epoch) { return; }
                        let mut error = update.err().map(|e| e.to_string());
                        if let Ok(v) = fresh {
                            let rows = arr_field(&v, &["modules"]);
                            if !rows.iter().any(|r| s_field(r, &["id"]) == key && r["enabled"].as_bool() == Some(!enabled)) {
                                error.get_or_insert_with(|| "Server did not confirm this change. Refresh to check.".to_string());
                            }
                            let _ = app.modules.try_set(rows.to_vec());
                        } else {
                            error = Some("Unable to verify the new state. Refresh before retrying.".into());
                        }
                        let _ = app.module_feedback.try_set(error.map(|e| (key,e)));
                        let _ = app.module_change.try_set(None);
                        fetch_get_sig(app, "/api/v1/status".into(), app.status);
                    });
                }>{action}</button>
        }.into_any());
    }
    kids.push(d::dyn_v(move || {
        if app.module_change.get().as_ref() == Some(&id) {
            crate::components::dom::span_s("field-hint", "Checking…")
        } else if let Some((_, msg)) = app.module_feedback.get().filter(|(k, _)| k == &id) {
            d::div_t("field-hint fg-danger", msg)
        } else {
            d::empty()
        }
    }));
    d::el("module-actions flex wrap g-6", kids)
}

#[inline(never)]
fn render_module_card(app: AppState, m: Value, st: ModuleStatus) -> AnyView {
    render_module_row(&m, true, vec![module_actions(app, &m, st)]).1
}

fn app_endpoint_hint(a: &Value) -> String {
    let url = s_field(a, &["url"]);
    if !url.is_empty() {
        return url.to_string();
    }
    let port = i_field(a, &["port"]);
    let ping = s_field(a, &["ping_path"]);
    if port > 0 {
        crate::api::sbuf!("localhost:", port, ping)
    } else if !ping.is_empty() {
        ping.to_string()
    } else {
        "Local probe".to_string()
    }
}

fn render_arr_app_card(a: Value, online: bool) -> AnyView {
    let name = s_field(&a, &["name", "kind"]).to_string();
    let endpoint = app_endpoint_hint(&a);
    let version = s_field(&a, &["version"]).to_string();
    let configured = b_field(&a, &["configured"]);

    let mut top = vec![d::strong_t(name)];
    if online && !version.is_empty() {
        top.push(d::span_t("badge mono", version));
    }
    if configured {
        top.push(crate::components::dom::span_s("badge accent", "Configured"));
    }
    let right = if online {
        crate::components::dom::badge_s("ok", "Online")
    } else {
        crate::components::dom::span_s("badge", "Offline")
    };
    crate::components::dom::el2(
        "subbox row",
        crate::components::dom::el2(
            "mw-0 f-1",
            d::el("flex wrap g-6", top),
            d::div_t("field-hint mono trunc sensitive-text", endpoint),
        ),
        right,
    )
}

#[derive(Debug, Default, PartialEq, Eq)]
struct RootFoldersSummary {
    media_roots: Vec<String>,
    download_roots: Vec<String>,
    import_mode: String,
}

impl RootFoldersSummary {
    fn ready(&self) -> bool {
        !self.media_roots.is_empty() && !self.download_roots.is_empty()
    }
}

fn summarize_root_folders(cfg: &Value) -> RootFoldersSummary {
    let Some(storage) = cfg.get("storage") else {
        return RootFoldersSummary::default();
    };
    let import_mode = {
        let raw = s_field(storage, &["import_mode"]).trim();
        if raw.is_empty() {
            "hardlink_or_copy".to_string()
        } else {
            raw.to_string()
        }
    };
    RootFoldersSummary {
        media_roots: str_list(storage, "media_roots"),
        download_roots: str_list(storage, "download_roots"),
        import_mode,
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct DownloadClientsSummary {
    qbit_configured: usize,
    transmission_configured: usize,
    usenet_servers: usize,
    swarm_active: bool,
}

impl DownloadClientsSummary {
    fn total_configured(&self) -> usize {
        self.qbit_configured
            + self.transmission_configured
            + self.usenet_servers
            + usize::from(self.swarm_active)
    }
}

fn summarize_download_clients(
    cfg: &Value,
    qbit_snaps: &[Value],
    swarm_active: bool,
) -> DownloadClientsSummary {
    let qbit_configured = collect_cfg_qbit_instances(cfg).len().max(qbit_snaps.len());
    let mut transmission_configured = 0usize;
    if let Some(clients) = cfg.get("clients") {
        if clients
            .get("transmission")
            .is_some_and(|t| t.is_object() && !s_field(t, &["url"]).trim().is_empty())
        {
            transmission_configured += 1;
        }
        transmission_configured += arr_field(clients, &["transmission_instances"])
            .iter()
            .filter(|t| t.is_object() && !s_field(t, &["url"]).trim().is_empty())
            .count();
    }
    let usenet_servers = cfg
        .get("usenet")
        .map(|u| {
            arr_field(u, &["servers"])
                .iter()
                .filter(|s| !s_field(s, &["host"]).trim().is_empty())
                .count()
        })
        .unwrap_or(0);
    DownloadClientsSummary {
        qbit_configured,
        transmission_configured,
        usenet_servers,
        swarm_active,
    }
}

#[derive(Clone, Copy)]
struct SetupChecks {
    connect: RwSignal<bool>,
    connection_open: RwSignal<bool>,
    choice: RwSignal<String>,
    client: RwSignal<String>,
    routing: RwSignal<Value>,
    swarm: RwSignal<Value>,
}

fn render_readiness_section(
    app: AppState,
    ob: Value,
    cfg: &Value,
    qbit_snaps: &[Value],
    optional_open: RwSignal<bool>,
    checks: SetupChecks,
) -> AnyView {
    let safety = ob.get("safety").cloned().unwrap_or(Value::Null);
    let vault = ob.get("vault").cloned().unwrap_or(Value::Null);
    let indexers = ob.get("indexers").cloned().unwrap_or(Value::Null);
    let metadata = ob.get("metadata").cloned().unwrap_or(Value::Null);
    let plex = ob.get("plex").cloned().unwrap_or(Value::Null);
    let email = ob.get("email").cloned().unwrap_or(Value::Null);
    let irc = ob.get("irc").cloned().unwrap_or(Value::Null);
    let irc_bridge = ob.get("irc_bridge").cloned().unwrap_or(Value::Null);
    let assistant = ob.get("assistant").cloned().unwrap_or(Value::Null);

    let cfg_ready = cfg.is_object();
    let roots = summarize_root_folders(cfg);
    let qbit_active = app.module_active("bt-external");
    let fleet_error = qbit_active && app.qbit_fleet_error.get().is_some();
    let clients = summarize_download_clients(
        cfg,
        if qbit_active && !fleet_error {
            qbit_snaps
        } else {
            &[]
        },
        app.module_active("swarm"),
    );

    let lock_mut = b_field(&safety, &["lock_runtime_mutations"]);
    let guardian_dry = b_field(&safety, &["guardian_dry_run"]);
    let qbit_ro = b_field(&safety, &["qbit_read_only"]);
    let qbit_cats = str_list(&safety, "qbit_allowed_write_categories");
    let racer_listen = b_field(&safety, &["racer_listen_only"]);
    let blocked_chans = str_list(&safety, "blocked_outbound_channels");
    let dkim_req = b_field(&safety, &["require_dkim_or_spf_pass"]);

    let credentials = arr_field(&vault, &["secrets"]);
    let visible = credentials.iter().filter(|s| !b_field(s, &["alias_only"]));
    let configured = visible
        .clone()
        .filter(|s| b_field(s, &["configured"]))
        .count();
    let verified = visible
        .clone()
        .filter(|s| s_field(s, &["status"]) == "verified")
        .count();
    let attention: Vec<_> = visible
        .filter(|s| s_field(s, &["status"]) == "attention")
        .collect();

    let idx_enabled = arr_field(&indexers, &["items"])
        .iter()
        .filter(|item| b_field(item, &["enabled"]))
        .count();
    let checked = goals::checked_source(&indexers);
    let idx_ready = app.module_active("indexers") && checked.is_some();
    let idx_total = i_field(&indexers, &["total_count"]);
    let btn_native = b_field(&indexers, &["btn_native"]);
    let ptp_native = b_field(&indexers, &["ptp_native"]);
    let dup_prowlarr = b_field(&indexers, &["duplicate_prowlarr_detected"]);

    let meta_saved = b_field(&metadata, &["tmdb_configured", "ready"]);
    let meta_ready = meta_saved
        && credentials.iter().any(|c| {
            s_field(c, &["key"]) == "media.tmdb_api_key" && s_field(c, &["status"]) == "verified"
        });
    let poster_pct = f_field(&metadata, &["poster_coverage_pct"]).clamp(0.0, 100.0);
    let fanart_pct = f_field(&metadata, &["fanart_coverage_pct"]).clamp(0.0, 100.0);
    let meta_total = i_field(&metadata, &["total_items"]);
    let miss_ext = i_field(&metadata, &["missing_external_ids"]);
    let miss_poster = i_field(&metadata, &["missing_poster"]);
    let miss_fanart = i_field(&metadata, &["missing_fanart"]);
    let miss_overview = i_field(&metadata, &["missing_overview"]);
    let sidecar_lbl = human_sidecar_policy(s_field(&metadata, &["sidecar_policy"]));

    let plex_conn = b_field(&plex, &["connected"]);
    let plex_cfg = b_field(&plex, &["configured"]);
    let plex_name = s_field(&plex, &["server_name"]).to_string();
    let plex_sections = i_field(&plex, &["sections_count"]);
    let plex_synced = i_field(&plex, &["items_synced"]);

    let email_ready = b_field(&email, &["ready"]);
    let email_cfg = email.get("config").cloned().unwrap_or(Value::Null);
    let email_addr = s_field(&email_cfg, &["address"]).to_string();
    let email_mode = s_field(&email_cfg, &["mode"]).to_string();

    let irc_mod = b_field(&irc, &["module_enabled"]);
    let irc_conn = b_field(&irc, &["ready"])
        || irc
            .pointer("/snapshot/networks")
            .and_then(Value::as_array)
            .is_some_and(|nets| nets.iter().any(|n| b_field(n, &["connected"])));
    let bridge_ready = b_field(&irc_bridge, &["ready"]);

    let builtin = ptr_str(&assistant, "/health/backend") == "builtin";
    let ai_ready = b_field(&assistant, &["ready"]);
    let ai_url = s_field(&assistant, &["url"]).to_string();
    let ai_err = ptr_str(&assistant, "/health/error");

    let goal = goals::current(app, checks.choice);
    let selected = checks.client.get();
    let routing = checks.routing.get();
    let swarm = checks.swarm.get();
    let frozen = b_field(&swarm, &["cryo_active"]);
    let locked = lock_mut || app.status.with(runtime_locked);
    let mut probe = goals::probe(
        goal,
        &selected,
        arr_field(&routing, &["clients"]),
        if qbit_active && !fleet_error {
            qbit_snaps
        } else {
            &[]
        },
        locked,
    );
    if goal.private() {
        probe.ready &= clients.swarm_active
            && !frozen
            && swarm.get("cryo_active").and_then(Value::as_bool) == Some(false);
        if goal == Goal::Share {
            probe.ready &= b_field(&swarm, &["peer_transport_available"]);
        }
    }
    let roots_ok = goals::folders_ready(&ob, goal);
    let clients_ok = probe.ready;
    let (done, total, hint) = goal.meter(roots_ok, clients_ok, idx_ready, meta_ready);
    let meter = readiness_meter_tile(ReadinessMeter {
        title: "Setup progress",
        badge_tone: if done == total { "ok" } else { "info" },
        badge_lbl: if total == 1 {
            if done == 1 { "Ready" } else { "One step left" }.into()
        } else {
            crate::api::sbuf!(done, " of ", total, " steps complete")
        },
        pct: pct_of(done, total),
        bar_tone: if done == total { "ok" } else { "accent" },
        now: done,
        max: total,
        hint,
    });

    let blocked_chans_empty = blocked_chans.is_empty();
    let blocked_view = if blocked_chans_empty {
        crate::components::dom::div_s("field-hint", "Blocked Outbound Channels: 0")
    } else {
        let cnt = blocked_chans.len();
        d::details_box(
            "debug-raw mt-0",
            "",
            d::text_s(crate::api::fmt_wrap(
                "Blocked Outbound Channels (",
                &(cnt),
                ")",
            )),
            vec![d::el(
                "flex wrap mt-6",
                blocked_chans
                    .into_iter()
                    .map(|ch| d::span_t("badge warn mono sensitive-text", ch))
                    .collect(),
            )],
        )
    };

    let safety_box = crate::components::dom::el2(
        "subbox stack",
        crate::components::dom::el2(
            "row",
            crate::components::dom::el2(
                "flex",
                d::icon(IconKind::Shield, 15),
                crate::components::dom::strong_cls_s("fs-13", "Safety settings"),
            ),
            crate::components::dom::el4(
                "flex wrap",
                d::badge_icon(
                    if lock_mut { "warn" } else { "ok" },
                    if lock_mut {
                        "Runtime changes locked"
                    } else {
                        "Runtime changes allowed"
                    }
                    .to_string(),
                    if lock_mut {
                        IconKind::Lock
                    } else {
                        IconKind::Check
                    },
                ),
                bool_badge(
                    guardian_dry,
                    "info",
                    "warn",
                    "Guardian Dry-Run",
                    "Guardian Live",
                ),
                if clients.qbit_configured == 0 {
                    d::empty()
                } else {
                    d::status_badge(
                        if qbit_ro { "info" } else { "accent" },
                        if qbit_ro {
                            "qBit Read-Only".to_string()
                        } else if qbit_cats.is_empty() {
                            "qBit Live".to_string()
                        } else {
                            crate::api::fmt_wrap(
                                "qBit writes limited to ",
                                &(qbit_cats.len()),
                                " categories",
                            )
                        },
                    )
                },
                bool_badge(
                    racer_listen,
                    "info",
                    "warn",
                    "Racer Listen-Only",
                    "Racer Live",
                ),
            ),
        ),
        d::el2(
            "flex wrap",
            blocked_view,
            bool_badge(
                dkim_req,
                "ok",
                "warn",
                "DKIM/SPF Enforced",
                "DKIM/SPF Relaxed",
            ),
        ),
    );

    // An unused integration is not an incomplete setup step.
    let vault_badge = if !attention.is_empty() {
        crate::components::dom::badge_s("warn", "Needs attention")
    } else if verified > 0 && verified == configured {
        crate::components::dom::badge_s("ok", "Verified")
    } else {
        d::span_t(
            "badge",
            if configured > 0 { "Saved" } else { "Empty" }.into(),
        )
    };
    let links = attention
        .iter()
        .map(|s| {
            let key = s_field(s, &["key"]).to_owned();
            let label = s_field(s, &["label", "key"]).to_owned();
            d::btn_s("chip sensitive-text", label, move || {
                crate::views::settings::open_vault(app, &key)
            })
        })
        .collect();
    let vault_tile = readiness_tile(
        "Saved credentials",
        vault_badge,
        vec![
            d::div_t(
                "field-hint",
                crate::api::sbuf!(
                    configured,
                    " configured · ",
                    verified,
                    " verified · ",
                    attention.len(),
                    " need attention"
                ),
            ),
            d::el("flex wrap", links),
        ],
        nav_footer(
            "btn xs primary",
            "Open Secrets Vault",
            app,
            Route::Settings(SettingsTab::Vault),
        ),
    );

    let mut root_preview: Vec<AnyView> = roots
        .media_roots
        .iter()
        .map(|p| {
            d::span_t(
                "mono sensitive-text setup-path",
                crate::api::fmt_pre("Library · ", p),
            )
        })
        .collect();
    if goal != Goal::Browse {
        root_preview.extend(roots.download_roots.iter().map(|p| {
            d::span_t(
                "mono sensitive-text setup-path",
                crate::api::fmt_pre("Downloads · ", p),
            )
        }));
    }
    let roots_tile = readiness_tile(
        "Library folders",
        d::status_badge(
            if roots_ok {
                "ok"
            } else if !cfg_ready {
                "info"
            } else {
                "warn"
            },
            if roots_ok {
                "Readable".into()
            } else if !cfg_ready {
                "Loading".to_string()
            } else {
                "Check folders".to_string()
            },
        ),
        vec![
            d::div_t(
                "field-hint",
                if !cfg_ready {
                    "Loading folders…".to_string()
                } else if ob.get("folders").is_none_or(Value::is_null) {
                    "Could not check access. Check the mounts and refresh.".into()
                } else if goal == Goal::Browse {
                    if roots_ok {
                        "Monarr can read your library folders."
                    } else {
                        "Check that the library folders exist and Monarr can open them."
                    }
                    .into()
                } else if roots_ok {
                    format!(
                        "All library and download folders opened. Import mode is {}.",
                        roots.import_mode.replace('_', " ")
                    )
                } else if roots.ready() {
                    "Monarr could not open every folder. Check mounts and permissions.".into()
                } else {
                    "Set media_roots and download_roots under [storage] in monarr.toml.".into()
                },
            ),
            if app.incognito.get() {
                d::div_s("field-hint", "Folder paths are hidden in Private mode.")
            } else if root_preview.is_empty() {
                d::empty()
            } else {
                view! { <details class="setup-paths" id="setup-folders" open=!roots_ok>
                    <summary>"Folder paths"</summary>
                    {root_preview}
                </details> }
                .into_any()
            },
        ],
        if goal == Goal::Browse && roots_ok {
            nav_footer(
                "btn sm primary",
                "Open Library",
                app,
                Route::Library(LibraryTab::All),
            )
        } else if !roots_ok {
            d::details_box(
                "mt-a",
                "",
                "How to fix folder access".into_any(),
                vec![d::p_s(
                    "field-hint",
                    if goal == Goal::Browse {
                        "Check media_roots under [storage] in monarr.toml. In Docker, use paths inside the container. Restart after editing, then refresh this check."
                    } else {
                        "Check media_roots and download_roots under [storage] in monarr.toml. In Docker, use paths inside the container. Restart after editing, then refresh this check."
                    },
                )],
            )
        } else {
            d::empty()
        },
    );

    let (tone, status, hint) = if clients_ok {
        if goal == Goal::Stage && !probe.answered {
            (
                "ok",
                "Local staging ready",
                "Files can wait here without connecting to peers.",
            )
        } else if goal == Goal::Monitor {
            (
                "ok",
                "Connected",
                "You can follow progress without changing downloads.",
            )
        } else {
            (
                "ok",
                "Connected",
                "The selected client responded and permits changes.",
            )
        }
    } else if goal.private() && !clients.swarm_active {
        (
            "warn",
            "Disabled",
            "Set swarm = true under [modules] in monarr.toml and restart Monarr.",
        )
    } else if goal.private() && frozen {
        (
            "warn",
            "Sharing frozen",
            "Lift the hold in Mycelium before continuing.",
        )
    } else if locked && goal != Goal::Monitor {
        (
            "warn",
            "Changes locked",
            "Review Safety settings. You can still monitor downloads.",
        )
    } else if goal == Goal::Share && probe.staging && !probe.answered {
        (
            "warn",
            "Peers unavailable",
            "Private torrents can wait locally. Check your connection in Mycelium.",
        )
    } else if routing.is_null() || (goal.private() && swarm.is_null()) {
        ("info", "Checking", "Waiting for the client check…")
    } else if probe.offline {
        (
            "warn",
            "Check connection",
            "Check the client address and credentials. Refresh to check again.",
        )
    } else if probe.answered && !goal.private() {
        (
            "warn",
            "Read-only",
            "You can view the queue. Choose Monitor existing downloads, or ask the server admin to allow changes in Setup.",
        )
    } else if selected == "transmission" {
        ("info","Check Transmission","Check [clients.transmission] in monarr.toml. Restart after editing, then refresh the connection check.")
    } else if selected == "usenet" {
        ("info","Check Usenet","Enable usenet under [modules] and configure a provider under [[usenet.servers]] in monarr.toml. Restart after editing.")
    } else if !qbit_active && (selected == "qbittorrent" || clients.total_configured() == 0) {
        ("info","Downloads off","Open Modules and services below and enable external download clients to connect qBittorrent.")
    } else if (selected == "qbittorrent" && clients.qbit_configured == 0 && !fleet_error)
        || (clients.total_configured() == 0 && !fleet_error)
    {
        ("warn","Not set up","Connect qBittorrent here, or choose Transmission or Usenet above for setup instructions.")
    } else {
        (
            "info",
            "Unverified",
            "Check the selected client in Transfers, then refresh Setup.",
        )
    };
    let mut info = Vec::new();
    if !goal.private() {
        info.push(d::el2(
            "field",
            d::label_for("setup-client", "Check a connection".into()),
            d::select_ex(
                "setup-client",
                "select",
                "",
                Box::new(move || checks.client.get()),
                Box::new(move |new| checks.client.set(new)),
                Box::new(|| {
                    [
                        ("any", "Any download client"),
                        ("qbittorrent", "qBittorrent"),
                        ("transmission", "Transmission"),
                        ("usenet", "Usenet"),
                    ]
                    .map(|(v, l)| (v.into(), l.into()))
                    .into()
                }),
            ),
        ));
    }
    if !probe.checked.is_empty() {
        info.push(d::div_t("field-hint", probe.checked.join(" · ")));
    }
    info.push(d::div_t("field-hint", hint.into()));
    let clients_tile = readiness_tile(
        if goal.private() {
            "Mycelium"
        } else {
            "Download client"
        },
        d::status_badge(tone, status.into()),
        info,
        if !clients_ok
            && !goal.private()
            && qbit_active
            && !locked
            && matches!(selected.as_str(), "any" | "qbittorrent")
        {
            let new = clients.qbit_configured == 0 && !fleet_error && cfg_ready;
            d::el1(
                "mt-a",
                d::btn(
                    if roots_ok { "btn sm primary" } else { "btn sm" },
                    if new {
                        "Connect qBittorrent"
                    } else {
                        "Check qBittorrent settings"
                    },
                    move || {
                        open_setup_section("setup-downloads");
                        if new {
                            checks.connect.set(true);
                        }
                    },
                ),
            )
        } else if goal.private() && !clients_ok && clients.swarm_active {
            nav_footer(
                "btn xs",
                "Open Mycelium",
                app,
                Route::Pipeline(PipelineTab::Swarm),
            )
        } else if !clients_ok {
            d::empty()
        } else {
            nav_footer(
                if goal == Goal::Download {
                    "btn xs"
                } else {
                    "btn sm primary"
                },
                "Open Transfers",
                app,
                Route::Pipeline(PipelineTab::Transfers),
            )
        },
    );

    let mut idx_body = vec![d::div_t(
        "field-hint",
        if idx_total == 0 {
            "Add a source to search for releases.".into()
        } else {
            format!("{idx_enabled} of {idx_total} sources enabled")
        },
    )];
    if let Some(source) = checked.filter(|_| idx_ready) {
        let name = if app.incognito.get() {
            "A source"
        } else {
            s_field(source, &["name"])
        };
        let at = source
            .pointer("/stats/lastSuccessAt")
            .and_then(Value::as_str)
            .unwrap_or("");
        idx_body.push(d::div_t(
            "field-hint",
            format!(
                "{name} last responded at {}",
                crate::api::format_local_time_parts(at).1
            ),
        ));
    } else if idx_enabled > 0 {
        idx_body.push(d::div_s(
            "field-hint",
            "Enable Indexers and test a source to confirm that it responds.",
        ));
    }
    if btn_native || ptp_native {
        let mut badges = Vec::new();
        if btn_native {
            badges.push(d::badge_s("info", "BTN"));
        }
        if ptp_native {
            badges.push(d::badge_s("info", "PTP"));
        }
        idx_body.push(d::el("flex wrap", badges));
    }
    if dup_prowlarr {
        idx_body.push(crate::components::dom::el1(
            "banner warn p-7-10 fs-12",
            crate::components::dom::span_s(
                "",
                "Duplicate Prowlarr indexers detected alongside native sources.",
            ),
        ));
    }
    let idx_tile = readiness_tile(
        "Search sources",
        bool_badge(
            idx_ready,
            "ok",
            "warn",
            "Response recorded",
            if idx_enabled > 0 {
                "Test needed"
            } else {
                "None enabled"
            },
        ),
        idx_body,
        nav_footer(
            "btn xs",
            "Open search sources",
            app,
            Route::Settings(SettingsTab::Indexers),
        ),
    );

    let meta_bars: Vec<AnyView> = [
        ("Posters", poster_pct, "ok"),
        ("Fanart", fanart_pct, "info"),
    ]
    .into_iter()
    .flat_map(|(lbl, pct, tone)| {
        [
            crate::components::dom::el2(
                "row fs-12",
                d::span_t("field-hint", lbl.to_string()),
                d::span_t("mono", crate::api::fmt_suf(&(fmt_fixed1(pct)), "%")),
            ),
            crate::views::ops::progress_bar_aria(
                pct,
                "progress-track",
                tone,
                pct.round() as i64,
                100,
                lbl,
            ),
        ]
    })
    .collect();
    let meta_tile = readiness_tile(
        "Titles and artwork",
        bool_badge(
            meta_ready,
            "info",
            "warn",
            "TMDB verified",
            if meta_saved {
                "TMDB key saved · test needed"
            } else {
                "TMDB key missing"
            },
        ),
        vec![
            d::p_s(
                "field-hint",
                if meta_ready {
                    "Monarr can look up movie and series details."
                } else {
                    "Monarr uses The Movie Database (TMDB) to find titles and posters."
                },
            ),
            if meta_total == 0 {
                d::empty()
            } else {
                d::details_box(
                    "debug-raw",
                    "",
                    d::text("Artwork coverage"),
                    vec![
                        d::el("stack g-6", meta_bars),
                        d::div_t(
                            "field-hint",
                            crate::api::sbuf!(
                                meta_total,
                                " items · missing ",
                                miss_ext,
                                " IDs, ",
                                miss_poster,
                                " posters, ",
                                miss_fanart,
                                " fanart, ",
                                miss_overview,
                                " overviews"
                            ),
                        ),
                        d::span_t(
                            "badge",
                            crate::api::fmt_pre("Metadata files · ", &(sidecar_lbl)),
                        ),
                    ],
                )
            },
        ],
        crate::components::dom::el1(
            "row mt-a",
            if meta_ready {
                nav_btn(
                    "btn xs",
                    "Open Library",
                    app,
                    Route::Library(LibraryTab::All),
                )
            } else {
                d::btn(
                    "btn xs",
                    if meta_saved {
                        "Check TMDB key"
                    } else {
                        "Add TMDB key"
                    },
                    move || crate::views::settings::open_vault(app, "media.tmdb_api_key"),
                )
            },
        ),
    );

    let plex_label = opt_title_div(
        app,
        plex_name,
        "No server connected",
        "trunc sensitive-text mono fs-125 fw-600",
    );
    let plex_tile = readiness_tile(
        "Plex Media Server",
        d::status_badge(
            if plex_conn {
                "ok"
            } else if plex_cfg {
                "warn"
            } else {
                "info"
            },
            if plex_conn {
                "Connected"
            } else if plex_cfg {
                "Offline"
            } else {
                "Optional"
            }
            .to_string(),
        ),
        vec![
            crate::components::dom::el1("mw-0 maxw-full", plex_label),
            d::div_t(
                "field-hint mono",
                crate::api::sbuf!(plex_sections, " libraries · ", plex_synced, " items synced"),
            ),
        ],
        nav_footer("btn xs", "Configure", app, Route::Ops(OpsTab::Plex)),
    );

    let mut email_badges = Vec::new();
    if !email_mode.is_empty() {
        email_badges.push(d::span_t("badge mono", email_mode));
    }
    let email_addr_v = opt_title_div(
        app,
        email_addr,
        "No outbound/notification address set",
        "field-hint trunc sensitive-text",
    );
    let email_tile = readiness_tile(
        "Email & Alerts",
        bool_badge(email_ready, "ok", "info", "Configured", "Optional"),
        vec![d::el("flex wrap", email_badges), email_addr_v],
        nav_footer(
            "btn xs",
            "Manage notifications",
            app,
            Route::Settings(SettingsTab::Notifications),
        ),
    );

    let irc_tile = readiness_tile(
        "IRC Racer & Bridge",
        d::status_badge(
            if irc_conn && bridge_ready {
                "ok"
            } else if irc_mod || irc_conn || bridge_ready {
                "accent"
            } else {
                "info"
            },
            if irc_conn && bridge_ready {
                "Connected"
            } else if irc_mod {
                "Enabled"
            } else {
                "Optional"
            }
            .to_string(),
        ),
        vec![crate::components::dom::el3(
            "flex wrap",
            bool_badge(irc_mod, "ok", "info", "Module On", "Module Off"),
            bool_badge(irc_conn, "ok", "info", "IRC Connected", "IRC Offline"),
            bool_badge(
                bridge_ready,
                "ok",
                "info",
                "Bridge configured",
                "Bridge off",
            ),
        )],
        nav_footer("btn xs", "Open Racer", app, Route::Ops(OpsTab::Automation)),
    );

    let mut ai_body = vec![opt_title_div(
        app,
        if builtin {
            "Rules run on this server".to_owned()
        } else {
            ai_url
        },
        "No sidecar URL configured",
        "field-hint mono trunc sensitive-text",
    )];
    let ai_failed = !ai_ready && !ai_err.is_empty();
    if ai_failed {
        let t = ai_err.clone();
        ai_body.push(crate::views::ops::div_safe_title(
            app,
            "field-hint trunc sensitive-text",
            t,
            ai_err,
        ));
    }
    let ai_tile = readiness_tile(
        if builtin {
            "Built-in diagnosis"
        } else {
            "AI Assistant"
        },
        if builtin {
            bool_badge(ai_ready, "ok", "info", "Ready", "Unavailable")
        } else {
            bool_badge(ai_ready, "ok", "info", "Online", "Offline")
        },
        ai_body,
        nav_footer(
            "btn xs",
            "Assistant settings",
            app,
            Route::Settings(SettingsTab::System),
        ),
    );

    let mut optional_issues = Vec::new();
    if plex_cfg && !plex_conn {
        optional_issues.push("Plex offline");
    }
    if irc_mod
        && !irc_conn
        && irc
            .pointer("/snapshot/networks")
            .and_then(Value::as_array)
            .is_some_and(|nets| !nets.is_empty())
    {
        optional_issues.push("IRC disconnected");
    }
    if ai_failed && b_field(&assistant, &["enabled"]) {
        optional_issues.push("Assistant offline");
    }
    let optional = vec![plex_tile, email_tile, irc_tile, ai_tile];
    let summary = format!(
        "Optional integrations ({}) · Plex, email, IRC and assistant",
        optional.len()
    );
    let issues = if optional_issues.is_empty() {
        d::empty()
    } else {
        d::span_t(
            "field-hint fg-warn",
            format!(" · {}", optional_issues.join(" · ")),
        )
    };
    let integrations = view! {
        <details class="debug-raw" prop:open=move || optional_open.get()>
            <summary on:click=move |ev| {
                ev.prevent_default();
                optional_open.update(|open| *open = !*open);
            }>{summary}{issues}</summary>
            {d::el("auto-grid mt-10", optional)}
        </details>
    }
    .into_any();

    let tiles = match goal {
        Goal::Download => vec![roots_tile, clients_tile, idx_tile, meta_tile],
        Goal::Browse => vec![view! {
            <div id="setup-folder-check" tabindex="-1">{roots_tile}</div>
        }
        .into_any()],
        _ => vec![clients_tile],
    };
    let mut content = vec![meter];
    if goal == Goal::Download && done == total && !locked {
        content.push(d::el1(
            "flex",
            d::btn("btn primary", "Find & Add", move || app.open_find_add("")),
        ));
    }
    content.push(d::el("auto-grid", tiles));
    if locked || (app.module_active("guardian") && !guardian_dry) {
        content.push(safety_box);
    } else {
        content.push(d::details_box(
            "debug-raw",
            "",
            d::text(if blocked_chans_empty {
                "Safety settings"
            } else {
                "Safety settings · outgoing messages restricted"
            }),
            vec![safety_box],
        ));
    }
    if attention.is_empty() {
        content.push(d::details_box(
            "debug-raw",
            "",
            d::text("Credentials"),
            vec![vault_tile],
        ));
    } else {
        content.push(vault_tile);
    }
    content.push(integrations);
    if !app.incognito.get() {
        content.push(d::raw_json(ob, "Inspect setup details"));
    }
    d::el("stack", content)
}

fn import_incomplete(out: &Value) -> bool {
    ["indexers_sync", "library_discover"].iter().any(|key| {
        let part = &out[*key];
        part.is_null()
            || part.get("available").and_then(Value::as_bool) == Some(false)
            || !s_field(part, &["error"]).is_empty()
    })
}

fn render_port_summary(out: Value) -> AnyView {
    let dry_run = b_field(&out, &["dry_run"]);
    let det = ptr_i64_or(&out, "/discovery/detected_count", "detected_count");
    let cfg = ptr_i64_or(&out, "/discovery/configured_count", "configured_count");
    let toggled = str_list(&out, "modules_toggled");
    let skip_reason = s_field(&out, &["module_toggle_skipped_reason"]).to_string();
    let idx_err = s_field(&out["indexers_sync"], &["error", "reason"]);
    let lib_err = s_field(&out["library_discover"], &["error", "reason"]);

    let mut kids = vec![crate::components::dom::el2(
        "row",
        crate::components::dom::strong_s("Last import"),
        crate::components::dom::el2(
            "flex wrap",
            if dry_run {
                d::status_badge("info", "Preview".into())
            } else if import_incomplete(&out) {
                d::status_badge("warn", "Import incomplete".into())
            } else {
                d::status_badge("ok", "Import finished".into())
            },
            d::span_t(
                "badge mono",
                crate::api::sbuf!(det, " detected · ", cfg, " configured"),
            ),
        ),
    )];
    if !toggled.is_empty() {
        let mut row_kids = vec![crate::components::dom::span_s(
            "field-hint",
            "Modules enabled:",
        )];
        row_kids.extend(
            toggled
                .into_iter()
                .map(|m| d::span_t("badge accent mono", m)),
        );
        kids.push(d::el("flex wrap", row_kids));
    }
    if !skip_reason.is_empty() {
        kids.push(d::div_t("field-hint", skip_reason));
    }
    if !idx_err.is_empty() {
        kids.push(d::div_t(
            "field-hint fg-warn",
            crate::api::fmt_pre("Indexer sync note: ", &(idx_err)),
        ));
    }
    if !lib_err.is_empty() {
        kids.push(d::div_t(
            "field-hint fg-warn",
            crate::api::fmt_pre("Library scan note: ", &(lib_err)),
        ));
    }
    kids.push(d::raw_json(out, "Show technical import details"));
    d::el("subbox stack", kids)
}

fn collect_cfg_qbit_instances(cfg: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let Some(clients) = cfg.get("clients") else {
        return out;
    };
    // Match ExternalClientsConfig::all_qbittorrent_configs, including older
    // files without IDs. The live queue and the vault both use these IDs.
    let mut seen = std::collections::HashSet::new();
    let primary = clients.get("qbittorrent").map(|v| (0, v));
    let others = arr_field(clients, &["qbittorrent_instances"])
        .iter()
        .enumerate()
        .map(|(i, v)| (i + 2, v));
    for (index, inst) in primary.into_iter().chain(others) {
        if !inst.is_object() || s_field(inst, &["url"]).is_empty() {
            continue;
        }
        let mut id = s_field(inst, &["id", "instance_id"]).trim().to_string();
        if id.is_empty() {
            id = "qbittorrent".into();
        }
        if seen.contains(&id.to_ascii_lowercase()) {
            id = format!("qbittorrent-{index}");
            while seen.contains(&id.to_ascii_lowercase()) {
                id.push('x');
            }
        }
        seen.insert(id.to_ascii_lowercase());
        let mut connection = inst.clone();
        connection["id"] = json!(id);
        out.push(connection);
    }
    out
}

fn connection_position(
    list: &[Value],
    editing: Option<&str>,
    id: &str,
) -> Result<Option<usize>, &'static str> {
    if id.is_empty()
        || id.len() > 64
        || !id.as_bytes()[0].is_ascii_alphanumeric()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err("Start the connection ID with a letter or number. Use up to 64 letters, numbers, periods, hyphens or underscores.");
    }
    let position = list
        .iter()
        .position(|v| s_field(v, &["id"]).eq_ignore_ascii_case(id));
    match (editing, position) {
        (None, None) => Ok(None),
        (None, Some(_)) => {
            Err("That connection ID is in use. Choose another ID or edit the existing connection.")
        }
        (Some(orig), Some(pos)) if orig == id && s_field(&list[pos], &["id"]) == id => {
            Ok(Some(pos))
        }
        _ => Err("This connection changed. Refresh connections and open it again."),
    }
}

fn update_connection(list: &mut Vec<Value>, pos: Option<usize>, patch: Value) {
    if let Some(pos) = pos {
        // Secondary connections are sent as a complete list. Preserve fields
        // outside this editor, including the VPN binding and audit settings.
        if let (Some(saved), Value::Object(fields)) = (list[pos].as_object_mut(), patch) {
            saved.extend(fields);
        }
    } else {
        list.push(patch);
    }
}

fn connection_secret_key(id: &str, suffix: &str) -> String {
    if id.eq_ignore_ascii_case("qbittorrent") {
        format!("clients.qbittorrent{suffix}")
    } else {
        format!("clients.qbittorrent.{id}{suffix}")
    }
}

fn render_qbit_test_result(res: &Value) -> AnyView {
    if res.is_null() {
        return d::empty();
    }
    let reach = b_field(res, &["reachable"]);
    let authed = b_field(res, &["authenticated"]);
    let lat = i_field(res, &["latency_ms"]).max(0);
    let err = s_field(res, &["error"]).to_string();
    let def_sp = s_field(res, &["default_save_path"]).to_string();
    let caps = res.get("capabilities").unwrap_or(&Value::Null);
    let av = s_field(caps, &["app_version"]).to_string();
    let wv = s_field(caps, &["webapi_version"]).to_string();
    let vpn = res.get("vpn").unwrap_or(&Value::Null);
    let (v_tone, v_lbl) = qbit_vpn_visual(vpn);

    let ok = reach && authed && err.is_empty();
    let mut head_badges = vec![d::badge_icon(
        if ok { "ok" } else { "danger" },
        if ok {
            crate::api::fmt_wrap("Connected (", &(lat), " ms)")
        } else if reach {
            "Sign-in failed".to_string()
        } else {
            "Could not reach qBittorrent".to_string()
        },
        if ok { IconKind::Check } else { IconKind::Alert },
    )];
    if !av.is_empty() {
        head_badges.push(d::span_t(
            "badge mono",
            crate::api::sbuf!("qBit ", av, " (API ", wv, ")"),
        ));
        head_badges.extend(render_whitelist_badges(caps));
    }
    if !vpn.is_null() {
        head_badges.push(d::badge_icon(v_tone, v_lbl, IconKind::Shield));
    }
    let mut kids = vec![d::el("flex wrap g-6 ai-c", head_badges)];
    if !def_sp.is_empty() {
        kids.push(d::div_t(
            "field-hint mono sensitive-text",
            crate::api::fmt_pre("Default save path: ", &(def_sp)),
        ));
    }
    if !err.is_empty() {
        kids.push(d::div_t("banner danger fs-12 sensitive-text", err));
    }
    d::el("subbox stack g-6", kids)
}

#[derive(Clone, Copy)]
struct QbitFormSignals {
    id: RwSignal<String>,
    name: RwSignal<String>,
    mode: RwSignal<String>,
    url: RwSignal<String>,
    user: RwSignal<String>,
    pass: RwSignal<String>,
    api_key: RwSignal<String>,
    def_cat: RwSignal<String>,
    profile_dir: RwSignal<String>,
    binary_path: RwSignal<String>,
    lt_series: RwSignal<String>,
    hook_en: RwSignal<bool>,
    tuner_en: RwSignal<bool>,
    tuner_dry: RwSignal<bool>,
    ro: RwSignal<bool>,
    cats: RwSignal<String>,
    maps: RwSignal<Vec<(String, String)>>,
}

impl QbitFormSignals {
    fn new() -> Self {
        Self {
            id: d::sig_str("primary"),
            name: d::sig_str(""),
            mode: d::sig_str("external"),
            url: d::sig_str("http://127.0.0.1:8080"),
            user: d::sig_str("admin"),
            pass: d::sig_str(""),
            api_key: d::sig_str(""),
            def_cat: d::sig_str(""),
            profile_dir: d::sig_str(""),
            binary_path: d::sig_str(""),
            lt_series: d::sig_str(""),
            hook_en: d::sig_bool(false),
            tuner_en: d::sig_bool(false),
            tuner_dry: d::sig_bool(true),
            ro: d::sig_bool(false),
            cats: d::sig_str(""),
            maps: RwSignal::new(Vec::new()),
        }
    }

    fn clear_secrets(&self) {
        let _ = self.pass.try_set(String::new());
        let _ = self.api_key.try_set(String::new());
    }

    fn reset_for_new(&self, next_id: String) {
        self.id.set(next_id);
        self.name.set(String::new());
        self.mode.set("external".to_string());
        self.url.set("http://127.0.0.1:8080".to_string());
        self.user.set("admin".to_string());
        self.pass.set(String::new());
        self.api_key.set(String::new());
        self.def_cat.set(String::new());
        self.profile_dir.set(String::new());
        self.binary_path.set(String::new());
        self.lt_series.set(String::new());
        self.hook_en.set(false);
        self.tuner_en.set(false);
        self.tuner_dry.set(true);
        self.ro.set(false);
        self.cats.set(String::new());
        self.maps.set(Vec::new());
    }

    fn load_from_value(&self, id: String, v: &Value) {
        self.id.set(id);
        self.name.set(s_field(v, &["display_name"]).to_string());
        let md = s_field(v, &["mode"]);
        self.mode
            .set(if md.is_empty() { "external" } else { md }.to_string());
        self.url.set(s_field(v, &["url"]).to_string());
        self.user.set(s_field(v, &["username"]).to_string());
        self.pass.set(String::new());
        self.api_key.set(String::new());
        self.def_cat
            .set(s_field(v, &["default_category"]).to_string());
        self.profile_dir
            .set(s_field(v, &["profile_dir"]).to_string());
        self.binary_path
            .set(s_field(v, &["binary_path"]).to_string());
        self.lt_series.set(s_field(v, &["lt_series"]).to_string());
        self.hook_en.set(b_field(v, &["hook_enabled"]));
        self.tuner_en.set(b_field(v, &["tuner_enabled"]));
        self.tuner_dry.set(
            v.get("tuner_dry_run")
                .and_then(Value::as_bool)
                .unwrap_or(true),
        );
        self.ro.set(b_field(v, &["read_only"]));
        self.cats.set(join_arr_str(v, "allowed_write_categories"));
        let maps: Vec<(String, String)> = arr_field(v, &["path_mappings"])
            .iter()
            .map(|m| {
                (
                    s_field(m, &["remote_prefix"]).to_string(),
                    s_field(m, &["local_prefix"]).to_string(),
                )
            })
            .collect();
        self.maps.set(maps);
    }

    fn build_payload(&self) -> Result<Value, &'static str> {
        let id = self.id.get_untracked().trim().to_string();
        let url = self.url.get_untracked().trim().to_string();
        if id.is_empty() {
            return Err("Give this connection an ID, such as home");
        }
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err("Start the qBittorrent address with http:// or https://");
        }
        if url.contains('@') {
            return Err("Remove the login details from the address. Use the username and password fields below.");
        }
        let maps: Vec<Value> = self
            .maps
            .get_untracked()
            .into_iter()
            .filter(|(r, l)| !r.trim().is_empty() && !l.trim().is_empty())
            .map(|(r, l)| json!({ "remote_prefix": r.trim(), "local_prefix": l.trim() }))
            .collect();
        let allowed_cats: Vec<String> = self
            .cats
            .get_untracked()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let dn = self.name.get_untracked().trim().to_string();
        let dc = self.def_cat.get_untracked().trim().to_string();
        let md = self.mode.get_untracked();
        let prof = self.profile_dir.get_untracked().trim().to_string();
        let binp = self.binary_path.get_untracked().trim().to_string();
        let lts = self.lt_series.get_untracked();
        if prof.contains("..") || binp.contains("..") {
            return Err("The profile folder and program path cannot contain '..'");
        }
        let ak = self.api_key.get_untracked().trim().to_string();
        if !ak.is_empty() && !is_valid_qbit_api_key_fmt(&ak) {
            return Err("An API key starts with qbt_ followed by 28 letters or numbers.");
        }
        let mut obj = crate::json_lite::Map::new();
        obj.insert("id".into(), json!(id));
        insert_or_clear(&mut obj, "display_name", &dn);
        obj.insert(
            "mode".into(),
            json!(if md.is_empty() {
                "external"
            } else {
                md.as_str()
            }),
        );
        obj.insert("url".into(), json!(url.trim_end_matches('/')));
        obj.insert("username".into(), json!(self.user.get_untracked().trim()));
        insert_or_clear(&mut obj, "default_category", &dc);
        insert_or_clear(&mut obj, "profile_dir", &prof);
        insert_or_clear(&mut obj, "binary_path", &binp);
        insert_or_clear(&mut obj, "lt_series", &lts);
        obj.insert("hook_enabled".into(), json!(self.hook_en.get_untracked()));
        obj.insert("tuner_enabled".into(), json!(self.tuner_en.get_untracked()));
        obj.insert(
            "tuner_dry_run".into(),
            json!(self.tuner_dry.get_untracked()),
        );
        obj.insert("read_only".into(), json!(self.ro.get_untracked()));
        obj.insert("allowed_write_categories".into(), json!(allowed_cats));
        obj.insert("path_mappings".into(), json!(maps));
        Ok(Value::Object(obj))
    }
}

fn save_qbit_vault_secret(
    app: AppState,
    id: &str,
    suffix: &'static str,
    val: String,
    busy: RwSignal<bool>,
    err_ctx: &'static str,
    on_done: Box<dyn FnOnce()>,
) {
    if val.is_empty() {
        on_done();
        return;
    }
    let key = connection_secret_key(id, suffix);
    let mut cb = Some(on_done);
    spawn_req_cb(
        app,
        "POST",
        crate::api::fmt_pre("/api/v1/secrets/", &url_encode(&key)),
        Some(json!({ "value": val })),
        Some(busy),
        err_ctx,
        Box::new(move |_| {
            if let Some(f) = cb.take() {
                f();
            }
        }),
    );
}

#[inline(never)]
// Keep the existing draft mounted when following a setup link.
fn focus_connection() {
    request_animation_frame(move || {
        let Some(el) = crate::api::document().get_element_by_id("qbit-connection-form") else {
            return;
        };
        if let Ok(heading) = wasm_bindgen::JsCast::dyn_into::<web_sys::HtmlElement>(el) {
            let _ = heading.focus();
            heading.scroll_into_view();
        }
    });
}

fn next_connection_id(existing: &[Value]) -> String {
    let used = existing
        .iter()
        .map(|value| s_field(value, &["id"]).to_ascii_lowercase())
        .collect::<std::collections::HashSet<_>>();
    if used.is_empty() {
        return "qbittorrent".into();
    }
    (2..)
        .map(|n| format!("qbit-{n}"))
        .find(|id| !used.contains(id))
        .unwrap()
}

fn open_setup_section(id: &str) {
    if let Some(section) = crate::api::document().get_element_by_id(id) {
        let _ = section.set_attribute("open", "");
        if let Ok(Some(summary)) = section.query_selector("summary") {
            if let Ok(summary) = wasm_bindgen::JsCast::dyn_into::<web_sys::HtmlElement>(summary) {
                let _ = summary.focus();
            }
        }
        section.scroll_into_view();
    }
}

fn render_qbit_fleet_card(
    app: AppState,
    live_cfg: RwSignal<Value>,
    cfg_err: RwSignal<Option<String>>,
    checks: SetupChecks,
) -> AnyView {
    let cfg_loaded = d::sig_bool(false);
    let cfg_seq = crate::components::dom::sig_u64(0);
    let form_open = checks.connection_open;
    let editing_orig_id = d::sig_opt_str();
    let form = QbitFormSignals::new();
    let testing = d::sig_bool(false);
    let map_rem_in = d::sig_str("");
    let map_loc_in = d::sig_str("");

    let busy = d::sig_bool(false);
    let test_out = d::sig_null();
    let diag_out = d::sig_null();
    let diag_err = d::sig_opt_str();
    let verify_out = d::sig_null();
    let diag_inst = d::sig_str("");
    let diag_seq = crate::components::dom::sig_u64(0);

    let reload_cfg = move || {
        let seq = cfg_seq.get_untracked().wrapping_add(1);
        cfg_seq.set(seq);
        let _ = cfg_loaded.try_set(false);
        let _ = cfg_err.try_set(None);
        spawn_req_res(
            "GET",
            "/api/v1/config".to_string(),
            None,
            Box::new(move |res| {
                if cfg_seq.try_get_untracked() != Some(seq) {
                    return;
                }
                match res {
                    Ok(v) if v.is_object() => {
                        let _ = live_cfg.try_set(v);
                        let _ = cfg_loaded.try_set(true);
                        let _ = cfg_err.try_set(None);
                    }
                    Ok(_) => {
                        let _ = cfg_loaded.try_set(false);
                        let _ = cfg_err.try_set(Some("Invalid /api/v1/config payload".into()));
                    }
                    Err(e) => {
                        let _ = cfg_loaded.try_set(false);
                        let _ = cfg_err.try_set(Some(e.to_string()));
                    }
                }
            }),
        );
    };

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        if app.module_active("bt-external") {
            fetch_qbit_instances(app);
        }
        reload_cfg();
    });

    let patch_fleet_list = move |list: Vec<Value>, ok_msg: &'static str| {
        spawn_req_cb(
            app,
            "PATCH",
            "/api/v1/config".to_string(),
            Some(crate::views::ops::qbit_fleet_patch(&list)),
            Some(busy),
            "Could not save connections. If you changed a password or key, check the vault before retrying",
            Box::new(move |_| {
                app.toast("ok", ok_msg);
                let _ = form_open.try_set(false);
                form.clear_secrets();
                app.trigger_refresh();
            }),
        );
    };

    let in_progress = move || busy.get() || testing.get();
    let edit_disabled = move || !cfg_loaded.get() || in_progress();
    let return_to_draft = move |warning: Option<&'static str>| {
        if !form_open.get_untracked() {
            return false;
        }
        if let Some(message) = warning {
            app.toast("warn", message);
        }
        focus_connection();
        true
    };

    // Both VPN buttons leave Setup and unmount the connection editor.
    let open_qbit_prefs = move |id: String| {
        if return_to_draft(Some(
            "Save or cancel the open connection before opening VPN settings.",
        )) {
            return;
        }
        app.qbit_active_instance.set(id);
        app.qbit_drawer_open.set(true);
        app.navigate(Route::Pipeline(PipelineTab::Transfers));
    };

    let open_edit_for = move |id: String| {
        let switching = editing_orig_id.get_untracked().as_deref() != Some(id.as_str());
        if return_to_draft(
            switching.then_some("Save or cancel the open connection before editing another one."),
        ) {
            return;
        }
        if !cfg_loaded.get_untracked() {
            app.toast(
                "warn",
                "Configuration is still loading or failed; retry before editing.",
            );
            return;
        }
        let cfg = live_cfg.get_untracked();
        let cfg_list = collect_cfg_qbit_instances(&cfg);
        if busy.get_untracked() || testing.get_untracked() {
            return;
        }
        let Some(v) = cfg_list.iter().find(|v| s_field(v, &["id"]) == id) else {
            app.toast(
                "warn",
                "This connection changed. Refresh connections and try again.",
            );
            return;
        };
        {
            editing_orig_id.set(Some(id.clone()));
            form.load_from_value(id, v);
            test_out.set(Value::Null);
            map_rem_in.set(String::new());
            map_loc_in.set(String::new());
            form_open.set(true);
            focus_connection();
        }
    };

    Effect::new(move |_| {
        if !checks.connect.get() {
            return;
        }
        if return_to_draft(None) {
            checks.connect.set(false);
            return;
        }
        if edit_disabled() {
            return;
        }
        checks.connect.set(false);
        let existing = collect_cfg_qbit_instances(&live_cfg.get_untracked());
        editing_orig_id.set(None);
        form.reset_for_new(next_connection_id(&existing));
        if goals::current(app, checks.choice) == Goal::Monitor {
            form.ro.set(true);
        }
        map_rem_in.set(String::new());
        map_loc_in.set(String::new());
        test_out.set(Value::Null);
        form_open.set(true);
        focus_connection();
    });

    let run_full_diag = move |id: String| {
        let seq = diag_seq.get_untracked().wrapping_add(1);
        diag_seq.set(seq);
        diag_inst.set(id.clone());
        let _ = diag_err.try_set(None);
        diag_out.set(Value::Null);
        verify_out.set(Value::Null);
        let enc = url_encode(&id);
        spawn_req_res(
            "GET",
            crate::api::fmt_wrap("/api/v1/qbit/instances/", &(enc), "/diagnose"),
            None,
            Box::new(move |res| {
                if diag_seq.try_get_untracked() != Some(seq) {
                    return;
                }
                match res {
                    Ok(v) => {
                        let _ = diag_out.try_set(v);
                        let _ = diag_err.try_set(None);
                    }
                    Err(e) => {
                        let _ = diag_err.try_set(Some(e.to_string()));
                    }
                }
            }),
        );
        spawn_req_cb(
            app,
            "POST",
            crate::api::fmt_wrap("/api/v1/qbit/instances/", &(enc), "/verify-paths"),
            Some(json!({})),
            Some(busy),
            "Could not verify download folders",
            Box::new(move |v| {
                if diag_seq.try_get_untracked() == Some(seq) {
                    let _ = verify_out.try_set(v);
                }
            }),
        );
    };

    d::el(
        "card",
        vec![
            d::card_head(
                "qBittorrent 4 or 5",
                "Test the connection before saving. Your default downloader stays the same.",
                vec![
                    d::btn_dyn(
                        || "btn sm primary",
                        move || !form_open.get() && edit_disabled(),
                        move || {
                            if form_open.get() {
                                "Return to form"
                            } else {
                                "Connect qBittorrent"
                            }
                            .to_string()
                        },
                        move || checks.connect.set(true),
                    ),
                    d::btn_icon(
                        "btn sm",
                        IconKind::Refresh,
                        14,
                        "Refresh connections",
                        move || {
                            fetch_qbit_instances(app);
                            reload_cfg();
                        },
                    ),
                ],
            ),
            d::dyn_v_boxed(Box::new(move || {
                if let Some(err) = cfg_err.get() {
                    return d::el_role(
                        "banner danger",
                        "alert",
                        String::new(),
                        false,
                        vec![
                            d::span_t(
                                "sensitive-text",
                                crate::api::fmt_pre(
                                    "Could not load /api/v1/config (qBit fleet editing disabled to prevent wiping instances): ",
                                    &err,
                                ),
                            ),
                            d::btn("btn xs", "Retry", reload_cfg),
                        ],
                    );
                }
                if !cfg_loaded.get() {
                    return crate::components::dom::div_s(
                        "field-hint",
                        "Loading saved connections…",
                    );
                }
                d::empty()
            })),
            d::dyn_v_boxed(Box::new(move || {
                let snaps = app.qbit_instances.get();
                let fleet_err = app.qbit_fleet_error.get();
                if snaps.is_empty() {
                    if let Some(err) = fleet_err {
                        return warn_banner_pre("Could not load qBittorrent connections: ", &err);
                    }
                    return d::empty();
                }
                let mut cards: Vec<AnyView> = Vec::with_capacity(snaps.len() + 1);
                if let Some(err) = fleet_err {
                    cards.push(warn_banner_pre(
                        "Could not refresh connections. Showing the last update: ",
                        &err,
                    ));
                }
                cards.extend(snaps.into_iter().map(|inst| {
                        let id = s_field(&inst, &["instance_id"]).to_string();
                        let dn = s_field(&inst, &["display_name"]);
                        let title = if dn.is_empty() { id.clone() } else { dn.to_string() };
                        let url = s_field(&inst, &["url"]).to_string();
                        let reach = b_field(&inst, &["reachable"]);
                        let ro = b_field(&inst, &["read_only"]);
                        let t_cnt = i_field(&inst, &["torrent_count"]).max(0);
                        let m_cnt = arr_field(&inst, &["path_mappings"]).len();
                        let (ft, fl) = qbit_freshness_visual(
                            inst.get("freshness").unwrap_or(&Value::Null),
                            reach,
                        );
                        let (vt, vl) = qbit_vpn_visual(inst.get("vpn").unwrap_or(&Value::Null));
                        let caps = inst.get("capabilities").unwrap_or(&Value::Null);
                        let av = s_field(caps, &["app_version"]).to_string();
                        let inst_mode = s_field(&inst, &["mode"]);

                        let mut badges = vec![
                            d::span_t("badge mono sensitive-text", id.clone()),
                            d::status_badge(
                                "info",
                                if inst_mode.is_empty() { "external" } else { inst_mode }.to_string(),
                            ),
                            d::status_badge(ft, fl),
                            d::badge_icon(vt, vl, IconKind::Shield),
                        ];
                        if !av.is_empty() {
                            badges.push(d::span_t(
                                "badge mono",
                                crate::api::fmt_pre("qBit ", &av),
                            ));
                            badges.extend(render_whitelist_badges(caps));
                        }
                        if ro {
                            badges.push(crate::components::dom::badge_s("warn", "Read-Only"));
                        }

                        let id_diag = id.clone();
                        let id_ed = id.clone();
                        let id_pref = id.clone();
                        let id_del = id.clone();
                        let id_lbl_diag = format!("Check connection and folders for {title}");
                        let id_lbl_pref = format!("VPN and settings for {title}");
                        let id_lbl_ed = format!("Edit {title}");
                        let id_lbl_del = format!("Disconnect {title}");
                        let title_del = title.clone();
                        crate::components::dom::el1("subbox stack g-8", crate::components::dom::el2("row", crate::components::dom::el2("stack g-4 mw-0 f-1", d::el(
                                                    "flex wrap g-6 ai-c",
                                                    std::iter::once(d::strong_cls("sensitive-text", title))
                                                        .chain(badges)
                                                        .collect(),
                                                ), d::div_t(
                                                    "field-hint mono sensitive-text trunc",
                                                    crate::api::sbuf!(url, " · ", t_cnt, " torrent(s) · ", m_cnt, " path map(s)"),
                                                )), view! {
                                            <div class="flex wrap g-4">
                                                <button type="button" class="btn xs primary" aria-label=id_lbl_diag
                                                    disabled=in_progress on:click=move |_| run_full_diag(id_diag.clone())>
                                                    "Check connection and folders"
                                                </button>
                                                <button type="button" class="btn xs" aria-label=id_lbl_pref
                                                    on:click=move |_| open_qbit_prefs(id_pref.clone())>
                                                    "VPN and settings"
                                                </button>
                                                <button type="button" class="btn xs" aria-label=id_lbl_ed
                                                    disabled=edit_disabled on:click=move |_| open_edit_for(id_ed.clone())>
                                                    "Edit"
                                                </button>
                                                <button type="button" class="btn xs danger" aria-label=id_lbl_del
                                                    disabled=edit_disabled on:click=move |_| {
                                                        if busy.get_untracked() || testing.get_untracked() {return;}
                                                        if !cfg_loaded.get_untracked() {
                                                            app.toast("warn", "Configuration is not loaded yet; retry before removing.");
                                                            return;
                                                        }
                                                        let cfg = live_cfg.get_untracked();
                                                        let all = collect_cfg_qbit_instances(&cfg);
                                                        let Ok(Some(pos)) = connection_position(&all, Some(&id_del), &id_del) else {
                                                            app.toast("warn", "Refresh connections before removing this connection.");
                                                            return;
                                                        };
                                                        let is_primary = pos == 0;
                                                        let mut remaining = all;
                                                        remaining.remove(pos);
                                                        let promo = if is_primary && !remaining.is_empty() {
                                                            " The next connection will become the primary qBittorrent connection."
                                                        } else if remaining.is_empty() {
                                                            " Monarr will stop monitoring qBittorrent until you reconnect it."
                                                        } else {
                                                            ""
                                                        };
                                                        let blast = format!(
                                                            "This disconnects Monarr. Files and transfers stay in qBittorrent. Connections left in Monarr: {}.{promo}",
                                                            remaining.len()
                                                        );
                                                        app.danger_confirm.set(Some(crate::state::DangerConfirmReq {
                                                            title: format!("Disconnect {title_del}?"),
                                                            subtitle: format!("qBittorrent connection · {id_del}"),
                                                            blast_summary: blast,
                                                            confirm_label: "Disconnect".to_string(),
                                                            ack_label: Some("I understand Monarr will stop managing this connection.".to_string()),
                                                            endpoint: "/api/v1/config".to_string(),
                                                            method: "PATCH".to_string(),
                                                            payload: crate::views::ops::qbit_fleet_patch(&remaining),
                                                            on_done_msg: "qBittorrent disconnected".to_string(),
                                                        }));
                                                    }>
                                                    "Disconnect"
                                                </button>
                                            </div>
                                        }.into_any()))
                    }));
                d::el("stack g-8", cards)
            })),
            d::dyn_v_boxed(Box::new(move || {
                let audit_err = app.qbit_ip_audit_error.get();
                if app.qbit_instances.with(Vec::is_empty)
                    && app.qbit_ip_audit.with(Value::is_null)
                    && audit_err.is_none()
                {
                    return d::empty();
                }
                let card = render_ip_audit_card(
                    &app.qbit_ip_audit.get(),
                    Box::new(move || fetch_qbit_ip_audit(app)),
                );
                if let Some(err) = audit_err {
                    crate::components::dom::el2(
                        "stack g-6",
                        card,
                        warn_banner_pre(
                            "IP audit refresh failed (showing last known state): ",
                            &err,
                        ),
                    )
                } else {
                    card
                }
            })),
            d::show_if_boxed(
                Box::new(move || form_open.get()),
                Box::new(move || {
                    let editing = editing_orig_id.get_untracked();
                    let secret_hint = if editing.is_some() {
                        "Leave blank to keep the saved value"
                    } else {
                        ""
                    };
                    let connection_id = if let Some(id) = editing.as_ref() {
                        d::div_t("field-hint sensitive-text", format!("Connection ID · {id}"))
                    } else {
                        d::field_input("Connection ID", "home", form.id)
                    };
                    let fields = vec![
                        d::el2("row", view! {<h3 tabindex="-1" id="qbit-connection-form">{if editing.is_some() {"Edit qBittorrent connection"} else {"Connect qBittorrent"}}</h3>}.into_any(), d::btn("btn xs ghost", "Cancel", move || {
                            form.clear_secrets();
                            form_open.set(false);
                        })),
                        d::div_s("field-hint", "Use the qBittorrent Web UI address that Monarr can reach. 127.0.0.1 only works when both share the same network host."),
                        d::el("two-col sensitive-text",vec![
                            d::field_input_ty("Web UI address","url", "http://127.0.0.1:8080", form.url),
                            d::field_input("Username", "admin", form.user),
                            d::field_input_ty("Password", "password", secret_hint, form.pass),
                            d::field_input_ty("API key instead of a password (5.2 or newer)", "password", secret_hint, form.api_key),
                        ]),
                        d::el2("two-col sensitive-text", d::field_input("Connection name (optional)", "Home server", form.name), connection_id),
                        d::checkbox_row("check-row", "Read only",form.ro),
                        d::dyn_v_boxed(Box::new(move || {
                            if !form.ro.get() {
                                d::div_s("field-hint","Monarr can add, pause and remove transfers.")
                            } else {
                                d::el2("stack g-6",d::div_s("field-hint","Monarr can see transfers but cannot change them. You can allow new downloads in specific categories."),
                                    d::field_input("Categories allowed for new downloads (optional)", "tv, movies",form.cats))
                            }
                        })),
                        d::details_box_open("setup-options","", !form.maps.with_untracked(Vec::is_empty),
                            d::text("Different folder paths on the two systems"),
                            vec![d::el3("stack g-6", d::div_s("field-hint", "If the same folder has two names, enter both paths so Monarr can find finished downloads."),
                            d::el3("flex wrap g-6", d::field_input("Path in qBittorrent","/downloads",map_rem_in),
                                d::field_input("Path in Monarr","/mnt/nas/downloads",map_loc_in),
                                d::btn("btn xs", "Add folder", move || {
                                    let r = map_rem_in.get_untracked().trim().to_string();
                                                let l = map_loc_in.get_untracked().trim().to_string();
                                                if r.is_empty() || l.is_empty() {
                                                    app.toast("warn", "Enter the path for each app.");
                                                    return;
                                                }
                                                if r.contains("..") || l.contains("..") {
                                                    app.toast("danger", "Path mappings cannot contain '..'");
                                                    return;
                                                }
                                                form.maps.update(|v| v.push((r, l)));
                                                map_rem_in.set(String::new());
                                                map_loc_in.set(String::new());
                                            })), d::dyn_v_boxed(Box::new(move || {
                                        let maps = form.maps.get();
                                        if maps.is_empty() {
                                            return d::empty();
                                    }
                                    let rows: Vec<AnyView> = maps
                                            .into_iter()
                                            .enumerate()
                                            .map(|(idx, (r, l))| {
                                                crate::components::dom::el2("row", d::span_t(
                                                            "mono sensitive-text fs-12",
                                                            crate::api::sbuf!(r, " → ", l),
                                                        ), d::btn_aria_boxed(
                                                            "btn xs danger",
                                                            "×".to_string(),
                                                            "Remove path mapping".to_string(),
                                                            String::new(),
                                                            false,
                                                            Box::new(move || {
                                                                form.maps.update(|v| {
                                                                    if idx < v.len() {
                                                                        v.remove(idx);
                                                                    }
                                                                });
                                                            }),
                                                        ))
                                            })
                                            .collect();
                                        d::el("stack g-4", rows)
                            }))) ]),
                        d::details_box("setup-options","", d::text("Advanced settings · hosting, categories and speed"),vec![
                            d::el("two-col sensitive-text",vec![
                                d::field_select("How qBittorrent runs", form.mode, &[
                                    ("external", "Already running"),
                                    ("sidecar", "Alongside Monarr in Docker Compose"),
                                    ("managed", "Started by Monarr on this host"),
                                ]),
                                d::field_input("Default category (optional)", "tv", form.def_cat),
                                d::field_input("Local profile folder (optional)", "/data/qbit-profile",form.profile_dir),
                                d::field_input("Program path for managed mode (optional)", "/data/bin/qbittorrent-nox", form.binary_path),
                                d::field_select("libtorrent version", form.lt_series, &[
                                    ("", "Automatic"), ("lt21", "libtorrent 2.1.3"),
                                    ("lt20", "libtorrent 2.0.16"), ("lt12", "libtorrent 1.2.20"),
                                ]),
                            ]),
                            d::checkbox_row("check-row", "Use the signed completion hook to detect finished downloads", form.hook_en),
                            d::checkbox_row("check-row", "Adjust transfer speeds automatically", form.tuner_en),
                            d::show_if_boxed(Box::new(move || form.tuner_en.get()), Box::new(move || d::checkbox_row("check-row", "Only suggest speed changes", form.tuner_dry))),
                        ]),
                        d::el2("flex wrap g-6", d::btn_busy_dis(
                                        "btn sm",
                                        "Test connection",
                                        "Testing...",
                                        Box::new(move || testing.get()),
                                        Box::new(move || testing.get() || busy.get() || !cfg_loaded.get()),
                                        Box::new(move || {
                                            if map_rem_in.with_untracked(|s| !s.trim().is_empty()) || map_loc_in.with_untracked(|s| !s.trim().is_empty()) {
                                                app.toast("warn","Choose Add folder or clear the two folder paths first.");
                                                return;
                                            }
                                            let mut cfg_obj = match form.build_payload() {
                                                Ok(v) => v,
                                                Err(msg) => {
                                                    app.toast("warn", msg);
                                                    return;
                                                }
                                            };
                                            let list = collect_cfg_qbit_instances(&live_cfg.get_untracked());
                                            let editing = editing_orig_id.get_untracked();
                                            if let Err(msg) = connection_position(&list, editing.as_deref(), s_field(&cfg_obj, &["id"])) {
                                                app.toast("warn", msg);
                                                return;
                                            }
                                            test_out.set(Value::Null);
                                            let pw = form.pass.get_untracked();
                                            if !pw.is_empty() {
                                                cfg_obj["password"] = json!(pw);
                                            }
                                            let ak = form.api_key.get_untracked().trim().to_string();
                                            if !ak.is_empty() {
                                                cfg_obj["api_key"] = json!(ak);
                                            }
                                            spawn_req_cb(
                                                app,
                                                "POST",
                                                "/api/v1/qbit/instances/test".to_string(),
                                                Some(cfg_obj),
                                                Some(testing),
                                                "Connection test failed",
                                                Box::new(move |v| {
                                                    let _ = test_out.try_set(v);
                                                }),
                                            );
                                        }),
                                    ), d::btn_busy_dis(
                                        "btn sm primary",
                                        "Save connection",
                                        "Saving...",
                                        Box::new(move || busy.get()),
                                        Box::new(move || !cfg_loaded.get() || busy.get() || testing.get()),
                                        Box::new(move || {
                                            if !cfg_loaded.get_untracked() {
                                                app.toast("warn", "Configuration is not loaded yet; retry before saving.");
                                                return;
                                            }
                                            if map_rem_in.with_untracked(|s| !s.trim().is_empty()) || map_loc_in.with_untracked(|s| !s.trim().is_empty()) {
                                                app.toast("warn","Choose Add folder or clear the two folder paths first.");
                                                return;
                                            }
                                            let new_obj = match form.build_payload() {
                                                Ok(v) => v,
                                                Err(msg) => {
                                                    app.toast("warn", msg);
                                                    return;
                                                }
                                            };
                                            let id = s_field(&new_obj, &["id"]).to_string();
                                            let pw = form.pass.get_untracked();
                                            let ak = form.api_key.get_untracked().trim().to_string();
                                            let orig = editing_orig_id.get_untracked();
                                            let cfg = live_cfg.get_untracked();
                                            let mut list = collect_cfg_qbit_instances(&cfg);
                                            let pos = match connection_position(&list, orig.as_deref(), &id) {
                                                Ok(pos) => pos,
                                                Err(msg) => {app.toast("warn", msg); return;}
                                            };
                                            update_connection(&mut list, pos, new_obj);
                                            let id_for_ak = id.clone();
                                            save_qbit_vault_secret(
                                                app,
                                                &id,
                                                ".password",
                                                pw,
                                                busy,
                                                "Could not save the password",
                                                Box::new(move || {
                                                    save_qbit_vault_secret(
                                                        app,
                                                        &id_for_ak,
                                                        ".api_key",
                                                        ak,
                                                        busy,
                                                        "Could not save the key. A new password may already be in the vault",
                                                        Box::new(move || {
                                                            patch_fleet_list(
                                                                list,
                                                                "qBittorrent connection saved",
                                                            );
                                                        }),
                                                    );
                                                }),
                                            );
                                        }),
                                    )),
                            view! {<div role="status">{move || render_qbit_test_result(&test_out.get())}</div>}.into_any(),
                    ];
                    view! {<fieldset class="subbox stack g-10 setup-connection" disabled=move || busy.get() || testing.get()
                        on:input=move |_| test_out.set(Value::Null) on:change=move |_| test_out.set(Value::Null)>
                        {fields}
                    </fieldset>}.into_any()
                }),
            ),
            d::dyn_v_boxed(Box::new(move || {
                let d_err = diag_err.get();
                let d_val = diag_out.get();
                let v_val = verify_out.get();
                if d_err.is_none() && d_val.is_null() && v_val.is_null() {
                    return d::empty();
                }
                let id_edit = diag_inst.get();
                let id_prefs = id_edit.clone();
                let mut kids = vec![crate::components::dom::el2(
                    "row",
                    d::strong_t(crate::api::fmt_pre(
                        "Diagnostic Results",
                        &(if id_edit.is_empty() {
                            String::new()
                        } else {
                            crate::api::fmt_pre(" · ", &(id_edit))
                        }),
                    )),
                    crate::components::dom::el3(
                        "flex wrap g-4",
                        d::btn("btn xs", "Edit Path Mappings", move || {
                            open_edit_for(id_edit.clone());
                        }),
                        d::btn("btn xs", "Open VPN and settings", move || {
                            open_qbit_prefs(id_prefs.clone());
                        }),
                        d::btn("btn xs ghost", "Dismiss", move || {
                            diag_err.set(None);
                            diag_out.set(Value::Null);
                            verify_out.set(Value::Null);
                        }),
                    ),
                )];
                if let Some(err) = d_err {
                    kids.push(warn_banner_pre("Instance diagnose failed: ", &err));
                }
                kids.push(render_instance_diag(&d_val));
                kids.push(render_path_verify_report(&v_val));
                d::el("stack g-8", kids)
            })),
        ],
    )
}

pub fn setup_workspace() -> AnyView {
    use crate::state::SetupTarget;
    let app = expect_context::<AppState>();
    let arrival = app.setup_target.get_untracked();
    let live_cfg = d::sig_null();
    let cfg_err = d::sig_opt_str();
    let optional_open = d::sig_bool(false);
    let checks = SetupChecks {
        connect: d::sig_bool(false),
        connection_open: d::sig_bool(false),
        choice: RwSignal::new(crate::api::get_stored("monarr_setup_goal").unwrap_or_default()),
        client: d::sig_str("any"),
        routing: d::sig_null(),
        swarm: d::sig_null(),
    };
    let onboarding = d::sig_null();
    let onboarding_err = d::sig_opt_str();
    let eco = d::sig_null();
    let eco_err = d::sig_opt_str();
    let arr_apps = d::sig_vals();
    let arr_err = d::sig_opt_str();
    let setup_seq = crate::components::dom::sig_u64(0);
    let port_out = d::sig_null();
    let port_busy = d::sig_bool(false);
    let mod_search = d::sig_str("");
    let module_origin = RwSignal::new(None::<Route>);
    Effect::new(move |_| {
        let Some(target) = app.setup_target.get() else {
            return;
        };
        match target {
            SetupTarget::Modules { filter, origin } => {
                // A shortcut is a task, not a search the user typed. Keep the
                // internal module ID out of the visible search field.
                module_origin.set(
                    (!filter.is_empty() && origin != Route::Settings(SettingsTab::Setup))
                        .then_some(origin),
                );
                mod_search.set(filter.to_owned());
                request_animation_frame(|| open_setup_section("setup-modules"));
            }
            SetupTarget::Connections => {
                request_animation_frame(|| open_setup_section("setup-downloads"))
            }
            SetupTarget::Folders => {
                checks.choice.set(Goal::Browse.key().into());
                // Both replies rebuild the folder card. Focusing its loading
                // placeholder would lose the user's place on the next reply.
                if onboarding_err.with(Option::is_none)
                    && (onboarding.with(Value::is_null)
                        || (live_cfg.with(Value::is_null) && cfg_err.with(Option::is_none)))
                {
                    return;
                }
                request_animation_frame(|| {
                    if crate::api::document()
                        .get_element_by_id("setup-folders")
                        .is_some()
                    {
                        open_setup_section("setup-folders");
                    } else if let Some(card) =
                        crate::api::document().get_element_by_id("setup-folder-check")
                    {
                        if let Ok(el) = wasm_bindgen::JsCast::dyn_into::<web_sys::HtmlElement>(card)
                        {
                            let _ = el.focus();
                        }
                    }
                });
            }
        }
        app.setup_target.set(None);
    });

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let seq = setup_seq.get_untracked().wrapping_add(1);
        setup_seq.set(seq);
        for (path, signal, active) in [
            (
                "/api/v1/transfers/routing",
                checks.routing,
                app.has_transfer_client(),
            ),
            (
                "/api/v1/swarm/status",
                checks.swarm,
                app.module_active("swarm") && app.auth.get().is_admin,
            ),
        ] {
            if !active {
                signal.set(Value::Bool(false));
                continue;
            }
            spawn_req_res(
                "GET",
                path.into(),
                None,
                Box::new(move |result| {
                    if setup_seq.try_get_untracked() == Some(seq) {
                        signal.set(result.unwrap_or(Value::Bool(false)));
                    }
                }),
            );
        }
        spawn_req_res(
            "GET",
            "/api/v1/onboarding/status".to_string(),
            None,
            Box::new(move |res| {
                if setup_seq.try_get_untracked() != Some(seq) {
                    return;
                }
                match res {
                    Ok(v) => {
                        let _ = onboarding.try_set(v);
                        let _ = onboarding_err.try_set(None);
                    }
                    Err(e) => {
                        let _ = onboarding_err.try_set(Some(e.to_string()));
                    }
                }
            }),
        );
        spawn_req_res(
            "GET",
            "/api/v1/ecosystem".to_string(),
            None,
            Box::new(move |res| {
                if setup_seq.try_get_untracked() != Some(seq) {
                    return;
                }
                match res {
                    Ok(v) => {
                        let _ = eco.try_set(v);
                        let _ = eco_err.try_set(None);
                    }
                    Err(e) => {
                        let _ = eco_err.try_set(Some(e.to_string()));
                    }
                }
            }),
        );
        spawn_req_res(
            "GET",
            "/api/v1/arr/discover".to_string(),
            None,
            Box::new(move |res| {
                if setup_seq.try_get_untracked() != Some(seq) {
                    return;
                }
                match res {
                    Ok(v) => {
                        let _ = arr_apps
                            .try_set(arr_field(&v, &["apps", "discovered", "items"]).to_vec());
                        let _ = arr_err.try_set(None);
                    }
                    Err(e) => {
                        let _ = arr_err.try_set(Some(e.to_string()));
                    }
                }
            }),
        );
    });

    let onboarding_card = d::el3(
        "card",
        d::card_head(
            "Set up Monarr",
            "Choose a task to see which checks matter. This leaves your download settings unchanged.",
            vec![d::btn_icon(
                "btn sm",
                IconKind::Refresh,
                14,
                "Refresh",
                Box::new(move || app.trigger_refresh()),
            )],
        ),
        goals::selector(checks.choice,app),
        d::dyn_v_boxed(Box::new(move || {
            let ob = onboarding.get();
            let mut content=Vec::new();
            if let Some(err) = onboarding_err.get() {
                let prefix = if ob.is_null() {
                    "Could not load setup. "
                } else {
                    "Refresh failed. Showing the last setup and safety checks. "
                };
                content.push(d::el_role(
                    "banner warn",
                    "alert",
                    String::new(),
                    false,
                    vec![
                        d::span_t("sensitive-text", crate::api::fmt_pre(prefix, &err)),
                        d::btn("btn xs", "Retry", move || app.trigger_refresh()),
                    ],
                ));
            }
            if cfg_err.get().is_some() {
                content.push(warn_banner_pre(
                    "Folder and client settings unavailable. ",
                    "Refresh to try again.",
                ));
            }
            if !ob.is_null() {
                content.push(render_readiness_section(
                    app,
                    ob,
                    &live_cfg.get(),
                    &app.qbit_instances.get(),
                    optional_open,
                    checks,
                ));
            } else if content.is_empty() {
                return d::el2(
                    "stack",
                    d::el0("skeleton w-60p"),
                    d::el0("skeleton w-full h-72"),
                );
            }
            d::el("stack", content)
        })),
    );

    let modules_card = d::el3(
        "card",
        d::show_if(
            move || module_origin.with(Option::is_none),
            move || {
                d::card_head(
                    "Manage modules",
                    "Turn features on or off and see which changes need a restart.",
                    vec![
                        d::dyn_v_boxed(Box::new(move || {
                            let (run, comp, unhealthy, not_comp) = app.module_counts();
                            if comp + not_comp == 0 && app.modules.with(|m| m.is_empty()) {
                                return d::status_badge("muted", "Loading…".into());
                            }
                            d::status_badge(
                                if unhealthy > 0 { "warn" } else { "ok" },
                                if not_comp == 0 {
                                    format!("{run} of {comp} running")
                                } else {
                                    format!(
                                        "{run} running · {comp} installed · {not_comp} unavailable"
                                    )
                                },
                            )
                        })),
                        d::input_aria(
                            "search",
                            "input-sm mw-210",
                            "Find a feature or app",
                            "Find a module",
                            mod_search,
                            None,
                        ),
                        d::show_if(
                            move || mod_search.with(|s| !s.is_empty()),
                            move || {
                                d::btn("btn sm", "Show all modules", move || {
                                    mod_search.set(String::new())
                                })
                            },
                        ),
                    ],
                )
            },
        ),
        d::dyn_v_boxed(Box::new(move || {
            let eco_val = eco.get();
            let live_mods = app.modules.get();
            let q = mod_search.get();
            let groups = build_ecosystem_groups(&eco_val, &live_mods, &q);
            let searching = !q.trim().is_empty();
            let single = groups.iter().map(|g| g.modules.len()).sum::<usize>() == 1;
            let mut domain_sections: Vec<AnyView> = Vec::new();
            if let Some(err) = eco_err.get() {
                domain_sections.push(warn_banner_pre(
                    "Ecosystem metadata unavailable (using module list): ",
                    &err,
                ));
            }
            let mut uncompiled_mods: Vec<Value> = Vec::new();
            for grp in groups {
                let mut compiled_in_grp = Vec::new();
                for (m, st) in grp.modules {
                    if st == ModuleStatus::NotCompiled {
                        uncompiled_mods.push(m);
                    } else {
                        compiled_in_grp.push((m, st));
                    }
                }
                if compiled_in_grp.is_empty() {
                    continue;
                }
                let count = compiled_in_grp.len();
                let attention = compiled_in_grp.iter().any(|(m, status)| {
                    matches!(status, ModuleStatus::Failed | ModuleStatus::Degraded)
                        || b_field(m, &["restart_required"])
                        || (b_field(m, &["enabled"])
                            && m.get("dependency_satisfied").and_then(Value::as_bool)
                                == Some(false))
                });
                let cards = d::el(
                    "auto-grid mt-10",
                    compiled_in_grp
                        .into_iter()
                        .map(|(m, st)| render_module_card(app, m, st))
                        .collect(),
                );
                domain_sections.push(if single && searching {
                    cards
                } else {
                    d::details_box_open(
                        "setup-options",
                        "",
                        searching || attention,
                        d::text_s(format!("{} ({count})", grp.title)),
                        vec![cards],
                    )
                });
            }

            let total_caps = live_mods.len();
            let mut wrap = vec![
                if domain_sections.is_empty() && uncompiled_mods.is_empty() {
                    if total_caps == 0 {
                        d::empty_state(
                            "Checking modules…",
                            "Checking which features are available.",
                        )
                    } else {
                        d::empty_state(
                            "No matching modules",
                            "Choose Show all modules or search by feature or app name.",
                        )
                    }
                } else {
                    d::el("stack g-14", domain_sections)
                },
            ];

            if !uncompiled_mods.is_empty() {
                let cnt = uncompiled_mods.len();
                let cards: Vec<AnyView> = uncompiled_mods
                    .into_iter()
                    .map(|m| render_module_card(app, m, ModuleStatus::NotCompiled))
                    .collect();
                wrap.push(d::details_box_open(
                    "debug-raw",
                    "",
                    !q.trim().is_empty(),
                    d::text_s(crate::api::fmt_wrap(
                        "Unavailable in this installation (",
                        &(cnt),
                        ")",
                    )),
                    vec![d::el("auto-grid mt-10", cards)],
                ));
            }

            d::el("stack", wrap)
        })),
        d::dyn_v(move || {
            let Some(origin) = module_origin.get() else {
                return d::empty();
            };
            let name = origin
                .title()
                .rsplit(" · ")
                .next()
                .unwrap_or(origin.title());
            d::el2(
                "flex wrap g-8",
                d::btn_dyn(
                    || "btn sm",
                    move || app.module_change.get().is_some(),
                    move || format!("Back to {name}"),
                    move || {
                        if checks.connection_open.get_untracked() {
                            app.toast(
                                "warn",
                                "Save or cancel the open connection before leaving Setup.",
                            );
                            focus_connection();
                        } else {
                            app.navigate(origin.clone());
                        }
                    },
                ),
                d::btn("btn sm", "Show all modules", move || {
                    mod_search.set(String::new());
                    module_origin.set(None);
                    request_animation_frame(|| {
                        let doc = crate::api::document();
                        if let Ok(Some(node)) =
                            doc.query_selector("#setup-modules input[type=search]")
                        {
                            if let Ok(input) =
                                wasm_bindgen::JsCast::dyn_into::<web_sys::HtmlElement>(node)
                            {
                                let _ = input.focus();
                            }
                        }
                    });
                }),
            )
        }),
    );

    let discover_card = crate::components::dom::el4("card", d::card_head(
                "Import from local *arr apps",
                "Find apps on this machine or copy data from them once.",
                vec![
                    d::btn_boxed(
                        "btn sm",
                        "Find local apps".to_string(),
                        false,
                        Box::new(move || app.trigger_refresh()),
                    ),
                    d::btn_busy_lbl(
                        "btn sm primary",
                        "Copy into Monarr",
                        "Copying…",
                        Box::new(move || port_busy.get()),
                        Box::new(move || {
                            spawn_req_cb(
                                app,
                                "POST",
                                "/api/v1/arr/port".to_string(),
                                Some(json!({ "dry_run": false, "enable_matching_modules": false })),
                                Some(port_busy),
                                "Could not copy data into Monarr",
                                Box::new(move |v| {
                                    let partial = import_incomplete(&v);
                                    let _ = port_out.try_set(v);
                                    if partial {
                                        app.toast("warn", "Some data could not be copied. Check the import summary.");
                                    } else {
                                        app.toast("ok", "Import finished. Check the summary for details.");
                                    }
                                    app.trigger_refresh();
                                }),
                            );
                        }),
                    ),
                    nav_btn(
                        "btn sm",
                        "Open migration guide",
                        app,
                        Route::Settings(SettingsTab::Transition),
                    ),
                ],
            ), crate::components::dom::el1("explainer-banner", crate::components::dom::el1("explainer-banner-body", d::span_kids(
                        "explainer-banner-text",
                        vec![
                            crate::components::dom::strong_s("Copy into Monarr "),
                            d::text(
                                "updates Monarr’s library and indexers once. Your other apps stay unchanged. ",
                            ),
                            crate::components::dom::strong_s("Migration guide "),
                            d::text(
                                "walks you through switching apps, checking your files and undoing the switch.",
                            ),
                        ],
                    ))), d::dyn_v_boxed(Box::new(move || {
                let mut stack_kids = Vec::new();
                if let Some(err) = arr_err.get() {
                    stack_kids.push(d::el_role(
                        "banner warn",
                        "alert",
                        String::new(),
                        false,
                        vec![
                            d::span_t("sensitive-text", crate::api::fmt_pre("Companion *arr discovery failed: ", &err)),
                            d::btn("btn xs", "Retry", move || app.trigger_refresh()),
                        ],
                    ));
                }
                let mut online = Vec::new();
                let mut offline = Vec::new();
                for a in arr_apps.get() {
                    if b_field(&a, &["reachable", "ok"]) {
                        online.push(a);
                    } else {
                        offline.push(a);
                    }
                }
                stack_kids.push(if online.is_empty() {
                    d::empty_state(
                        "No companion *arr apps detected online",
                        "Start an app on this machine and choose Find local apps, or check the list below.",
                    )
                } else {
                    d::el(
                        "auto-grid",
                        online
                            .into_iter()
                            .map(|a| render_arr_app_card(a, true))
                            .collect(),
                    )
                });
                if !offline.is_empty() {
                    let cnt = offline.len();
                    stack_kids.push(d::details_box(
                        "debug-raw",
                        "",
                        d::text_s(crate::api::fmt_wrap("Show ", &(cnt), " undetected companion apps")),
                        vec![d::el(
                            "auto-grid mt-10",
                            offline
                                .into_iter()
                                .map(|a| render_arr_app_card(a, false))
                                .collect(),
                        )],
                    ));
                }
                d::el("stack", stack_kids)
            })), d::show_if_boxed(
                Box::new(move || !port_out.get().is_null()),
                Box::new(move || render_port_summary(port_out.get())),
            ));

    let qbit_fleet_card = render_qbit_fleet_card(app, live_cfg, cfg_err, checks);

    // Keep the requested section first in both visual and keyboard order.
    // The setup checklist grows asynchronously and mustn't push it off screen.
    let connections = view! { <details class="card setup-downloads" id="setup-downloads">
        <summary>"qBittorrent connections"</summary>
        {qbit_fleet_card}
    </details> }
    .into_any();
    let modules = view! { <details class="card setup-downloads" id="setup-modules">
        <summary>"Modules and services"</summary>
        {modules_card}
    </details> }
    .into_any();
    let (first, second, third) = match arrival {
        Some(SetupTarget::Modules { .. }) => (modules, onboarding_card, connections),
        Some(SetupTarget::Connections) => (connections, onboarding_card, modules),
        _ => (onboarding_card, connections, modules),
    };
    d::el4(
        "page-wrap",
        first,
        second,
        third,
        d::details_box(
            "card",
            "",
            d::text("Import settings from other apps"),
            vec![discover_card],
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_summary_does_not_claim_success_for_partial_results() {
        let mut report = json!({"indexers_sync": {}, "library_discover": {}});
        assert!(!import_incomplete(&report));
        report["indexers_sync"] = json!({"error":"offline"});
        assert!(import_incomplete(&report));
        report["indexers_sync"] = json!({"available":false});
        assert!(import_incomplete(&report));
        assert!(import_incomplete(&json!({})));
    }

    #[test]
    fn module_actions_require_runtime_permission_and_preserve_web() {
        assert!(runtime_locked(&json!({})));
        assert!(runtime_locked(&json!({"runtime_mutations_locked":true})));
        assert!(!runtime_locked(&json!({"runtime_mutations_locked":false})));
        let mut row = json!({"id":"web", "enabled":true,"runtime_toggleable":true});
        assert!(module_block(&row, ModuleStatus::Running, false).is_some());
        row["id"] = json!("swarm");
        let restart = module_block(&row, ModuleStatus::Running, false).unwrap();
        assert!(restart.contains("swarm = false") && restart.contains("Restart required"));
        row["id"] = json!("requests");
        assert!(module_block(&row, ModuleStatus::Running, false).is_none());
        assert!(module_block(&row, ModuleStatus::Running, true).is_some());
        assert!(module_block(&row, ModuleStatus::Stopping, false).is_some());
        row["enabled"] = json!(false);
        row["dependency_satisfied"] = json!(false);
        assert!(module_block(&row, ModuleStatus::Disabled, false).is_some());
    }

    #[test]
    fn ptr_helpers_extract_and_fallback() {
        let v = json!({
            "health": { "error": "timeout" },
            "discovery": { "detected_count": 3 },
            "configured_count": 2
        });
        assert_eq!(ptr_str(&v, "/health/error"), "timeout");
        assert_eq!(ptr_str(&v, "/missing/path"), "");
        assert_eq!(
            ptr_i64_or(&v, "/discovery/detected_count", "detected_count"),
            3
        );
        assert_eq!(
            ptr_i64_or(&v, "/discovery/configured_count", "configured_count"),
            2
        );
    }

    #[test]
    fn an_emptied_field_is_sent_as_null() {
        let mut map = crate::json_lite::Map::new();
        insert_or_clear(&mut map, "empty_key", "");
        insert_or_clear(&mut map, "present_key", "val");
        assert_eq!(map.get("empty_key"), Some(&Value::Null));
        assert_eq!(map.get("present_key"), Some(&json!("val")));
    }

    #[test]
    fn collect_cfg_qbit_instances_and_ids() {
        let cfg = json!({
            "clients": {
                "qbittorrent": { "url": "http://127.0.0.1:8080" },
                "qbittorrent_instances": [
                    { "id": "seedbox", "url": "https://seed.example.com" },
                    { "url": "" }
                ]
            }
        });
        let list = collect_cfg_qbit_instances(&cfg);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["id"].as_str(), Some("qbittorrent"));
        assert_eq!(list[1]["id"].as_str(), Some("seedbox"));
        assert_eq!(
            connection_secret_key("qbittorrent", ".password"),
            "clients.qbittorrent.password"
        );
        assert_eq!(
            connection_secret_key("seedbox", ".api_key"),
            "clients.qbittorrent.seedbox.api_key"
        );
        assert!(connection_position(&list, None, "SEEDBOX").is_err());
        assert!(connection_position(&list, None, "bad id").is_err());
        assert!(connection_position(&list, Some("gone"), "gone").is_err());
        assert_eq!(connection_position(&list, None, "nas"), Ok(None));
    }

    #[test]
    fn connection_edit_keeps_vpn_settings_and_respects_existing_ids() {
        let mut list = collect_cfg_qbit_instances(&json!({"clients":{
            "qbittorrent":{"url":"http://local"},
            "qbittorrent_instances":[{"id":"qbit-2","url":"http://box","require_vpn_bound":true},{"url":"http://other"}]
        }}));
        assert_eq!(list[2]["id"].as_str(), Some("qbittorrent-3"));
        assert_eq!(next_connection_id(&list), "qbit-3");
        let pos = connection_position(&list, Some("qbit-2"), "qbit-2").unwrap();
        update_connection(&mut list, pos, json!({"display_name":"Kitchen"}));
        assert_eq!(list[1]["require_vpn_bound"].as_bool(), Some(true));
        assert_eq!(list[1]["display_name"].as_str(), Some("Kitchen"));
    }

    #[test]
    fn setup_shortcuts_prefer_the_feature_to_its_group_and_survive_missing_metadata() {
        let eco = json!({"archetypes":[{
            "archetype":"requests_and_ops", "display_name":"Requests and operations",
            "modules":[{"id":"requests"},{"id":"plex"}]
        }]});
        let live = vec![
            json!({"id":"requests","state":"running"}),
            json!({"id":"unknown-id"}),
        ];
        let exact = build_ecosystem_groups(&eco, &live, "requests");
        assert_eq!(exact[0].modules.len(), 1);
        assert_eq!(module_id(&exact[0].modules[0].0), "requests");
        assert_eq!(exact[0].modules[0].1, ModuleStatus::Running);
        assert_eq!(
            build_ecosystem_groups(&eco, &live, "reque")[0]
                .modules
                .len(),
            2
        );
        let fallback = build_ecosystem_groups(&Value::Null, &live, "unknown-id");
        assert_eq!(module_id(&fallback[0].modules[0].0), "unknown-id");
    }

    #[test]
    fn all_media_shortcut_only_offers_modules_that_open_the_library() {
        let eco = json!({"archetypes":[{
            "display_name":"All media",
            "modules":[{"id":"media-tv"},{"id":"media-subtitles"}]
        }]});
        let live = [json!({"id":"media-server"}), json!({"id":"book_catalog"})];
        let groups = build_ecosystem_groups(&eco, &live, ALL_MEDIA_FILTER);
        let ids = groups
            .iter()
            .flat_map(|group| &group.modules)
            .map(|(row, _)| module_id(row))
            .collect::<Vec<_>>();
        assert_eq!(ids, ["media-tv", "media-books"]);
    }

    #[test]
    fn ecosystem_groups_render_six_searchable_archetypes_including_music_books_illustrated() {
        let eco = json!({
            "total_modules": 6,
            "archetypes": [
                {
                    "archetype": "catalog_acquisition",
                    "display_name": "Catalog Acquisition",
                    "module_count": 3,
                    "modules": [
                        { "id": "media-music", "display_name": "Music & Album Manager (Lidarr)", "aliases": ["music_catalog", "lidarr"], "upstream_projects": ["Lidarr"], "compiled": true, "enabled": true, "state": "running", "operationally_qualified": false, "qualification_status": "shadow_preview" },
                        { "id": "media-books", "display_name": "Books & Audiobooks", "aliases": ["book_catalog"], "upstream_projects": ["Chaptarr", "Readarr"], "compiled": true, "enabled": false, "state": "disabled", "operationally_qualified": false },
                        { "id": "media-illustrated", "display_name": "Comics & Manga", "aliases": ["illustrated_catalog"], "upstream_projects": ["Kapowarr", "Mylar3"], "compiled": false, "enabled": false, "state": "not_compiled", "operationally_qualified": false }
                    ]
                },
                { "archetype": "discovery_and_signal", "display_name": "Discovery & Signal", "module_count": 0, "modules": [] },
                { "archetype": "transport_and_lifecycle", "display_name": "Transport & Seed Lifecycle", "module_count": 0, "modules": [] },
                { "archetype": "post_import_ops", "display_name": "Post-Import Ops", "module_count": 0, "modules": [] },
                { "archetype": "policy_and_scoring", "display_name": "Policy & Scoring-as-Code", "module_count": 0, "modules": [] },
                { "archetype": "requests_and_ops", "display_name": "Requests, Retention & Ops", "module_count": 0, "modules": [] }
            ]
        });

        let all = build_ecosystem_groups(&eco, &[], "");
        assert_eq!(all.len(), 6);
        assert_eq!(all[0].modules.len(), 3);
        assert_eq!(all[0].modules[2].1, ModuleStatus::NotCompiled);

        let by_alias = build_ecosystem_groups(&eco, &[], "book_catalog");
        assert_eq!(by_alias[0].modules.len(), 1);
        assert_eq!(s_field(&by_alias[0].modules[0].0, &["id"]), "media-books");

        let by_upstream = build_ecosystem_groups(&eco, &[], "kapowarr");
        assert_eq!(by_upstream[0].modules.len(), 1);
        assert_eq!(
            s_field(&by_upstream[0].modules[0].0, &["id"]),
            "media-illustrated"
        );

        let missing = build_ecosystem_groups(&eco, &[], "nonexistent-mod");
        assert_eq!(missing.iter().map(|g| g.modules.len()).sum::<usize>(), 0);
    }

    #[test]
    fn root_folders_and_download_clients_drive_greenfield_core_readiness() {
        let cfg = json!({
            "storage": {
                "media_roots": ["/media/tv", "/media/movies"],
                "download_roots": ["/downloads/torrents"],
                "import_mode": "hardlink_only"
            },
            "clients": {
                "qbittorrent": { "url": "http://127.0.0.1:8080" },
                "transmission": { "url": "http://127.0.0.1:9091/transmission/rpc" }
            },
            "usenet": {
                "servers": [{ "host": "news.example.com" }]
            }
        });
        let roots = summarize_root_folders(&cfg);
        assert!(roots.ready());
        assert_eq!(roots.media_roots.len(), 2);
        assert_eq!(roots.download_roots.len(), 1);
        assert_eq!(roots.import_mode, "hardlink_only");

        let snaps = vec![json!({ "instance_id": "primary", "reachable": true })];
        let clients = summarize_download_clients(&cfg, &snaps, false);
        assert_eq!(clients.qbit_configured, 1);

        assert_eq!(clients.transmission_configured, 1);
        assert_eq!(clients.usenet_servers, 1);
        assert_eq!(clients.total_configured(), 3);
        assert!(goals::probe(Goal::Monitor, "any", &[], &snaps, false).ready);
        assert!(!goals::probe(Goal::Monitor, "any", &[], &[], false).ready);

        // Missing media_roots or unreachable sole qBit client blocks core readiness.
        let incomplete_roots = summarize_root_folders(&json!({
            "storage": { "media_roots": [], "download_roots": ["/downloads"] }
        }));
        assert!(!incomplete_roots.ready());
        let unreachable_qbit = summarize_download_clients(
            &json!({ "clients": { "qbittorrent": { "url": "http://127.0.0.1:8080" } } }),
            &[json!({ "instance_id": "primary", "reachable": false })],
            false,
        );
        let swarm_only = summarize_download_clients(&json!({}), &[], true);
        assert_eq!(swarm_only.total_configured(), 1);
        assert_eq!(unreachable_qbit.total_configured(), 1);
        assert!(
            !goals::probe(
                Goal::Download,
                "any",
                &[],
                &[json!({"reachable":false})],
                false
            )
            .ready
        );
    }
}
