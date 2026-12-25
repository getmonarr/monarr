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
use crate::views::qbit_drawers::{
    is_valid_qbit_api_key_fmt, render_instance_diag, render_ip_audit_card,
    render_path_verify_report, render_whitelist_badges,
};
use leptos::prelude::*;

/// Temporary bridge while remaining view files migrate to `crate::components::dom`.
pub(crate) mod set_kit {
    use crate::components::dom::{self, IconKind};
    use crate::json_lite::Value;
    use leptos::prelude::*;

    pub fn badge_icon(tone: &'static str, label: String, icon: IconKind) -> AnyView {
        dom::badge_icon(tone, label, icon)
    }

    pub fn kpi_tone(
        label: &'static str,
        value: String,
        detail: String,
        tone: &'static str,
    ) -> AnyView {
        dom::kpi_tone(label, value, detail, tone)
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

    pub fn progress_bar(
        pct: f64,
        track_cls: &'static str,
        tone: &'static str,
        now: i64,
        max: i64,
    ) -> AnyView {
        dom::progress_bar(pct, track_cls, tone, now, max)
    }

    pub fn label_for(for_id: &'static str, text: String) -> AnyView {
        dom::label_for(for_id, text)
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

    pub fn td_ex(
        cls: &'static str,
        _style: &'static str,
        title: String,
        kids: Vec<AnyView>,
    ) -> AnyView {
        dom::td_ex(cls, title, kids)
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

const ARCHETYPE_FALLBACKS: &[(&str, &str)] = &[
    ("catalog_acquisition", "Catalog Acquisition"),
    ("discovery_and_signal", "Discovery & Signal"),
    ("transport_and_lifecycle", "Transport & Seed Lifecycle"),
    ("post_import_ops", "Post-Import Ops"),
    ("policy_and_scoring", "Policy & Scoring-as-Code"),
    ("requests_and_ops", "Requests, Retention & Ops"),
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
fn mod_matches_query(m: &Value, arch_title: &str, arch_slug: &str, q: &str) -> bool {
    if q.is_empty() {
        return true;
    }
    if arch_title.to_ascii_lowercase().contains(q) || arch_slug.to_ascii_lowercase().contains(q) {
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
    description: String,
    total_count: usize,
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

#[inline(never)]
fn build_ecosystem_groups(eco: &Value, live_modules: &[Value], query: &str) -> Vec<EcoGroup> {
    let q = query.trim().to_ascii_lowercase();
    let arches = arr_field(eco, &["archetypes"]);
    if !arches.is_empty() {
        return arches
            .iter()
            .map(|a| {
                let slug = s_field(a, &["archetype"]).to_string();
                let title = s_field(a, &["display_name"]).to_string();
                let description = s_field(a, &["description"]).to_string();
                let raw_mods = arr_field(a, &["modules"]);
                let total_count = a
                    .get("module_count")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .unwrap_or(raw_mods.len());
                let modules = raw_mods
                    .iter()
                    .map(|m| {
                        let id = canonical_mod_id(s_field(m, &["id", "name"]));
                        let live = live_modules.iter().find(|lm| {
                            canonical_mod_id(s_field(lm, &["id", "name"])).eq_ignore_ascii_case(id)
                        });
                        merge_module_with_live(m, live)
                    })
                    .filter(|m| mod_matches_query(m, &title, &slug, &q))
                    .map(|m| {
                        let st = parse_module_status(&m);
                        (m, st)
                    })
                    .collect();
                EcoGroup {
                    title,
                    description,
                    total_count,
                    modules,
                }
            })
            .collect();
    }
    ARCHETYPE_FALLBACKS
        .iter()
        .map(|(slug, title)| {
            let matching: Vec<(Value, ModuleStatus)> = live_modules
                .iter()
                .filter(|m| s_field(m, &["archetype"]).eq_ignore_ascii_case(slug))
                .filter(|m| mod_matches_query(m, title, slug, &q))
                .map(|m| (m.clone(), parse_module_status(m)))
                .collect();
            let total_count = live_modules
                .iter()
                .filter(|m| s_field(m, &["archetype"]).eq_ignore_ascii_case(slug))
                .count();
            EcoGroup {
                title: (*title).to_string(),
                description: String::new(),
                total_count,
                modules: matching,
            }
        })
        .collect()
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
    d::el("mt-a", vec![nav_btn(cls, label, app, route)])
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
    d::el(
        "subbox stack",
        vec![
            d::el(
                "row",
                vec![
                    d::strong_t(m.title.to_string()),
                    d::status_badge(m.badge_tone, m.badge_lbl),
                ],
            ),
            d::progress_bar(m.pct, "progress-track", m.bar_tone, m.now, m.max),
            d::div_t("field-hint", m.hint.to_string()),
        ],
    )
}

fn readiness_tile(
    title: &'static str,
    badge: AnyView,
    mut body: Vec<AnyView>,
    footer: AnyView,
) -> AnyView {
    let mut kids = Vec::with_capacity(body.len() + 2);
    kids.push(d::el("row", vec![d::strong_t(title.to_string()), badge]));
    kids.append(&mut body);
    kids.push(footer);
    d::el("subbox stack", kids)
}

#[inline(never)]
fn render_module_row(m: &Value, include_err: bool, right_kids: Vec<AnyView>) -> (String, AnyView) {
    let id = s_field(m, &["id", "name"]).to_string();
    let dn = s_field(m, &["display_name"]);
    let name = if dn.is_empty() {
        id.clone()
    } else {
        dn.to_string()
    };
    let desc = s_field(m, &["description", "shared_foundation"]).to_string();
    let upstream = join_arr_str(m, "upstream_projects");
    let aliases = join_arr_str(m, "aliases");
    let deps = join_arr_str(m, "dependencies");
    let blocked_deps = join_arr_str(m, "blocked_dependencies");
    let op_qual = m.get("operationally_qualified").and_then(Value::as_bool);
    let qual_status = s_field(m, &["qualification_status"]);
    let restart_req = m.get("restart_required").and_then(Value::as_bool) == Some(true);
    let healthy = m.get("healthy").and_then(Value::as_bool);
    let compiled = m.get("compiled").and_then(Value::as_bool).unwrap_or(true);

    let mut head_badges = vec![d::strong_t(name), d::span_t("badge mono", id.clone())];
    if compiled {
        let is_h = healthy == Some(true);
        head_badges.push(d::span_t(
            if is_h { "badge ok" } else { "badge info" },
            if is_h { "Healthy" } else { "Compiled" }.to_string(),
        ));
    }
    if op_qual == Some(false) {
        let lbl = if qual_status.is_empty() {
            "Preview"
        } else {
            qual_status
        };
        head_badges.push(d::span_t("badge warn", lbl.to_string()));
    }
    if restart_req {
        head_badges.push(d::span_t("badge warn", "Restart Required".to_string()));
    }

    let mut left_kids = vec![d::el("flex wrap g-6", head_badges)];
    if !desc.is_empty() {
        left_kids.push(d::div_t("field-hint", desc));
    }
    if !upstream.is_empty() || !aliases.is_empty() {
        let txt = match (upstream.is_empty(), aliases.is_empty()) {
            (false, false) => crate::api::sbuf!("Parity: ", upstream, " · Aliases: ", aliases),
            (false, true) => crate::api::fmt_pre("Parity: ", &upstream),
            _ => crate::api::fmt_pre("Aliases: ", &aliases),
        };
        left_kids.push(d::div_t("field-hint mono", txt));
    }
    if !deps.is_empty() {
        let cls = if blocked_deps.is_empty() {
            "field-hint"
        } else {
            "field-hint fg-warn"
        };
        let dep_txt = if blocked_deps.is_empty() {
            crate::api::fmt_pre("Requires: ", &deps)
        } else {
            crate::api::sbuf!("Requires: ", deps, " (Blocked: ", blocked_deps, ")")
        };
        left_kids.push(d::div_t(cls, dep_txt));
    }
    let lifecycle_note = s_field(m, &["lifecycle_note", "qualification_note"]);
    if !lifecycle_note.is_empty() && (restart_req || op_qual == Some(false)) {
        left_kids.push(d::div_t("field-hint", lifecycle_note.to_string()));
    }
    if include_err {
        let last_err = s_field(m, &["last_error"]).to_string();
        if !last_err.is_empty() {
            left_kids.push(d::div_t("field-hint fg-danger", last_err));
        }
    }
    let row = d::el(
        "subbox row",
        vec![d::el("mw-0 f-1", left_kids), d::el("flex wrap", right_kids)],
    );
    (id, row)
}

fn module_block(m: &Value, st: ModuleStatus, locked: bool) -> Option<String> {
    let enabled = m.get("enabled").and_then(Value::as_bool);
    let id = canonical_mod_id(s_field(m, &["id"]));
    if st == ModuleStatus::NotCompiled {
        Some("Not included in this build".into())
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
    let id = s_field(m, &["id", "name"]).to_string();
    let enabled = b_field(m, &["enabled"]);
    let locked = !app.auth.get().is_admin || app.status.with(runtime_locked);
    let mut kids = vec![d::status_badge(st.badge_tone(), st.label().to_string())];
    if let Some(reason) = module_block(m, st, locked) {
        kids.push(d::span_t("field-hint", reason));
    } else {
        let impacted = app.modules.with_untracked(|rows| {
            rows.iter()
                .filter(|row| {
                    b_field(row, &["enabled"])
                        && str_list(row, "dependencies")
                            .iter()
                            .any(|d| canonical_mod_id(d) == canonical_mod_id(&id))
                })
                .map(|row| s_field(row, &["id"]).to_string())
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
            "No dependent modules detected; disabling stops this service immediately.".into()
        };
        let target = id.clone();
        let action = if enabled { "Disable" } else { "Enable" };
        kids.push(view! {
            <button type="button" class="btn xs" aria-label=format!("{action} {id}")
                disabled=move || app.module_change.get().is_some()
                on:click=move |_| {
                    if app.module_change.get_untracked().is_some() || !app.auth.get_untracked().is_admin
                        || app.status.with_untracked(runtime_locked) { return; }
                    if enabled {
                        let key = target.clone();
                        app.danger_confirm.set(Some(crate::state::DangerConfirmReq {
                            title: format!("Disable module {key}?"),
                            subtitle: format!("Runtime module: {key}"),
                            blast_summary: warning.clone(),
                            confirm_label: "Disable Module".to_string(),
                            ack_label: Some("I understand disabling this module stops its active service.".to_string()),
                            endpoint: crate::api::fmt_wrap("/api/v1/modules/", &url_encode(&key), "/toggle"),
                            method: "POST".to_string(),
                            payload: json!({ "enabled": false }),
                            on_done_msg: format!("Module {key} disabled"),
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
            d::span_t("field-hint", "Checking…".into())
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
        top.push(d::span_t("badge accent", "Configured".to_string()));
    }
    let right = if online {
        d::status_badge("ok", "Online".to_string())
    } else {
        d::span_t("badge", "Offline".to_string())
    };
    d::el(
        "subbox row",
        vec![
            d::el(
                "mw-0 f-1",
                vec![
                    d::el("flex wrap g-6", top),
                    d::div_t("field-hint mono trunc sensitive-text", endpoint),
                ],
            ),
            right,
        ],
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
    qbit_reachable: usize,
    transmission_configured: usize,
    usenet_servers: usize,
}

impl DownloadClientsSummary {
    fn total_configured(&self) -> usize {
        self.qbit_configured + self.transmission_configured + self.usenet_servers
    }

    fn ready(&self, has_qbit_snaps: bool) -> bool {
        self.qbit_reachable > 0
            || self.transmission_configured > 0
            || self.usenet_servers > 0
            || (!has_qbit_snaps && self.qbit_configured > 0)
    }
}

fn summarize_download_clients(cfg: &Value, qbit_snaps: &[Value]) -> DownloadClientsSummary {
    let qbit_configured = collect_cfg_qbit_instances(cfg).len().max(qbit_snaps.len());
    let qbit_reachable = qbit_snaps
        .iter()
        .filter(|s| b_field(s, &["reachable"]))
        .count();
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
        qbit_reachable,
        transmission_configured,
        usenet_servers,
    }
}

fn compute_readiness_counts(core_flags: [bool; 5], opt_flags: [bool; 4]) -> (i64, i64, i64, i64) {
    let core_done = core_flags.into_iter().filter(|ok| *ok).count() as i64;
    let opt_done = opt_flags.into_iter().filter(|ok| *ok).count() as i64;
    (
        core_done,
        core_flags.len() as i64,
        opt_done,
        opt_flags.len() as i64,
    )
}

fn render_readiness_section(
    app: AppState,
    ob: Value,
    cfg: &Value,
    qbit_snaps: &[Value],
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
    let clients = summarize_download_clients(cfg, qbit_snaps);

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

    let idx_ready = b_field(&indexers, &["ready"]);
    let idx_native = i_field(&indexers, &["native_count"]);
    let idx_total = i_field(&indexers, &["total_count"]);
    let btn_native = b_field(&indexers, &["btn_native"]);
    let ptp_native = b_field(&indexers, &["ptp_native"]);
    let dup_prowlarr = b_field(&indexers, &["duplicate_prowlarr_detected"]);

    let meta_ready = b_field(&metadata, &["ready"]);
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

    let ai_ready = b_field(&assistant, &["ready"]);
    let ai_url = s_field(&assistant, &["url"]).to_string();
    let ai_err = ptr_str(&assistant, "/health/error");

    let vault_ok = configured > 0 && attention.is_empty();
    let roots_ok = roots.ready();
    let clients_ok = clients.ready(!qbit_snaps.is_empty());
    let (core_done, core_total, opt_done, opt_total) = compute_readiness_counts(
        [vault_ok, roots_ok, clients_ok, idx_ready, meta_ready],
        [
            plex_conn,
            email_ready,
            irc_conn || bridge_ready || irc_mod,
            ai_ready,
        ],
    );
    let core_pct = pct_of(core_done, core_total);
    let core_ok = core_done >= core_total && core_total > 0;
    let opt_pct = pct_of(opt_done, opt_total);

    let meters = d::el(
        "two-col",
        vec![
            readiness_meter_tile(ReadinessMeter {
                title: "Core Stack Readiness",
                badge_tone: if core_ok { "ok" } else { "warn" },
                badge_lbl: crate::api::sbuf!(core_done, " / ", core_total, " ready"),
                pct: core_pct,
                bar_tone: if core_ok { "ok" } else { "accent" },
                now: core_done,
                max: core_total,
                hint: "Vault, Storage & Media Roots, Download Clients, Indexers & Metadata",
            }),
            readiness_meter_tile(ReadinessMeter {
                title: "Optional Capabilities",
                badge_tone: if opt_done == opt_total { "ok" } else { "info" },
                badge_lbl: crate::api::sbuf!(opt_done, " / ", opt_total, " active"),
                pct: opt_pct,
                bar_tone: if opt_done == opt_total { "ok" } else { "info" },
                now: opt_done,
                max: opt_total,
                hint: "Plex Media Server, Email & Alerts, IRC Racer & AI Assistant",
            }),
        ],
    );

    let blocked_view = if blocked_chans.is_empty() {
        d::div_t("field-hint", "Blocked Outbound Channels: 0".to_string())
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

    let safety_box = d::el(
        "subbox stack",
        vec![
            d::el(
                "row",
                vec![
                    d::el(
                        "flex",
                        vec![
                            d::icon(IconKind::Shield, 15),
                            d::strong_cls("fs-13", "Safety Posture".to_string()),
                        ],
                    ),
                    d::el(
                        "flex wrap",
                        vec![
                            d::badge_icon(
                                if lock_mut { "warn" } else { "ok" },
                                if lock_mut {
                                    "Runtime Mutations Locked"
                                } else {
                                    "Runtime Mutations Unlocked"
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
                            d::status_badge(
                                if qbit_ro { "info" } else { "accent" },
                                if qbit_ro {
                                    "qBit Read-Only".to_string()
                                } else if qbit_cats.is_empty() {
                                    "qBit Live".to_string()
                                } else {
                                    crate::api::fmt_wrap(
                                        "qBit Scoped (",
                                        &(qbit_cats.len()),
                                        " cats)",
                                    )
                                },
                            ),
                            bool_badge(
                                racer_listen,
                                "info",
                                "warn",
                                "Racer Listen-Only",
                                "Racer Live",
                            ),
                        ],
                    ),
                ],
            ),
            blocked_view,
        ],
    );

    // An unused integration is not an incomplete setup step.
    let vault_badge = if !attention.is_empty() {
        d::status_badge("warn", "Needs attention".into())
    } else if verified > 0 && verified == configured {
        d::status_badge("ok", "Verified".into())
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
        "Secrets Vault",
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
        .take(2)
        .map(|p| {
            d::span_t(
                "badge mono trunc sensitive-text",
                crate::api::fmt_pre("media: ", p),
            )
        })
        .collect();
    root_preview.extend(roots.download_roots.iter().take(2).map(|p| {
        d::span_t(
            "badge mono trunc sensitive-text",
            crate::api::fmt_pre("dl: ", p),
        )
    }));
    let roots_tile = readiness_tile(
        "Storage & Media Roots",
        d::status_badge(
            if roots_ok {
                "ok"
            } else if !cfg_ready {
                "info"
            } else {
                "warn"
            },
            if roots_ok {
                crate::api::sbuf!(
                    roots.media_roots.len(),
                    " media · ",
                    roots.download_roots.len(),
                    " download"
                )
            } else if !cfg_ready {
                "Loading".to_string()
            } else {
                "Needs Roots".to_string()
            },
        ),
        vec![
            d::div_t(
                "field-hint",
                if !cfg_ready {
                    "Loading storage.media_roots & storage.download_roots...".to_string()
                } else if roots_ok {
                    crate::api::fmt_pre("Import mode: ", &(roots.import_mode))
                } else {
                    "Configure storage.media_roots & storage.download_roots in monarr.toml."
                        .to_string()
                },
            ),
            d::el("flex wrap", root_preview),
        ],
        nav_footer(
            "btn xs",
            "Open Storage",
            app,
            Route::Library(LibraryTab::Storage),
        ),
    );

    let total_dl = clients.total_configured();
    let clients_tile = readiness_tile(
        "Download Clients",
        d::status_badge(
            if clients_ok {
                "ok"
            } else if !cfg_ready && total_dl == 0 {
                "info"
            } else {
                "warn"
            },
            if clients_ok {
                crate::api::fmt_wrap("", &(total_dl), " configured")
            } else if !cfg_ready && total_dl == 0 {
                "Loading".to_string()
            } else if total_dl > 0 {
                "Unreachable".to_string()
            } else {
                "None Configured".to_string()
            },
        ),
        vec![
            d::el(
                "flex wrap",
                vec![
                    d::span_t(
                        "badge mono",
                        crate::api::sbuf!(
                            "qBit: ",
                            clients.qbit_reachable,
                            "/",
                            clients.qbit_configured
                        ),
                    ),
                    d::span_t(
                        "badge mono",
                        crate::api::fmt_pre("Usenet: ", &(clients.usenet_servers)),
                    ),
                    d::span_t(
                        "badge mono",
                        crate::api::fmt_pre("Transmission: ", &(clients.transmission_configured)),
                    ),
                ],
            ),
            d::div_t(
                "field-hint",
                if total_dl == 0 && cfg_ready {
                    "Add a qBittorrent instance below or configure Usenet/Transmission.".to_string()
                } else {
                    "BitTorrent & Usenet acquisition transports".to_string()
                },
            ),
        ],
        nav_footer(
            "btn xs",
            "Open Transfers",
            app,
            Route::Pipeline(PipelineTab::Transfers),
        ),
    );

    let mut idx_body = vec![d::el(
        "flex wrap",
        vec![
            bool_badge(btn_native, "ok", "info", "BTN Native", "BTN Native: Off"),
            bool_badge(ptp_native, "ok", "info", "PTP Native", "PTP Native: Off"),
        ],
    )];
    if dup_prowlarr {
        idx_body.push(d::el(
            "banner warn p-7-10 fs-12",
            vec![d::span_t(
                "",
                "Duplicate Prowlarr indexers detected alongside native sources.".to_string(),
            )],
        ));
    }
    let idx_tile = readiness_tile(
        "Indexers",
        d::status_badge(
            if idx_ready { "ok" } else { "warn" },
            if idx_ready {
                crate::api::sbuf!(idx_native, " native · ", idx_total, " total")
            } else {
                "None Ready".to_string()
            },
        ),
        idx_body,
        nav_footer(
            "btn xs",
            "Manage Indexers",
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
            d::el(
                "row fs-12",
                vec![
                    d::span_t("field-hint", lbl.to_string()),
                    d::span_t("mono", crate::api::fmt_suf(&(fmt_fixed1(pct)), "%")),
                ],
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
        "Metadata & Artwork",
        bool_badge(meta_ready, "ok", "warn", "TMDB Ready", "TMDB Missing"),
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
        ],
        d::el(
            "row mt-a",
            vec![
                d::span_t("badge", crate::api::fmt_pre("Sidecar: ", &(sidecar_lbl))),
                nav_btn(
                    "btn xs",
                    "Open Library",
                    app,
                    Route::Library(LibraryTab::All),
                ),
            ],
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
            d::el("mw-0 maxw-full", vec![plex_label]),
            d::div_t(
                "field-hint mono",
                crate::api::sbuf!(plex_sections, " libraries · ", plex_synced, " items synced"),
            ),
        ],
        nav_footer("btn xs", "Configure", app, Route::Ops(OpsTab::Plex)),
    );

    let mut email_badges = vec![bool_badge(
        dkim_req,
        "ok",
        "warn",
        "DKIM/SPF Enforced",
        "DKIM/SPF Relaxed",
    )];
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
                "Ready"
            } else if irc_mod {
                "Module Active"
            } else {
                "Optional"
            }
            .to_string(),
        ),
        vec![d::el(
            "flex wrap",
            vec![
                bool_badge(irc_mod, "ok", "info", "Module On", "Module Off"),
                bool_badge(irc_conn, "ok", "info", "IRC Connected", "IRC Offline"),
                bool_badge(bridge_ready, "ok", "info", "Bridge Ready", "Bridge Off"),
            ],
        )],
        nav_footer("btn xs", "Open Racer", app, Route::Ops(OpsTab::Automation)),
    );

    let mut ai_body = vec![opt_title_div(
        app,
        ai_url,
        "No sidecar URL configured",
        "field-hint mono trunc sensitive-text",
    )];
    if !ai_ready && !ai_err.is_empty() {
        let t = ai_err.clone();
        ai_body.push(crate::views::ops::div_safe_title(
            app,
            "field-hint trunc sensitive-text",
            t,
            ai_err,
        ));
    }
    let ai_tile = readiness_tile(
        "AI Assistant",
        bool_badge(ai_ready, "ok", "info", "Online", "Offline"),
        ai_body,
        nav_footer("btn xs", "Configure", app, Route::Ops(OpsTab::Plex)),
    );

    d::el(
        "stack",
        vec![
            meters,
            safety_box,
            d::el(
                "auto-grid",
                vec![
                    vault_tile,
                    roots_tile,
                    clients_tile,
                    idx_tile,
                    meta_tile,
                    plex_tile,
                    email_tile,
                    irc_tile,
                    ai_tile,
                ],
            ),
            d::raw_json(ob, "Inspect raw onboarding JSON"),
        ],
    )
}

fn render_port_summary(out: Value) -> AnyView {
    let dry_run = b_field(&out, &["dry_run"]);
    let det = ptr_i64_or(&out, "/discovery/detected_count", "detected_count");
    let cfg = ptr_i64_or(&out, "/discovery/configured_count", "configured_count");
    let toggled = str_list(&out, "modules_toggled");
    let skip_reason = s_field(&out, &["module_toggle_skipped_reason"]).to_string();
    let idx_err = ptr_str(&out, "/indexers_sync/error");
    let lib_err = ptr_str(&out, "/library_discover/error");

    let mut kids = vec![d::el(
        "row",
        vec![
            d::strong_t("Last Shadow Port Summary".to_string()),
            d::el(
                "flex wrap",
                vec![
                    bool_badge(
                        dry_run,
                        "info",
                        "ok",
                        "Dry-Run Preview",
                        "Read-Only Mirror Complete",
                    ),
                    d::span_t(
                        "badge mono",
                        crate::api::sbuf!(det, " detected · ", cfg, " configured"),
                    ),
                ],
            ),
        ],
    )];
    if !toggled.is_empty() {
        let mut row_kids = vec![d::span_t("field-hint", "Modules enabled:".to_string())];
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
    kids.push(d::raw_json(out, "Inspect raw shadow port JSON"));
    d::el("subbox stack", kids)
}

fn collect_cfg_qbit_instances(cfg: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let Some(clients) = cfg.get("clients") else {
        return out;
    };
    if let Some(primary) = clients.get("qbittorrent") {
        if primary.is_object() && !s_field(primary, &["url"]).is_empty() {
            out.push(primary.clone());
        }
    }
    for inst in arr_field(clients, &["qbittorrent_instances"]) {
        if inst.is_object() && !s_field(inst, &["url"]).is_empty() {
            out.push(inst.clone());
        }
    }
    out
}

fn cfg_instance_id(v: &Value, idx: usize) -> String {
    let raw = s_field(v, &["id", "instance_id"]).trim();
    if !raw.is_empty() {
        raw.to_string()
    } else if idx == 0 {
        "primary".to_string()
    } else {
        crate::api::fmt_pre("qbit-", &(idx + 1))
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
            crate::api::fmt_wrap("Connection OK (", &(lat), " ms)")
        } else if reach {
            "Auth Rejected".to_string()
        } else {
            "Unreachable".to_string()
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
            return Err("Enter an Instance ID (e.g. primary)");
        }
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err("Base URL must start with http:// or https://");
        }
        if url.contains('@') {
            return Err("Do not embed credentials in URL; use the Write-Only Vault Password field");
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
            return Err("Profile dir and binary path cannot contain '..'");
        }
        let ak = self.api_key.get_untracked().trim().to_string();
        if !ak.is_empty() && !is_valid_qbit_api_key_fmt(&ak) {
            return Err("API key must match qbt_<28 alphanumeric chars> (32 chars total)");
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
    let key = crate::api::fmt_wrap("clients.qbittorrent.", id, suffix);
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

fn open_qbit_prefs(app: AppState, id: String) {
    app.qbit_active_instance.set(id);
    app.qbit_drawer_open.set(true);
    app.navigate(Route::Pipeline(PipelineTab::Transfers));
}

#[inline(never)]
fn render_qbit_fleet_card(app: AppState, live_cfg: RwSignal<Value>) -> AnyView {
    let cfg_loaded = d::sig_bool(false);
    let cfg_err = d::sig_opt_str();
    let cfg_seq = RwSignal::new(0u64);
    let form_open = d::sig_bool(false);
    let editing_orig_id = d::sig_opt_str();
    let form = QbitFormSignals::new();
    let map_rem_in = d::sig_str("");
    let map_loc_in = d::sig_str("");

    let busy = d::sig_bool(false);
    let test_out = d::sig_null();
    let diag_out = d::sig_null();
    let diag_err = d::sig_opt_str();
    let verify_out = d::sig_null();
    let diag_inst = d::sig_str("");
    let diag_seq = RwSignal::new(0u64);
    let last_esc = RwSignal::new(app.escape_tick.get_untracked());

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
        fetch_qbit_instances(app);
        reload_cfg();
    });

    Effect::new(move |_| {
        let esc = app.escape_tick.get();
        if esc != last_esc.get_untracked() {
            last_esc.set(esc);
            if form_open.get_untracked() && app.danger_confirm.get_untracked().is_none() {
                form.clear_secrets();
                form_open.set(false);
            }
        }
    });

    let patch_fleet_list = move |list: Vec<Value>, ok_msg: &'static str| {
        spawn_req_cb(
            app,
            "PATCH",
            "/api/v1/config".to_string(),
            Some(crate::views::ops::qbit_fleet_patch(&list)),
            Some(busy),
            "Save qBit fleet failed",
            Box::new(move |_| {
                app.toast("ok", ok_msg);
                let _ = form_open.try_set(false);
                form.clear_secrets();
                app.trigger_refresh();
            }),
        );
    };

    let open_edit_for = move |id: String| {
        if !cfg_loaded.get_untracked() {
            app.toast(
                "warn",
                "Configuration is still loading or failed; retry before editing.",
            );
            return;
        }
        let cfg = live_cfg.get_untracked();
        let cfg_list = collect_cfg_qbit_instances(&cfg);
        let found = cfg_list
            .iter()
            .enumerate()
            .find(|(idx, v)| cfg_instance_id(v, *idx) == id)
            .map(|(_, v)| v.clone())
            .or_else(|| {
                app.qbit_instances.with_untracked(|snaps| {
                    snaps
                        .iter()
                        .find(|s| s_field(s, &["instance_id"]) == id)
                        .cloned()
                })
            });
        if let Some(v) = found {
            editing_orig_id.set(Some(id.clone()));
            form.load_from_value(id, &v);
            form_open.set(true);
        }
    };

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
            "Path/EXDEV verify failed",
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
                "qBittorrent Fleet & Path Diagnostics",
                "Manage qBittorrent 4.x/5.x instances, write-only Vault passwords, remote-to-local path mappings & live hardlink/EXDEV verification",
                vec![
                    d::btn_dyn(
                        || "btn sm primary",
                        move || !cfg_loaded.get() || busy.get(),
                        || "Add qBit Instance".to_string(),
                        move || {
                            if !cfg_loaded.get_untracked() {
                                return;
                            }
                            editing_orig_id.set(None);
                            let n = app.qbit_instances.with_untracked(Vec::len);
                            let next_id = if n == 0 {
                                "primary".to_string()
                            } else {
                                crate::api::fmt_pre("qbit-", &(n + 1))
                            };
                            form.reset_for_new(next_id);
                            test_out.set(Value::Null);
                            form_open.set(true);
                        },
                    ),
                    d::btn_icon(
                        "btn sm",
                        IconKind::Refresh,
                        14,
                        "Refresh Fleet",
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
                    return d::div_t("field-hint", "Loading live config before enabling fleet mutations...".to_string());
                }
                d::empty()
            })),
            d::dyn_v_boxed(Box::new(move || {
                let snaps = app.qbit_instances.get();
                let fleet_err = app.qbit_fleet_error.get();
                if snaps.is_empty() {
                    if let Some(err) = fleet_err {
                        return warn_banner_pre("qBittorrent fleet refresh failed: ", &err);
                    }
                    return d::empty_state(
                        "No qBittorrent instances configured",
                        "Click 'Add qBit Instance' above to connect qBittorrent 4.x or 5.x with Vault credentials and path mappings.",
                    );
                }
                let mut cards: Vec<AnyView> = Vec::with_capacity(snaps.len() + 1);
                if let Some(err) = fleet_err {
                    cards.push(warn_banner_pre(
                        "qBittorrent fleet poll failed (showing last known state): ",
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
                            badges.push(d::status_badge("warn", "Read-Only".to_string()));
                        }

                        let id_diag = id.clone();
                        let id_ed = id.clone();
                        let id_pref = id.clone();
                        let id_del = id.clone();
                        let id_lbl_diag = format!("Health and EXDEV for {title}");
                        let id_lbl_pref = format!("VPN and prefs for {title}");
                        let id_lbl_ed = format!("Edit {title}");
                        let id_lbl_del = format!("Remove {title}");
                        let title_del = title.clone();
                        d::el(
                            "subbox stack g-8",
                            vec![
                                d::el(
                                    "row",
                                    vec![
                                        d::el(
                                            "stack g-4 mw-0 f-1",
                                            vec![
                                                d::el(
                                                    "flex wrap g-6 ai-c",
                                                    std::iter::once(d::strong_cls("sensitive-text", title))
                                                        .chain(badges)
                                                        .collect(),
                                                ),
                                                d::div_t(
                                                    "field-hint mono sensitive-text trunc",
                                                    crate::api::sbuf!(url, " · ", t_cnt, " torrent(s) · ", m_cnt, " path map(s)"),
                                                ),
                                            ],
                                        ),
                                        d::el(
                                            "flex wrap g-4",
                                            vec![
                                                d::btn_aria_boxed(
                                                    "btn xs primary",
                                                    "Health & EXDEV".to_string(),
                                                    id_lbl_diag,
                                                    String::new(),
                                                    busy.get_untracked(),
                                                    Box::new(move || run_full_diag(id_diag.clone())),
                                                ),
                                                d::btn_aria_boxed(
                                                    "btn xs",
                                                    "VPN & Prefs".to_string(),
                                                    id_lbl_pref,
                                                    String::new(),
                                                    false,
                                                    Box::new(move || {
                                                        open_qbit_prefs(app, id_pref.clone());
                                                    }),
                                                ),
                                                d::btn_aria_boxed(
                                                    "btn xs",
                                                    "Edit".to_string(),
                                                    id_lbl_ed,
                                                    String::new(),
                                                    !cfg_loaded.get_untracked(),
                                                    Box::new(move || {
                                                        open_edit_for(id_ed.clone());
                                                    }),
                                                ),
                                                d::btn_aria_boxed(
                                                    "btn xs danger",
                                                    "Remove".to_string(),
                                                    id_lbl_del,
                                                    String::new(),
                                                    !cfg_loaded.get_untracked() || busy.get_untracked(),
                                                    Box::new(move || {
                                                        if !cfg_loaded.get_untracked() {
                                                            app.toast("warn", "Configuration is not loaded yet; retry before removing.");
                                                            return;
                                                        }
                                                        let cfg = live_cfg.get_untracked();
                                                        let all = collect_cfg_qbit_instances(&cfg);
                                                        let is_primary = all.first().is_some_and(|v| cfg_instance_id(v, 0) == id_del);
                                                        let remaining: Vec<Value> = all
                                                            .into_iter()
                                                            .enumerate()
                                                            .filter(|(idx, v)| {
                                                                cfg_instance_id(v, *idx) != id_del
                                                            })
                                                            .map(|(_, v)| v)
                                                            .collect();
                                                        let promo = if is_primary && !remaining.is_empty() {
                                                            " Removing primary promotes the next instance to primary."
                                                        } else if remaining.is_empty() {
                                                            " This removes the last qBittorrent instance and stops Guardian/transfer monitoring."
                                                        } else {
                                                            ""
                                                        };
                                                        let blast = format!(
                                                            "{t_cnt} active torrent(s), {m_cnt} path map(s), {} remaining instance(s).{promo}",
                                                            remaining.len()
                                                        );
                                                        app.danger_confirm.set(Some(crate::state::DangerConfirmReq {
                                                            title: format!("Remove qBittorrent instance {title_del}?"),
                                                            subtitle: format!("Instance ID: {id_del}"),
                                                            blast_summary: blast,
                                                            confirm_label: "Remove Instance".to_string(),
                                                            ack_label: Some("I understand this updates the live qBittorrent fleet config.".to_string()),
                                                            endpoint: "/api/v1/config".to_string(),
                                                            method: "PATCH".to_string(),
                                                            payload: crate::views::ops::qbit_fleet_patch(&remaining),
                                                            on_done_msg: "qBittorrent instance removed".to_string(),
                                                        }));
                                                    }),
                                                ),
                                            ],
                                        ),
                                    ],
                                ),
                            ],
                        )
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
                    d::el(
                        "stack g-6",
                        vec![
                            card,
                            warn_banner_pre(
                                "IP audit refresh failed (showing last known state): ",
                                &err,
                            ),
                        ],
                    )
                } else {
                    card
                }
            })),
            d::show_if_boxed(
                Box::new(move || form_open.get()),
                Box::new(move || {
                    d::el(
                        "subbox stack g-10",
                        vec![
                            d::el(
                                "row",
                                vec![
                                    d::strong_t(if editing_orig_id.get().is_some() {
                                        "Edit qBittorrent Instance".to_string()
                                    } else {
                                        "Add qBittorrent Instance".to_string()
                                    }),
                                    d::btn("btn xs ghost", "Close Form", move || {
                                        form.clear_secrets();
                                        form_open.set(false);
                                    }),
                                ],
                            ),
                            d::el(
                                "two-col sensitive-text",
                                vec![
                                    d::field_input("Instance ID", "primary", form.id),
                                    d::field_input("Display Name (optional)", "Home NAS qBit", form.name),
                                    d::field_select(
                                        "Deployment Mode",
                                        form.mode,
                                        &[
                                            ("external", "External (BYO qBittorrent)"),
                                            ("sidecar", "Sidecar (Docker Compose)"),
                                            ("managed", "Managed (Local Supervisor)"),
                                        ],
                                    ),
                                    d::field_input("Base URL", "http://127.0.0.1:8080", form.url),
                                    d::field_input("Username", "admin", form.user),
                                    d::field_input_ty(
                                        "Password (Write-Only AES-256-GCM Vault)",
                                        "password",
                                        "Leave blank to keep existing secret",
                                        form.pass,
                                    ),
                                    d::field_input_ty(
                                        "WebUI API Key (Write-Only Vault, qBit 5.2+)",
                                        "password",
                                        "qbt_<28 chars> (leave blank to keep)",
                                        form.api_key,
                                    ),
                                    d::field_input("Default Category (optional)", "tv-sonarr", form.def_cat),
                                    d::field_input(
                                        "Profile Dir (same-host DB/managed, optional)",
                                        "/data/qbit-profile",
                                        form.profile_dir,
                                    ),
                                    d::field_input(
                                        "Binary Path (managed mode, optional)",
                                        "/data/bin/qbittorrent-nox",
                                        form.binary_path,
                                    ),
                                    d::field_select(
                                        "libtorrent Series (pinned v5.3.1)",
                                        form.lt_series,
                                        &[
                                            ("", "Auto / Default"),
                                            ("lt21", "libtorrent 2.1.3"),
                                            ("lt20", "libtorrent 2.0.16"),
                                            ("lt12", "libtorrent 1.2.20"),
                                        ],
                                    ),
                                ],
                            ),
                            d::el(
                                "flex wrap g-10",
                                vec![
                                    d::checkbox_row(
                                        "check-row",
                                        "AutoRun HMAC Completion Hook (read-only helper)",
                                        form.hook_en,
                                    ),
                                    d::checkbox_row(
                                        "check-row",
                                        "Adaptive Speed Tuner (Discounted-UCB)",
                                        form.tuner_en,
                                    ),
                                    d::checkbox_row(
                                        "check-row",
                                        "Tuner Dry-Run Advisory Mode",
                                        form.tuner_dry,
                                    ),
                                ],
                            ),
                            d::el(
                                "two-col",
                                vec![
                                    d::checkbox_row(
                                        "check-row",
                                        "Read-Only Mode (block mutations unless allowlisted)",
                                        form.ro,
                                    ),
                                    d::field_input(
                                        "Allowed Write Categories (comma-sep)",
                                        "tv-sonarr, movies-radarr",
                                        form.cats,
                                    ),
                                ],
                            ),
                            d::el(
                                "subbox stack g-6",
                                vec![
                                    d::span_t(
                                        "field-label",
                                        "Remote-to-Local Path Mappings (qBit path → Monarr local path)"
                                            .to_string(),
                                    ),
                                    d::el(
                                        "flex wrap g-6",
                                        vec![
                                            d::input_sig(
                                                "text",
                                                "input-sm sensitive-text f-1",
                                                "Remote prefix (e.g. /downloads)",
                                                map_rem_in,
                                            ),
                                            d::input_sig(
                                                "text",
                                                "input-sm sensitive-text f-1",
                                                "Local prefix (e.g. /mnt/nas/downloads)",
                                                map_loc_in,
                                            ),
                                            d::btn("btn xs", "+ Add Mapping", move || {
                                                let r = map_rem_in.get_untracked().trim().to_string();
                                                let l = map_loc_in.get_untracked().trim().to_string();
                                                if r.is_empty() || l.is_empty() {
                                                    app.toast("warn", "Enter both remote and local prefixes");
                                                    return;
                                                }
                                                if r.contains("..") || l.contains("..") {
                                                    app.toast("danger", "Path mappings cannot contain '..'");
                                                    return;
                                                }
                                                form.maps.update(|v| v.push((r, l)));
                                                map_rem_in.set(String::new());
                                                map_loc_in.set(String::new());
                                            }),
                                        ],
                                    ),
                                    d::dyn_v_boxed(Box::new(move || {
                                        let maps = form.maps.get();
                                        if maps.is_empty() {
                                            return d::div_t(
                                                "field-hint",
                                                "No path mappings (required only when qBit runs in a container/remote host with different mount paths).".to_string(),
                                            );
                                        }
                                        let rows: Vec<AnyView> = maps
                                            .into_iter()
                                            .enumerate()
                                            .map(|(idx, (r, l))| {
                                                d::el(
                                                    "row",
                                                    vec![
                                                        d::span_t(
                                                            "mono sensitive-text fs-12",
                                                            crate::api::sbuf!(r, " → ", l),
                                                        ),
                                                        d::btn_aria_boxed(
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
                                                        ),
                                                    ],
                                                )
                                            })
                                            .collect();
                                        d::el("stack g-4", rows)
                                    })),
                                ],
                            ),
                            d::el(
                                "flex wrap g-6",
                                vec![
                                    d::btn_busy_lbl(
                                        "btn sm",
                                        "Test Connection",
                                        "Testing...",
                                        Box::new(move || busy.get()),
                                        Box::new(move || {
                                            let mut cfg_obj = match form.build_payload() {
                                                Ok(v) => v,
                                                Err(msg) => {
                                                    app.toast("warn", msg);
                                                    return;
                                                }
                                            };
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
                                                Some(busy),
                                                "Connection test failed",
                                                Box::new(move |v| {
                                                    let _ = test_out.try_set(v);
                                                }),
                                            );
                                        }),
                                    ),
                                    d::btn_busy_dis(
                                        "btn sm primary",
                                        "Save Instance",
                                        "Saving...",
                                        Box::new(move || busy.get()),
                                        Box::new(move || !cfg_loaded.get() || busy.get()),
                                        Box::new(move || {
                                            if !cfg_loaded.get_untracked() {
                                                app.toast("warn", "Configuration is not loaded yet; retry before saving.");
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
                                            let match_key = orig.unwrap_or_else(|| id.clone());
                                            if let Some(pos) = list
                                                .iter()
                                                .enumerate()
                                                .position(|(i, v)| cfg_instance_id(v, i) == match_key)
                                            {
                                                list[pos] = new_obj;
                                            } else {
                                                list.push(new_obj);
                                            }
                                            let id_for_ak = id.clone();
                                            save_qbit_vault_secret(
                                                app,
                                                &id,
                                                ".password",
                                                pw,
                                                busy,
                                                "Save Vault password failed",
                                                Box::new(move || {
                                                    save_qbit_vault_secret(
                                                        app,
                                                        &id_for_ak,
                                                        ".api_key",
                                                        ak,
                                                        busy,
                                                        "Save Vault API key failed",
                                                        Box::new(move || {
                                                            patch_fleet_list(
                                                                list,
                                                                "qBittorrent instance saved & hot-reloaded",
                                                            );
                                                        }),
                                                    );
                                                }),
                                            );
                                        }),
                                    ),
                                ],
                            ),
                            d::dyn_v_boxed(Box::new(move || render_qbit_test_result(&test_out.get()))),
                        ],
                    )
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
                let mut kids = vec![d::el(
                    "row",
                    vec![
                        d::strong_t(crate::api::fmt_pre("Diagnostic Results", &(if id_edit.is_empty() {
                                String::new()
                            } else {
                                crate::api::fmt_pre(" · ", &(id_edit))
                            }))),
                        d::el(
                            "flex wrap g-4",
                            vec![
                                d::btn("btn xs", "Edit Path Mappings", move || {
                                    open_edit_for(id_edit.clone());
                                }),
                                d::btn("btn xs", "Open VPN & Prefs", move || {
                                    open_qbit_prefs(app, id_prefs.clone());
                                }),
                                d::btn("btn xs ghost", "Dismiss", move || {
                                    diag_err.set(None);
                                    diag_out.set(Value::Null);
                                    verify_out.set(Value::Null);
                                }),
                            ],
                        ),
                    ],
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
    let app = expect_context::<AppState>();
    let live_cfg = d::sig_null();
    let onboarding = d::sig_null();
    let onboarding_err = d::sig_opt_str();
    let eco = d::sig_null();
    let eco_err = d::sig_opt_str();
    let arr_apps = d::sig_vals();
    let arr_err = d::sig_opt_str();
    let setup_seq = RwSignal::new(0u64);
    let port_out = d::sig_null();
    let port_busy = d::sig_bool(false);
    let mod_search = d::sig_str("");

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let seq = setup_seq.get_untracked().wrapping_add(1);
        setup_seq.set(seq);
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

    let onboarding_card = d::el(
        "card",
        vec![
            d::card_head(
                "Stack Onboarding & Readiness",
                "Actionable readiness across Vault, Storage Roots, Download Clients, Indexers, Metadata & Optional Integrations",
                vec![d::btn_icon(
                    "btn sm",
                    IconKind::Refresh,
                    14,
                    "Refresh",
                    Box::new(move || app.trigger_refresh()),
                )],
            ),
            d::dyn_v_boxed(Box::new(move || {
                let ob = onboarding.get();
                let cfg = live_cfg.get();
                let qbit_snaps = app.qbit_instances.get();
                if ob.is_null() {
                    if let Some(err) = onboarding_err.get() {
                        return d::el(
                            "banner warn",
                            vec![
                                d::span_t("", crate::api::fmt_pre("Could not load onboarding status: ", &(err))),
                                d::btn_boxed(
                                    "btn xs",
                                    "Retry".to_string(),
                                    false,
                                    Box::new(move || app.trigger_refresh()),
                                ),
                            ],
                        );
                    }
                    return d::el(
                        "stack",
                        vec![
                            d::el("skeleton w-60p", vec![]),
                            d::el("skeleton w-full h-72", vec![]),
                        ],
                    );
                }
                render_readiness_section(app, ob, &cfg, &qbit_snaps)
            })),
        ],
    );

    let modules_card = d::el(
        "card",
        vec![
            d::card_head(
                "Runtime Modules Matrix",
                "6 backend capability archetypes · compiled, enabled, healthy, qualified & restart status",
                vec![
                    d::dyn_v_boxed(Box::new(move || {
                        let (run, comp, unhealthy, not_comp) = app.module_counts();
                        d::status_badge(
                            if unhealthy > 0 { "warn" } else { "ok" },
                            crate::api::sbuf!(
                                run,
                                " running / ",
                                comp,
                                " compiled / ",
                                comp + not_comp,
                                " total"
                            ),
                        )
                    })),
                    d::input_sig(
                        "search",
                        "input-sm mw-210",
                        "Search name, alias, archetype, parity...",
                        mod_search,
                    ),
                ],
            ),
            d::dyn_v_boxed(Box::new(move || {
                let eco_val = eco.get();
                let live_mods = app.modules.get();
                let q = mod_search.get();
                let groups = build_ecosystem_groups(&eco_val, &live_mods, &q);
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
                    let shown = compiled_in_grp.len();
                    let header = d::el(
                        "row",
                        vec![
                            d::el(
                                "stack g-2",
                                vec![
                                    d::span_t("field-label caps", grp.title),
                                    if !grp.description.is_empty() {
                                        d::div_t("field-hint", grp.description)
                                    } else {
                                        d::empty()
                                    },
                                ],
                            ),
                            d::span_t(
                                "badge mono",
                                crate::api::sbuf!(shown, " / ", grp.total_count),
                            ),
                        ],
                    );
                    domain_sections.push(d::el(
                        "stack g-8",
                        vec![
                            header,
                            d::el(
                                "auto-grid",
                                compiled_in_grp
                                    .into_iter()
                                    .map(|(m, st)| {
                                        render_module_card(app, m, st)
                                    })
                                    .collect(),
                            ),
                        ],
                    ));
                }

                let mut wrap = vec![if domain_sections.is_empty() && uncompiled_mods.is_empty() {
                    d::empty_state(
                        "No matching runtime modules",
                        "Clear the search filter to view all 6 ecosystem archetypes and 26 capabilities.",
                    )
                } else {
                    d::el("stack g-14", domain_sections)
                }];

                if !uncompiled_mods.is_empty() {
                    let cnt = uncompiled_mods.len();
                    let cards: Vec<AnyView> = uncompiled_mods
                        .into_iter()
                        .map(|m| {
                            render_module_card(app, m, ModuleStatus::NotCompiled)
                        })
                        .collect();
                    wrap.push(d::details_box(
                        "debug-raw",
                        "",
                        d::text_s(crate::api::fmt_wrap(
                            "Not compiled in this build (",
                            &(cnt),
                            ")",
                        )),
                        vec![d::el("auto-grid mt-10", cards)],
                    ));
                }

                d::el("stack", wrap)
            })),
        ],
    );

    let discover_card = d::el(
        "card",
        vec![
            d::card_head(
                "Local *arr Discovery & Read-Only Shadow Port",
                "Probe companion services and mirror catalogs, profiles, CFs & indexers safely",
                vec![
                    d::btn_boxed(
                        "btn sm",
                        "Scan Stack".to_string(),
                        false,
                        Box::new(move || app.trigger_refresh()),
                    ),
                    d::btn_busy_lbl(
                        "btn sm primary",
                        "Shadow Port (Read-Only)",
                        "Porting...",
                        Box::new(move || port_busy.get()),
                        Box::new(move || {
                            spawn_req_cb(
                                app,
                                "POST",
                                "/api/v1/arr/port".to_string(),
                                Some(json!({ "read_only": true })),
                                Some(port_busy),
                                "Shadow port failed",
                                Box::new(move |v| {
                                    let partial = ["/indexers_sync/error", "/library_discover/error"]
                                        .iter()
                                        .any(|path| !ptr_str(&v, path).is_empty());
                                    let _ = port_out.try_set(v);
                                    if partial {
                                        app.toast("warn", "Shadow *arr port incomplete. See the summary.");
                                    } else {
                                        app.toast("ok", "Shadow *arr port complete");
                                    }
                                    app.trigger_refresh();
                                }),
                            );
                        }),
                    ),
                    nav_btn(
                        "btn sm",
                        "Open Transition Studio ->",
                        app,
                        Route::Settings(SettingsTab::Transition),
                    ),
                ],
            ),
            d::el(
                "explainer-banner",
                vec![d::el(
                    "explainer-banner-body",
                    vec![d::span_kids(
                        "explainer-banner-text",
                        vec![
                            d::strong_t("Shadow Port (Read-Only): ".to_string()),
                            d::text(
                                "one-shot catalog & indexer mirror into Monarr with zero writes to legacy apps. ",
                            ),
                            d::strong_t("Open Transition Studio ->: ".to_string()),
                            d::text(
                                "guided 4-step migration with hardlink verification, parity scoring, and rollback.",
                            ),
                        ],
                    )],
                )],
            ),
            d::dyn_v_boxed(Box::new(move || {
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
                        "Start services locally and click Scan Stack, or expand undetected apps below.",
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
            })),
            d::show_if_boxed(
                Box::new(move || !port_out.get().is_null()),
                Box::new(move || render_port_summary(port_out.get())),
            ),
        ],
    );

    let qbit_fleet_card = render_qbit_fleet_card(app, live_cfg);

    d::el(
        "page-wrap",
        vec![
            onboarding_card,
            qbit_fleet_card,
            modules_card,
            discover_card,
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_actions_require_runtime_permission_and_preserve_web() {
        assert!(runtime_locked(&json!({})));
        assert!(runtime_locked(&json!({"runtime_mutations_locked":true})));
        assert!(!runtime_locked(&json!({"runtime_mutations_locked":false})));
        let mut row = json!({"id":"web", "enabled":true,"runtime_toggleable":true});
        assert!(module_block(&row, ModuleStatus::Running, false).is_some());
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
        assert_eq!(cfg_instance_id(&list[0], 0), "primary");
        assert_eq!(cfg_instance_id(&list[1], 1), "seedbox");
        assert_eq!(cfg_instance_id(&json!({}), 2), "qbit-3");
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
        let clients = summarize_download_clients(&cfg, &snaps);
        assert_eq!(clients.qbit_configured, 1);
        assert_eq!(clients.qbit_reachable, 1);
        assert_eq!(clients.transmission_configured, 1);
        assert_eq!(clients.usenet_servers, 1);
        assert_eq!(clients.total_configured(), 3);
        assert!(clients.ready(true));

        // Greenfield user without Plex or Email still reaches 5/5 core readiness.
        let (core_done, core_total, opt_done, opt_total) = compute_readiness_counts(
            [true, roots.ready(), clients.ready(true), true, true],
            [false, false, false, false],
        );
        assert_eq!((core_done, core_total), (5, 5));
        assert_eq!((opt_done, opt_total), (0, 4));

        // Missing media_roots or unreachable sole qBit client blocks core readiness.
        let incomplete_roots = summarize_root_folders(&json!({
            "storage": { "media_roots": [], "download_roots": ["/downloads"] }
        }));
        assert!(!incomplete_roots.ready());
        let unreachable_qbit = summarize_download_clients(
            &json!({ "clients": { "qbittorrent": { "url": "http://127.0.0.1:8080" } } }),
            &[json!({ "instance_id": "primary", "reachable": false })],
        );
        assert!(!unreachable_qbit.ready(true));
    }
}
