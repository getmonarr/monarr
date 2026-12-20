pub(crate) mod services;

use crate::api::{
    api_get, api_post, arr_field, b_field, clear_token, fetch_qbit_instances, fetch_qbit_ip_audit,
    fmt_fixed2, fmt_speed, globe_disconnect, i_field, qbit_freshness_visual, qbit_vpn_visual,
    reconnect_events_ws, s_field, spawn_req_cb, stop_events_ws, url_encode,
};
use crate::components::cmd_palette::cmd_palette;
use crate::components::dom::{self, IconKind};
use crate::components::modals::global_modals;
use crate::components::overlays::{danger_confirm_modal, toast_stack, tv_nag_banner};
use crate::json_lite::{json, Value};
use crate::state::{
    incognito_title, parse_module_status, AppState, FetchSeq, HelpContext, LibraryTab, PipelineTab,
    RequestsTab, Route, SettingsTab, WsConnState,
};
use crate::views::settings::SETTINGS_SECTIONS;
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

fn backend_display_name(kind: &str) -> &str {
    match kind.trim() {
        "qbittorrent" => "qBittorrent",
        "transmission" => "Transmission",
        "usenet" => "Usenet",
        other if !other.is_empty() => other,
        _ => "Unknown",
    }
}

fn backend_short_badge(kind: &str) -> &str {
    match kind.trim() {
        "qbittorrent" => "qBit",
        "transmission" => "TR",
        "usenet" => "NZB",
        other if !other.is_empty() => other,
        _ => "BT",
    }
}

fn parse_kib_limit(raw: &str, label: &str) -> Result<u64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(0);
    }
    let kib = trimmed.parse::<u64>().map_err(|_| {
        crate::api::fmt_suf(
            &label,
            " must be a whole number >= 0 (or blank for Unlimited).",
        )
    })?;
    kib.checked_mul(1024)
        .filter(|&bps| bps <= i64::MAX as u64)
        .ok_or_else(|| crate::api::fmt_suf(&label, " is out of range."))
}

fn use_qbit_v2_limits(default_backend: &str, has_qbit_inst: bool) -> bool {
    let def = default_backend.trim();
    has_qbit_inst && (def.is_empty() || def.eq_ignore_ascii_case("qbittorrent"))
}

fn format_staleness_age(last_live_ms: Option<f64>, now_ms: f64) -> String {
    let Some(last) = last_live_ms else {
        return "Live stream unavailable".to_string();
    };
    let age_secs = ((now_ms - last).max(0.0) / 1000.0) as u64;
    if age_secs < 5 {
        "Last live <5s ago".to_string()
    } else if age_secs < 60 {
        crate::api::fmt_wrap("Last live ", &age_secs, "s ago")
    } else if age_secs < 3600 {
        crate::api::fmt_wrap("Last live ", &(age_secs / 60), "m ago")
    } else {
        crate::api::fmt_wrap("Last live ", &(age_secs / 3600), "h ago")
    }
}

fn format_mib_preview(raw_kib: &str) -> String {
    let trimmed = raw_kib.trim();
    if trimmed.is_empty() {
        return "Unlimited".to_string();
    }
    match trimmed.parse::<u64>() {
        Ok(0) => "Unlimited".to_string(),
        Ok(kib) => crate::api::fmt_suf(&(fmt_fixed2(kib as f64 / 1024.0)), " MiB/s"),
        Err(_) => "Invalid".to_string(),
    }
}

fn format_tracker_pin_label(domain: &str) -> String {
    let lc = domain.trim().to_ascii_lowercase();
    if lc.contains("broadcasthe.net") || lc == "btn" {
        "BTN".to_string()
    } else if lc.contains("passthepopcorn.me") || lc == "ptp" {
        "PTP".to_string()
    } else if lc.contains("hdbits.org") || lc == "hdb" {
        "HDB".to_string()
    } else {
        domain.trim().to_string()
    }
}

fn format_tracker_pins_summary(routing: &Value) -> (String, String) {
    let Some(routes) = routing.get("tracker_routes").and_then(Value::as_object) else {
        return (
            "No tracker pins active — new torrents follow the default BT client.".to_string(),
            String::new(),
        );
    };
    if routes.is_empty() {
        return (
            "No tracker pins active — new torrents follow the default BT client.".to_string(),
            String::new(),
        );
    }
    let full_pairs: Vec<String> = routes
        .iter()
        .map(|(domain, backend)| {
            let b = backend.as_str().unwrap_or("");
            crate::api::sbuf!(domain, " → ", backend_display_name(b))
        })
        .collect();
    let short_pairs: Vec<String> = routes
        .iter()
        .take(3)
        .map(|(domain, backend)| {
            let b = backend.as_str().unwrap_or("");
            crate::api::sbuf!(
                format_tracker_pin_label(domain),
                " → ",
                backend_display_name(b)
            )
        })
        .collect();
    let extra = if routes.len() > 3 {
        crate::api::fmt_wrap(" (+", &(routes.len() - 3), " more)")
    } else {
        String::new()
    };
    (
        crate::api::sbuf!("Tracker pins active: ", short_pairs.join(", "), extra),
        full_pairs.join("\n"),
    )
}

fn apply_limits_value(
    v: &Value,
    dl_lim_kib: RwSignal<String>,
    ul_lim_kib: RwSignal<String>,
    alt_speed: RwSignal<bool>,
) {
    if v.get("download_limit_bps").is_some() {
        let dl = i_field(v, &["download_limit_bps"]).max(0) / 1024;
        dl_lim_kib.set(dl.to_string());
    }
    if v.get("upload_limit_bps").is_some() {
        let ul = i_field(v, &["upload_limit_bps"]).max(0) / 1024;
        ul_lim_kib.set(ul.to_string());
    }
    if v.get("alt_speed_enabled").is_some() {
        alt_speed.set(b_field(v, &["alt_speed_enabled"]));
    }
}

fn limits_endpoint(inst: &str) -> String {
    if inst.trim().is_empty() {
        "/api/v1/transfers/limits".to_string()
    } else {
        crate::api::fmt_pre(
            "/api/v1/transfers/limits?instance_id=",
            &(url_encode(inst.trim())),
        )
    }
}

#[inline(never)]
fn resolve_qbit_target_id(app: AppState, raw: &str) -> String {
    let t = raw.trim();
    if !t.is_empty() {
        return t.to_string();
    }
    let act = app.qbit_active_instance.get_untracked();
    if !act.is_empty() {
        return act;
    }
    app.qbit_instances.with_untracked(|list| {
        list.first()
            .map(|i| s_field(i, &["instance_id"]).to_string())
            .unwrap_or_default()
    })
}

#[inline(never)]
fn apply_speed_limits_v2(
    v: &Value,
    dl_lim_kib: RwSignal<String>,
    ul_lim_kib: RwSignal<String>,
    alt_dl_kib: RwSignal<String>,
    alt_up_kib: RwSignal<String>,
) {
    if v.get("dl_limit").is_some() {
        let _ = dl_lim_kib.try_set((i_field(v, &["dl_limit"]).max(0) / 1024).to_string());
    }
    if v.get("up_limit").is_some() {
        let _ = ul_lim_kib.try_set((i_field(v, &["up_limit"]).max(0) / 1024).to_string());
    }
    if v.get("alt_dl_limit").is_some() {
        let _ = alt_dl_kib.try_set((i_field(v, &["alt_dl_limit"]).max(0) / 1024).to_string());
    }
    if v.get("alt_up_limit").is_some() {
        let _ = alt_up_kib.try_set((i_field(v, &["alt_up_limit"]).max(0) / 1024).to_string());
    }
}

#[inline(never)]
pub fn spawn_qbit_session_toggle(
    app: AppState,
    inst_id: String,
    currently_paused: bool,
    busy: RwSignal<bool>,
) {
    if inst_id.is_empty() {
        app.toast("warn", "No qBittorrent instance selected");
        return;
    }
    let action = if currently_paused { "resume" } else { "pause" };
    let enc = url_encode(&inst_id);
    spawn_req_cb(
        app,
        "POST",
        crate::api::fmt_wrap("/api/v1/qbit/instances/", &enc, "/session"),
        Some(json!({ "action": action })),
        Some(busy),
        "Session control failed",
        Box::new(move |v| {
            let paused = v
                .get("session_paused")
                .and_then(Value::as_bool)
                .unwrap_or(!currently_paused);
            let _ = app.qbit_session_paused.try_set(paused);
            app.toast(
                if paused { "warn" } else { "ok" },
                if paused {
                    "qBittorrent session paused"
                } else {
                    "qBittorrent session resumed"
                },
            );
            fetch_qbit_instances(app);
        }),
    );
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn spawn_routing_and_limits_refresh(
    app: AppState,
    refresh_seq: FetchSeq,
    inst_id: String,
    routing_info: RwSignal<Value>,
    dl_lim_kib: RwSignal<String>,
    ul_lim_kib: RwSignal<String>,
    alt_dl_kib: RwSignal<String>,
    alt_up_kib: RwSignal<String>,
) {
    let seq = refresh_seq.next();
    spawn_req_cb(
        app,
        "GET",
        "/api/v1/transfers/routing".to_string(),
        None,
        None,
        "",
        Box::new(move |r| {
            if !refresh_seq.is_current(seq) {
                return;
            }
            let def_be = s_field(&r, &["default_backend"]).to_string();
            let _ = routing_info.try_set(r);
            let qid = resolve_qbit_target_id(app, &inst_id);
            if use_qbit_v2_limits(&def_be, !qid.is_empty()) {
                spawn_req_cb(
                    app,
                    "GET",
                    crate::api::fmt_wrap(
                        "/api/v1/qbit/instances/",
                        &url_encode(&qid),
                        "/speed-limits",
                    ),
                    None,
                    None,
                    "",
                    Box::new(move |v| {
                        if refresh_seq.is_current(seq) {
                            apply_speed_limits_v2(
                                &v, dl_lim_kib, ul_lim_kib, alt_dl_kib, alt_up_kib,
                            );
                        }
                    }),
                );
            } else {
                let lim_inst = if def_be.is_empty() || def_be.eq_ignore_ascii_case("qbittorrent") {
                    inst_id.as_str()
                } else {
                    ""
                };
                spawn_req_cb(
                    app,
                    "GET",
                    limits_endpoint(lim_inst),
                    None,
                    None,
                    "",
                    Box::new(move |v| {
                        if refresh_seq.is_current(seq) {
                            apply_limits_value(&v, dl_lim_kib, ul_lim_kib, app.qbit_alt_speed);
                        }
                    }),
                );
            }
        }),
    );
}

#[inline(never)]
fn spawn_toggle_alt_speed(
    app: AppState,
    inst: String,
    dl_lim_kib: RwSignal<String>,
    ul_lim_kib: RwSignal<String>,
    lim_busy: RwSignal<bool>,
) {
    let next = !app.qbit_alt_speed.get_untracked();
    spawn_req_cb(
        app,
        "PUT",
        limits_endpoint(&inst),
        Some(json!({ "alt_speed_enabled": next })),
        Some(lim_busy),
        "Couldn’t switch speed limits",
        Box::new(move |v| {
            apply_limits_value(&v, dl_lim_kib, ul_lim_kib, app.qbit_alt_speed);
            if v.get("alt_speed_enabled").is_none() {
                app.qbit_alt_speed.set(next);
            }
            app.toast(
                "ok",
                if app.qbit_alt_speed.get_untracked() {
                    "Alternate speed limits enabled"
                } else {
                    "Regular speed limits restored"
                },
            );
        }),
    );
}

#[inline(never)]
fn speed_limits_toggle(
    app: AppState,
    routing_info: RwSignal<Value>,
    speed_inst: RwSignal<String>,
    dl_lim_kib: RwSignal<String>,
    ul_lim_kib: RwSignal<String>,
    lim_busy: RwSignal<bool>,
    desktop_only: bool,
) -> AnyView {
    let alt = app.qbit_alt_speed;
    dom::show_if(
        move || {
            app.module_active("bt-external")
                && routing_info.with(|routing| {
                    routing
                        .get("registered_backends")
                        .and_then(Value::as_array)
                        .is_none_or(|clients| {
                            clients.iter().any(|c| c.as_str() == Some("qbittorrent"))
                        })
                })
        },
        move || {
            view! {
                <button
                    type="button"
                    class=if desktop_only { "btn sm speed-limits-toggle desktop-only" } else { "btn sm speed-limits-toggle" }
                    disabled=move || lim_busy.get()
                    aria-label="Speed limits"
                    aria-pressed=move || if alt.get() { "true" } else { "false" }
                    title=move || if alt.get() {
                        "Restore regular upload and download limits"
                    } else {
                        "Use alternate upload and download limits"
                    }
                    on:click=move |_| spawn_toggle_alt_speed(
                        app, speed_inst.get_untracked(), dl_lim_kib, ul_lim_kib, lim_busy,
                    )
                >
                    {move || if alt.get() { "Speed limits on" } else { "Speed limits off" }}
                </button>
            }
            .into_any()
        },
    )
}

fn qbit_topbar_summary(insts: &[Value]) -> Option<(&'static str, IconKind, String, String)> {
    if insts.is_empty() {
        return None;
    }
    let mut worst_rank = 0u8;
    let mut worst: (&'static str, IconKind, String) = ("ok", IconKind::Shield, "qBit".to_string());
    let mut tip_parts = Vec::with_capacity(insts.len());
    for inst in insts {
        let name = s_field(inst, &["display_name", "instance_id"]);
        let reachable = b_field(inst, &["reachable"]);
        let fresh = inst.get("freshness").unwrap_or(&Value::Null);
        let vpn = inst.get("vpn").unwrap_or(&Value::Null);
        let (f_tone, f_lbl) = qbit_freshness_visual(fresh, reachable);
        let (v_tone, v_lbl) = qbit_vpn_visual(vpn);
        tip_parts.push(crate::api::sbuf!(name, ": ", v_lbl, " · ", f_lbl));
        let (rank, tone, icon, lbl) = if f_tone == "danger" {
            (
                4,
                "danger",
                IconKind::Alert,
                crate::api::fmt_suf(&(name), " Offline"),
            )
        } else if v_tone == "danger" {
            (3, "danger", IconKind::Alert, v_lbl)
        } else if f_tone == "warn" {
            (2, "warn", IconKind::Clock, f_lbl)
        } else if v_tone == "warn" {
            (1, "warn", IconKind::Warn, v_lbl)
        } else {
            let iface = s_field(vpn, &["configured_interface"]);
            let short_v = if iface.is_empty() { "Connected" } else { iface };
            (
                0,
                "ok",
                IconKind::Shield,
                crate::api::sbuf!(short_v, " · ", f_lbl),
            )
        };
        if rank >= worst_rank {
            worst_rank = rank;
            worst = (tone, icon, lbl);
        }
    }
    Some((worst.0, worst.1, worst.2, tip_parts.join("\n")))
}

#[inline(never)]
fn route_matches_group(cur: &Route, target: &Route) -> bool {
    fn destination(r: &Route) -> &'static str {
        match r {
            Route::Overview => "Home",
            Route::Requests(RequestsTab::Discover) => "Discover",
            Route::Library(LibraryTab::Schedule) => "Calendar",
            Route::Library(_) => "Library",
            Route::Globe => "Swarm Globe",
            Route::Pipeline(_) | Route::Requests(RequestsTab::Requests | RequestsTab::Issues) => {
                "Activity"
            }
            Route::Settings(_) | Route::Ops(_) | Route::Requests(RequestsTab::Users) => "Manage",
        }
    }
    destination(cur) == destination(target)
}

#[inline(never)]
fn lock_or_logout(app: AppState) {
    if !app
        .auth
        .get_untracked()
        .can_lock_session(crate::api::get_token().is_some())
    {
        app.toast(
            "info",
            "Session lock is unavailable in LAN-bypass or open-auth mode.",
        );
        return;
    }
    app.end_session_notifications();
    app.ws_last_live_ms.set(None);
    clear_token();
    stop_events_ws(app);
    globe_disconnect();
    crate::api::set_stored(crate::components::auth_gate::LOGOUT_PENDING, "1", true);
    app.auth.update(|a| {
        a.unlocked = false;
        a.logout_pending = true;
    });
}

#[inline(never)]
fn rate_spans(dl: u64, ul: u64) -> Vec<AnyView> {
    vec![
        dom::span_t("fg-accent", crate::api::fmt_pre("↓ ", &(fmt_speed(dl)))),
        dom::span_t("fg-warn", crate::api::fmt_pre("↑ ", &(fmt_speed(ul)))),
    ]
}

#[inline(never)]
fn rail_nav_btn(app: AppState, target: Route, ico: IconKind, label: &'static str) -> AnyView {
    let group = target.clone();
    let active = Memo::new(move |_| route_matches_group(&app.route.get(), &group));
    let path = target.to_path();
    view! {
        <a class="rail-item" class:active=move || active.get()
            href=path
            aria-current=move || active.get().then_some("page")
            aria-label=label
            title=move || app.rail_collapsed.get().then_some(label)
            on:click=move |ev| {
                if ev.button() == 0 && !ev.meta_key() && !ev.ctrl_key() && !ev.shift_key() && !ev.alt_key() {
                    ev.prevent_default();
                    app.navigate(target.clone());
                }
            }
        >
            <span class="rail-item-main">
                {dom::icon(ico, 18)}
                <span class="rail-label">{label}</span>
            </span>
        </a>
    }
    .into_any()
}

#[inline(never)]
fn settings_rail(app: AppState) -> AnyView {
    let links = SETTINGS_SECTIONS
        .into_iter()
        .map(|(tab, label)| {
            view! {
                <a
                    class="rail-settings-link"
                    href=Route::Settings(tab).to_path()
                    aria-current=move || (app.route.get() == Route::Settings(tab)).then_some("page")
                    on:click=move |ev| {
                        if ev.button() == 0 && !ev.meta_key() && !ev.ctrl_key()
                            && !ev.shift_key() && !ev.alt_key()
                        {
                            ev.prevent_default();
                            app.navigate(Route::Settings(tab));
                        }
                    }
                >{label}</a>
            }
            .into_any()
        })
        .collect();
    dom::el_role(
        "rail-settings",
        "group",
        "Settings sections".into(),
        false,
        links,
    )
}

#[inline(never)]
fn rail_group(
    app: AppState,
    label: &'static str,
    items: Vec<(Route, IconKind, &'static str)>,
) -> AnyView {
    let mut kids = Vec::with_capacity(items.len() + 1);
    kids.push(dom::div_t("rail-group-label", label.to_string()));
    for (route, ico, lbl) in items {
        kids.push(rail_nav_btn(app, route, ico, lbl));
    }
    dom::el("rail-group", kids)
}

#[inline(never)]
fn popover_shell(
    open: RwSignal<bool>,
    card_cls: &'static str,
    aria_label: &'static str,
    kids: Vec<AnyView>,
) -> AnyView {
    view! {
        <div class="popover-backdrop" on:click=move |_| open.set(false)></div>
        <div class=card_cls role="dialog" aria-label=aria_label>
            {kids}
        </div>
    }
    .into_any()
}

#[inline(never)]
fn display_section_row(label: &'static str, control: AnyView) -> AnyView {
    dom::el(
        "display-section",
        vec![dom::span_t("field-label", label.to_string()), control],
    )
}

#[inline(never)]
fn seg_btn_bool(
    active: RwSignal<bool>,
    target: bool,
    label: &'static str,
    on_click: Box<dyn Fn()>,
) -> AnyView {
    dom::btn_dyn_boxed(
        Box::new(move || {
            if active.get() == target {
                "seg-btn active"
            } else {
                "seg-btn"
            }
        }),
        Box::new(|| false),
        Box::new(move || label.to_string()),
        on_click,
    )
}

#[inline(never)]
fn display_popover_view(app: AppState) -> AnyView {
    let privacy_btns = dom::el(
        "segmented",
        vec![
            seg_btn_bool(
                app.incognito,
                false,
                "Off",
                Box::new(move || {
                    if app.incognito.get_untracked() {
                        app.toggle_incognito();
                    }
                }),
            ),
            seg_btn_bool(
                app.incognito,
                true,
                "On",
                Box::new(move || {
                    if !app.incognito.get_untracked() {
                        app.toggle_incognito();
                    }
                }),
            ),
        ],
    );
    popover_shell(
        app.display_popover_open,
        "popover-card display-popover",
        "Display Settings",
        vec![
            dom::el(
                "row",
                vec![
                    dom::strong_t("Display".to_string()),
                    dom::btn("btn xs", "Close", move || {
                        app.display_popover_open.set(false);
                    }),
                ],
            ),
            display_section_row(
                "Theme",
                dom::segmented_cb(
                    vec![("dark", "Dark"), ("light", "Light")],
                    app.theme,
                    move |v| app.set_theme(v),
                ),
            ),
            display_section_row(
                "Density",
                dom::segmented_cb(
                    vec![("comfortable", "Comfortable"), ("compact", "Compact")],
                    app.density,
                    move |v| app.set_density(v),
                ),
            ),
            display_section_row(
                "UI Scale",
                dom::segmented_cb(
                    vec![
                        ("90", "90%"),
                        ("100", "100%"),
                        ("110", "110%"),
                        ("125", "125%"),
                    ],
                    app.ui_scale,
                    move |v| app.set_ui_scale(v),
                ),
            ),
            dom::el(
                "display-section",
                vec![
                    dom::el(
                        "stack g-2",
                        vec![
                            dom::span_kids(
                                "field-label flex g-5",
                                vec![dom::icon(IconKind::Eye, 13), dom::text("Privacy Mask")],
                            ),
                            dom::span_t(
                                "field-hint",
                                "Blurs titles, trackers, paths, peer IPs · Shift+I".to_string(),
                            ),
                        ],
                    ),
                    privacy_btns,
                ],
            ),
            crate::views::overview::pin_action(app),
        ],
    )
}

#[inline(never)]
fn modules_popover_view(app: AppState) -> AnyView {
    crate::views::settings_setup::refresh_modules(app);
    popover_shell(
        app.modules_popover_open,
        "popover-card modules-popover",
        "Service status",
        vec![
            dom::el(
                "row",
                vec![
                    dom::strong_t("Service status".to_string()),
                    dom::el(
                        "flex",
                        vec![
                            dom::btn("btn xs", "Refresh", move || {
                                crate::views::settings_setup::refresh_modules(app)
                            }),
                            dom::btn("btn xs", "Close", move || {
                                app.modules_popover_open.set(false);
                            }),
                        ],
                    ),
                ],
            ),
            services::details(app),
            dom::strong_t("Runtime modules".into()),
            dom::div_t(
                "field-hint",
                "Changes affect this running server. Startup settings stay unchanged.".into(),
            ),
            dom::el(
                "module-list",
                vec![dom::dyn_v(move || {
                    let mut rows = Vec::new();
                    for m in app.modules.get() {
                        let st = parse_module_status(&m);
                        let name = s_field(&m, &["display_name", "name", "id"]);
                        let mut labels = vec![dom::strong_t(name.to_string())];
                        let error = s_field(&m, &["last_error"]);
                        if !error.is_empty() {
                            labels.push(dom::div_t("field-hint fg-danger", error.into()));
                        }
                        rows.push(dom::el(
                            "module-line",
                            vec![
                                dom::el("mw-0", labels),
                                crate::views::settings_setup::module_actions(app, &m, st),
                            ],
                        ));
                    }
                    rows.into_any()
                })],
            ),
        ],
    )
}

#[inline(never)]
fn target_instance_row(app: AppState, speed_inst: RwSignal<String>) -> AnyView {
    dom::dyn_v_boxed(Box::new(move || {
        let insts = app.qbit_instances.get();
        if insts.len() <= 1 {
            return dom::empty();
        }
        let mut opts = vec![(String::new(), "Default Instance".to_string())];
        for i in &insts {
            let id = s_field(i, &["instance_id"]).to_string();
            let dn = s_field(i, &["display_name"]);
            let lbl = if dn.is_empty() {
                id.clone()
            } else {
                crate::api::sbuf!(dn, " (", id, ")")
            };
            if !id.is_empty() {
                opts.push((id, lbl));
            }
        }
        dom::el(
            "row",
            vec![
                dom::span_t("field-label", "Target Instance".to_string()),
                dom::select_sig("input-sm", opts, speed_inst),
            ],
        )
    }))
}

#[derive(Clone, Copy)]
struct SpeedPopoverCtx {
    app: AppState,
    routing_info: RwSignal<Value>,
    speed_inst: RwSignal<String>,
    dl_lim_kib: RwSignal<String>,
    ul_lim_kib: RwSignal<String>,
    alt_dl_kib: RwSignal<String>,
    alt_up_kib: RwSignal<String>,
    alt_speed: RwSignal<bool>,
    lim_busy: RwSignal<bool>,
    route_busy: RwSignal<bool>,
    lim_err: RwSignal<String>,
    refresh_seq: FetchSeq,
}

#[inline(never)]
fn speed_client_btn(
    ctx: SpeedPopoverCtx,
    kind: String,
    label: String,
    is_active: bool,
    ver_badge: Option<(&'static str, String, String)>,
) -> AnyView {
    let label_toast = label.clone();
    view! {
        <button
            type="button"
            class=if is_active { "seg-btn active" } else { "seg-btn" }
            disabled=move || ctx.route_busy.get()
            aria-pressed=is_active.to_string()
            on:click=move |_| {
                if is_active || ctx.route_busy.get_untracked() {
                    return;
                }
                let next_kind = kind.clone();
                let next_label = label_toast.clone();
                ctx.route_busy.set(true);
                spawn_local(async move {
                    let res = api_post(
                        "/api/v1/transfers/routing",
                        json!({ "default_backend": next_kind }),
                    )
                    .await;
                    match res {
                        Ok(updated) => {
                            let seq = ctx.refresh_seq.next();
                            ctx.routing_info.set(updated);
                            ctx.lim_err.set(String::new());
                            let qid = resolve_qbit_target_id(
                                ctx.app,
                                &ctx.speed_inst.get_untracked(),
                            );
                            if use_qbit_v2_limits(&next_kind, !qid.is_empty()) {
                                if let Ok(lim) = api_get(&crate::api::fmt_wrap(
                                    "/api/v1/qbit/instances/",
                                    &url_encode(&qid),
                                    "/speed-limits",
                                ))
                                .await
                                {
                                    if ctx.refresh_seq.is_current(seq) {
                                        apply_speed_limits_v2(
                                            &lim,
                                            ctx.dl_lim_kib,
                                            ctx.ul_lim_kib,
                                            ctx.alt_dl_kib,
                                            ctx.alt_up_kib,
                                        );
                                    }
                                }
                            } else if let Ok(lim) = api_get("/api/v1/transfers/limits").await {
                                if ctx.refresh_seq.is_current(seq) {
                                    apply_limits_value(
                                        &lim,
                                        ctx.dl_lim_kib,
                                        ctx.ul_lim_kib,
                                        ctx.alt_speed,
                                    );
                                }
                            }
                            ctx.route_busy.set(false);
                            ctx.app.toast("ok", crate::api::fmt_pre("Default BT client set to ", &(next_label)));
                            ctx.app.trigger_refresh();
                        }
                        Err(e) => {
                            ctx.route_busy.set(false);
                            ctx.app.toast("danger", crate::api::fmt_pre("Default client switch failed: ", &(e)));
                        }
                    }
                });
            }
        >
            <span>{label}</span>
            {ver_badge.map(|(tone, txt, tip)| {
                dom::span_t_title(
                    match tone {
                        "danger" => "badge danger mono",
                        _ => "badge ok mono",
                    },
                    tip,
                    txt,
                )
            })}
        </button>
    }
    .into_any()
}

#[inline(never)]
fn speed_preset_chip(
    kib: &'static str,
    label: &'static str,
    dl_lim_kib: RwSignal<String>,
    ul_lim_kib: RwSignal<String>,
) -> AnyView {
    dom::chip_btn_dyn(
        Box::new(move || dl_lim_kib.get().trim() == kib && ul_lim_kib.get().trim() == kib),
        Box::new(move || label.to_string()),
        Box::new(move || {
            dl_lim_kib.set(kib.to_string());
            ul_lim_kib.set(kib.to_string());
        }),
    )
}

#[inline(never)]
fn speed_cap_row(id: &'static str, label: &'static str, sig: RwSignal<String>) -> AnyView {
    dom::el(
        "speed-cap-row",
        vec![
            dom::label_for(id, label.to_string()),
            dom::input_ex(dom::InputCfg {
                id,
                cls: "input-sm mono",
                min: "0",
                step: "",
                ty: Box::new(|| "number"),
                placeholder: Box::new(String::new),
                value: Box::new(move || sig.get()),
                on_input: Box::new(move |v| sig.set(v)),
                on_enter: None,
            }),
            dom::span_dyn(
                "speed-mib-preview mono",
                Box::new(move || format_mib_preview(&sig.get())),
            ),
        ],
    )
}

#[inline(never)]
fn apply_speed_limits(ctx: SpeedPopoverCtx) {
    let dl = match parse_kib_limit(&ctx.dl_lim_kib.get_untracked(), "DL Cap") {
        Ok(v) => v,
        Err(msg) => {
            ctx.lim_err.set(msg.clone());
            ctx.app.toast("danger", msg);
            return;
        }
    };
    let ul = match parse_kib_limit(&ctx.ul_lim_kib.get_untracked(), "UL Cap") {
        Ok(v) => v,
        Err(msg) => {
            ctx.lim_err.set(msg.clone());
            ctx.app.toast("danger", msg);
            return;
        }
    };
    let alt = ctx.alt_speed.get_untracked();
    let raw_inst = ctx.speed_inst.get_untracked();
    let def_be = ctx
        .routing_info
        .with_untracked(|r| s_field(r, &["default_backend"]).to_string());
    let qid = resolve_qbit_target_id(ctx.app, &raw_inst);
    if use_qbit_v2_limits(&def_be, !qid.is_empty()) {
        let alt_dl = match parse_kib_limit(&ctx.alt_dl_kib.get_untracked(), "Alt DL") {
            Ok(v) => v,
            Err(msg) => {
                ctx.lim_err.set(msg.clone());
                ctx.app.toast("danger", msg);
                return;
            }
        };
        let alt_ul = match parse_kib_limit(&ctx.alt_up_kib.get_untracked(), "Alt UL") {
            Ok(v) => v,
            Err(msg) => {
                ctx.lim_err.set(msg.clone());
                ctx.app.toast("danger", msg);
                return;
            }
        };
        ctx.lim_err.set(String::new());
        spawn_req_cb(
            ctx.app,
            "PUT",
            crate::api::fmt_wrap(
                "/api/v1/qbit/instances/",
                &url_encode(&qid),
                "/speed-limits",
            ),
            Some(json!({
                "dl_limit": dl as i64,
                "up_limit": ul as i64,
                "alt_dl_limit": alt_dl as i64,
                "alt_up_limit": alt_ul as i64,
            })),
            Some(ctx.lim_busy),
            "Save Speed Limits V2 failed",
            Box::new(move |v| {
                apply_speed_limits_v2(
                    &v,
                    ctx.dl_lim_kib,
                    ctx.ul_lim_kib,
                    ctx.alt_dl_kib,
                    ctx.alt_up_kib,
                );
                ctx.app.toast("ok", "Global & Alt speed limits saved");
                ctx.app.trigger_refresh();
            }),
        );
    } else {
        ctx.lim_err.set(String::new());
        let lim_inst = if def_be.is_empty() || def_be.eq_ignore_ascii_case("qbittorrent") {
            raw_inst.as_str()
        } else {
            ""
        };
        spawn_req_cb(
            ctx.app,
            "PUT",
            limits_endpoint(lim_inst),
            Some(json!({
                "download_limit_bps": dl,
                "upload_limit_bps": ul,
                "alt_speed_enabled": alt,
            })),
            Some(ctx.lim_busy),
            "Save limits failed",
            Box::new(move |v| {
                apply_limits_value(&v, ctx.dl_lim_kib, ctx.ul_lim_kib, ctx.alt_speed);
                ctx.app.toast("ok", "Global speed limits saved");
                ctx.app.trigger_refresh();
            }),
        );
    }
}

#[inline(never)]
fn speed_popover_view(ctx: SpeedPopoverCtx) -> AnyView {
    let app = ctx.app;
    let routing_info = ctx.routing_info;
    let speed_inst = ctx.speed_inst;
    let dl_lim_kib = ctx.dl_lim_kib;
    let ul_lim_kib = ctx.ul_lim_kib;
    let alt_dl_kib = ctx.alt_dl_kib;
    let alt_up_kib = ctx.alt_up_kib;
    let lim_busy = ctx.lim_busy;
    let presets = [
        ("0", "Unlimited"),
        ("5120", "5 MiB/s"),
        ("25600", "25 MiB/s"),
        ("51200", "50 MiB/s"),
    ]
    .into_iter()
    .map(|(kib, lbl)| speed_preset_chip(kib, lbl, dl_lim_kib, ul_lim_kib))
    .collect();

    popover_shell(
        app.speed_popover_open,
        "popover-card speed-popover",
        "BT Client and Speed Control",
        vec![
            dom::el(
                "row",
                vec![
                    dom::el(
                        "stack g-2",
                        vec![
                            dom::strong_t("BT Client & Speed Control".to_string()),
                            dom::span_t(
                                "field-hint",
                                "Default torrent routing & global bandwidth limits".to_string(),
                            ),
                        ],
                    ),
                    dom::btn("btn xs", "Close", move || {
                        app.speed_popover_open.set(false);
                    }),
                ],
            ),
            dom::el(
                "speed-section",
                vec![
                    dom::el(
                        "row",
                        vec![
                            dom::span_t("field-label", "Default BT Client".to_string()),
                            dom::dyn_v_boxed(Box::new(move || {
                                let r = routing_info.get();
                                let def = s_field(&r, &["default_backend"]);
                                if def.is_empty() {
                                    dom::span_t("field-hint", "Loading...".to_string())
                                } else {
                                    dom::span_t(
                                        "badge accent",
                                        backend_display_name(def).to_string(),
                                    )
                                }
                            })),
                        ],
                    ),
                    dom::dyn_v_boxed(Box::new(move || {
                        let r = routing_info.get();
                        let def = s_field(&r, &["default_backend"]).to_string();
                        let reg: Vec<String> = arr_field(&r, &["registered_backends"])
                            .iter()
                            .filter_map(|v| v.as_str().map(ToString::to_string))
                            .collect();
                        let clients = arr_field(&r, &["clients"]).to_vec();
                        if r.is_null() {
                            return dom::div_t(
                                "field-hint",
                                "Fetching client routing...".to_string(),
                            );
                        }
                        if reg.is_empty() {
                            return dom::div_t(
                                "field-hint",
                                "No transfer backends registered.".to_string(),
                            );
                        }
                        let btns: Vec<AnyView> = reg
                            .into_iter()
                            .map(|kind| {
                                let label = backend_display_name(&kind).to_string();
                                let is_active = kind == def;
                                let client_info =
                                    clients.iter().find(|c| s_field(c, &["backend"]) == kind);
                                let ver_badge = client_info.and_then(|c| {
                                    let ver = s_field(c, &["app_version"]).trim();
                                    let reachable = b_field(c, &["reachable"]);
                                    if !reachable {
                                        let err = s_field(c, &["error"]);
                                        let tip = if err.is_empty() {
                                            "Client unreachable".to_string()
                                        } else {
                                            crate::api::fmt_pre("Client unreachable: ", &(err))
                                        };
                                        Some(("danger", "offline".to_string(), tip))
                                    } else if !ver.is_empty() && ver != "unknown" {
                                        Some((
                                            "ok",
                                            ver.to_string(),
                                            crate::api::sbuf!(label, " ", ver),
                                        ))
                                    } else {
                                        None
                                    }
                                });
                                speed_client_btn(ctx, kind, label, is_active, ver_badge)
                            })
                            .collect();
                        dom::el("segmented speed-clients", btns)
                    })),
                    dom::dyn_v_boxed(Box::new(move || {
                        let r = routing_info.get();
                        if r.is_null() {
                            return dom::empty();
                        }
                        let (summary, full_tip) = format_tracker_pins_summary(&r);
                        let tip = incognito_title(app, &full_tip);
                        dom::div_t_title("field-hint sensitive-text", tip, summary)
                    })),
                ],
            ),
            dom::el(
                "speed-section",
                vec![
                    target_instance_row(app, speed_inst),
                    dom::el(
                        "row",
                        vec![
                            dom::span_dyn(
                                "field-label",
                                Box::new(move || {
                                    let r = routing_info.get();
                                    let def = s_field(&r, &["default_backend"]);
                                    if def.is_empty() {
                                        "Speed Limits".to_string()
                                    } else {
                                        crate::api::fmt_pre(
                                            "Speed Limits · Default: ",
                                            &(backend_display_name(def)),
                                        )
                                    }
                                }),
                            ),
                            dom::el(
                                "speed-live-readout",
                                vec![dom::dyn_v_boxed(Box::new(move || {
                                    let st = app.status.get();
                                    let dl = app.dl_rate_bps.get().max(
                                        i_field(&st, &["dl_rate_bps", "download_rate_bps"]).max(0)
                                            as u64,
                                    );
                                    let ul = app.ul_rate_bps.get().max(
                                        i_field(&st, &["ul_rate_bps", "upload_rate_bps"]).max(0)
                                            as u64,
                                    );
                                    rate_spans(dl, ul).into_any()
                                }))],
                            ),
                        ],
                    ),
                    dom::el(
                        "row",
                        vec![
                            dom::span_t("field-hint", "Session & alternate limits".to_string()),
                            dom::el(
                                "flex g-6",
                                vec![
                                    dom::dyn_v_boxed(Box::new(move || {
                                        if app.qbit_instances.with(Vec::is_empty) {
                                            return dom::empty();
                                        }
                                        let paused = app.qbit_session_paused.get();
                                        dom::btn_dis(
                                            if paused {
                                                "btn sm primary"
                                            } else {
                                                "btn sm warning"
                                            },
                                            if paused {
                                                "Resume Session"
                                            } else {
                                                "Pause Session"
                                            }
                                            .to_string(),
                                            lim_busy.get(),
                                            move || {
                                                let qid = resolve_qbit_target_id(
                                                    app,
                                                    &speed_inst.get_untracked(),
                                                );
                                                spawn_qbit_session_toggle(
                                                    app, qid, paused, lim_busy,
                                                );
                                            },
                                        )
                                    })),
                                    speed_limits_toggle(
                                        app,
                                        routing_info,
                                        speed_inst,
                                        dl_lim_kib,
                                        ul_lim_kib,
                                        lim_busy,
                                        false,
                                    ),
                                ],
                            ),
                        ],
                    ),
                    dom::el_role(
                        "chip-bar speed-presets",
                        "group",
                        "Speed Limit Presets".to_string(),
                        false,
                        presets,
                    ),
                    dom::el(
                        "speed-cap-grid",
                        vec![
                            speed_cap_row("speed-dl-cap", "DL Cap (KiB/s)", dl_lim_kib),
                            speed_cap_row("speed-ul-cap", "UL Cap (KiB/s)", ul_lim_kib),
                            dom::show_if_boxed(
                                Box::new(move || !app.qbit_instances.with(Vec::is_empty)),
                                Box::new(move || {
                                    dom::el(
                                        "stack g-6",
                                        vec![
                                            dom::el(
                                                "speed-cap-row",
                                                vec![
                                                    dom::span_t(
                                                        "field-label",
                                                        "Alt DL (KiB/s)".to_string(),
                                                    ),
                                                    dom::input_aria(
                                                        "number",
                                                        "input-sm mono",
                                                        "0",
                                                        "Alt download limit KiB/s",
                                                        alt_dl_kib,
                                                        None,
                                                    ),
                                                    dom::span_dyn(
                                                        "speed-mib-preview mono",
                                                        Box::new(move || {
                                                            format_mib_preview(&alt_dl_kib.get())
                                                        }),
                                                    ),
                                                ],
                                            ),
                                            dom::el(
                                                "speed-cap-row",
                                                vec![
                                                    dom::span_t(
                                                        "field-label",
                                                        "Alt UL (KiB/s)".to_string(),
                                                    ),
                                                    dom::input_aria(
                                                        "number",
                                                        "input-sm mono",
                                                        "0",
                                                        "Alt upload limit KiB/s",
                                                        alt_up_kib,
                                                        None,
                                                    ),
                                                    dom::span_dyn(
                                                        "speed-mib-preview mono",
                                                        Box::new(move || {
                                                            format_mib_preview(&alt_up_kib.get())
                                                        }),
                                                    ),
                                                ],
                                            ),
                                        ],
                                    )
                                }),
                            ),
                        ],
                    ),
                    dom::dyn_v_boxed(Box::new(move || {
                        let msg = ctx.lim_err.get();
                        if msg.is_empty() {
                            dom::empty()
                        } else {
                            dom::div_t("banner danger", msg)
                        }
                    })),
                    dom::el(
                        "row",
                        vec![
                            dom::span_t("field-hint", "0 KiB/s = Unlimited".to_string()),
                            dom::btn_dyn_boxed(
                                Box::new(|| "btn sm primary"),
                                Box::new(move || lim_busy.get()),
                                Box::new(|| "Apply Limits".to_string()),
                                Box::new(move || {
                                    apply_speed_limits(ctx);
                                }),
                            ),
                        ],
                    ),
                ],
            ),
        ],
    )
}

#[inline(never)]
fn portal_seg_tab(app: AppState, tab: RequestsTab, label: &'static str) -> AnyView {
    let current = move || app.route.get() == Route::Requests(tab);
    view! {
        <button type="button" class="seg-btn" class:active=current
            aria-current=move || current().then_some("page")
            on:click=move |_| app.navigate(Route::Requests(tab))>
            {label}
        </button>
    }
    .into_any()
}

#[inline(never)]
fn portal_bottom_btn(
    app: AppState,
    tab: RequestsTab,
    ico: IconKind,
    label: &'static str,
) -> AnyView {
    view! {
        <button
            class=move || {
                if matches!(app.route.get(), Route::Requests(cur) if cur == tab) {
                    "portal-bottom-btn active"
                } else {
                    "portal-bottom-btn"
                }
            }
            aria-current=move || (app.route.get() == Route::Requests(tab)).then_some("page")
            type="button"
            on:click=move |_| app.navigate(Route::Requests(tab))
        >
            {dom::icon(ico, 18)}
            <span>{label}</span>
        </button>
    }
    .into_any()
}

#[inline(never)]
pub fn admin_shell(children: AnyView) -> AnyView {
    let app = expect_context::<AppState>();

    let dl_lim_kib = RwSignal::new("0".to_string());
    let ul_lim_kib = RwSignal::new("0".to_string());
    let alt_dl_kib = RwSignal::new("0".to_string());
    let alt_up_kib = RwSignal::new("0".to_string());
    let alt_speed = app.qbit_alt_speed;
    let speed_inst = RwSignal::new(String::new());
    let lim_busy = RwSignal::new(false);
    let route_busy = RwSignal::new(false);
    let lim_err = RwSignal::new(String::new());
    let refresh_seq = FetchSeq::new();
    let routing_info = RwSignal::new(Value::Null);
    let last_esc = RwSignal::new(app.escape_tick.get_untracked());

    Effect::new(move |_| {
        let cur = app.escape_tick.get();
        if cur != last_esc.get_untracked() {
            last_esc.set(cur);
            app.display_popover_open.set(false);
        }
    });

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        if !app.module_active("bt-external") {
            app.qbit_instances.set(Vec::new());
            app.qbit_fleet_error.set(None);
            return;
        }
        fetch_qbit_instances(app);
        spawn_routing_and_limits_refresh(
            app,
            refresh_seq,
            speed_inst.get_untracked(),
            routing_info,
            dl_lim_kib,
            ul_lim_kib,
            alt_dl_kib,
            alt_up_kib,
        );
    });

    Effect::new(move |_| {
        if app.speed_popover_open.get() && app.module_active("bt-external") {
            lim_err.set(String::new());
            spawn_routing_and_limits_refresh(
                app,
                refresh_seq,
                speed_inst.get(),
                routing_info,
                dl_lim_kib,
                ul_lim_kib,
                alt_dl_kib,
                alt_up_kib,
            );
        }
    });

    let status_summary = move || {
        let st = app.status.get();
        let dl = app
            .dl_rate_bps
            .get()
            .max(i_field(&st, &["dl_rate_bps", "download_rate_bps"]).max(0) as u64);
        let ul = app
            .ul_rate_bps
            .get()
            .max(i_field(&st, &["ul_rate_bps", "upload_rate_bps"]).max(0) as u64);
        let read_only = b_field(
            &st,
            &[
                "runtime_mutations_locked",
                "mutations_locked",
                "shadow_read_only",
                "read_only",
            ],
        );
        (dl, ul, read_only)
    };

    view! {
        <div class=move || {
            let mut cls = "app-shell".to_string();
            if app.rail_collapsed.get() {
                cls.push_str(" rail-collapsed");
            }
            cls
        }>
            <div
                class=move || if app.mobile_rail_open.get() { "rail-backdrop open" } else { "rail-backdrop" }
                on:click=move |_| app.mobile_rail_open.set(false)
            ></div>

            <aside id="navigation-rail" class=move || if app.mobile_rail_open.get() { "app-rail open" } else { "app-rail" } aria-label="Primary Navigation">
                <div class="rail-brand">
                    <button class="brand-btn" type="button" on:click=move |_| app.navigate(Route::Overview)>
                        <span class="brand-badge">
                            {dom::icon(IconKind::Brand, 18)}
                        </span>
                        <span class="brand-meta">
                            <span class="brand-title">"MONARR"</span>
                            <span class="brand-sub trunc">"Media server"</span>
                        </span>
                    </button>
                    <button
                        class="rail-collapse-btn desktop-only"
                        type="button"
                        aria-label="Toggle sidebar width"
                        aria-expanded=move || (!app.rail_collapsed.get()).to_string()
                        on:click=move |_| app.rail_collapsed.update(|v| *v = !*v)
                    >
                        {move || if app.rail_collapsed.get() {
                            dom::icon(IconKind::ChevronRight, 15)
                        } else {
                            dom::icon(IconKind::ChevronLeft, 15)
                        }}
                    </button>
                </div>

                <nav class="rail-scroll" aria-label="Workspaces">
                    {rail_group(
                        app,
                        "Workspaces",
                        vec![
                            (Route::Overview, IconKind::Overview, "Home"),
                            (Route::Requests(RequestsTab::Discover), IconKind::Search, "Discover"),
                            (Route::Library(LibraryTab::All), IconKind::Library, "Library"),
                            (Route::Library(LibraryTab::Schedule), IconKind::Schedule, "Calendar"),
                            (Route::Pipeline(PipelineTab::Transfers), IconKind::Pipeline, "Activity"),
                            (Route::Globe, IconKind::Globe, "Swarm Globe"),
                            (Route::Settings(SettingsTab::Setup), IconKind::Settings, "Manage"),
                        ],
                    )}
                    {dom::show_if(
                        move || matches!(app.route.get(), Route::Settings(_)),
                        move || settings_rail(app),
                    )}
                </nav>

                <div class="rail-footer">
                    <div class="ws-status" role="status" aria-label=move || app.ws_state.get().label() title=move || app.ws_state.get().label()>
                        <div class="flex mw-0 g-4 ai-c">
                            <span class=move || app.ws_state.get().dot_class() aria-hidden="true"></span>
                            <span aria-hidden="true">{move || dom::icon(app.ws_state.get().icon_kind(), 12)}</span>
                            <span class="rail-footer-text trunc">{move || app.ws_state.get().label()}</span>
                        </div>
                        <div class="flex g-2 shrink-0">
                            {move || {
                                (!app.ws_state.get().is_live()).then(|| {
                                    dom::btn_aria_boxed(
                                        "btn xs ghost rail-footer-text",
                                        "Reconnect".to_string(),
                                        String::new(),
                                        "Reconnect live stream".to_string(),
                                        false,
                                        Box::new(move || reconnect_events_ws(app)),
                                    )
                                })
                            }}
                            <button
                                class="btn xs ghost rail-footer-text"
                                type="button"
                                disabled=move || !app.auth.get().can_lock_session(crate::api::get_token().is_some())
                                aria-label=move || {
                                    if app.auth.get().can_lock_session(crate::api::get_token().is_some()) {
                                        "Lock session"
                                    } else {
                                        "Lock session unavailable in LAN-bypass or open-auth mode"
                                    }
                                }
                                title=move || {
                                    if app.auth.get().can_lock_session(crate::api::get_token().is_some()) {
                                        "Lock session"
                                    } else {
                                        "Session lock is unavailable in LAN-bypass or open-auth mode"
                                    }
                                }
                                on:click=move |_| lock_or_logout(app)
                            >
                                {dom::icon(IconKind::Lock, 13)}
                            </button>
                        </div>
                    </div>
                </div>
            </aside>

            <header class="app-topbar">
                <div class="topbar-left">
                    <button
                        class="btn sm ghost mobile-only"
                        type="button"
                        aria-label="Open navigation menu"
                        aria-expanded=move || app.mobile_rail_open.get().to_string()
                        aria-controls="navigation-rail"
                        on:click=move |_| app.mobile_rail_open.update(|v| *v = !*v)
                    >
                        {dom::icon(IconKind::Menu, 18)}
                    </button>
                    <button
                        class="cmd-trigger"
                        type="button"
                        aria-label="Search or jump to…"
                        on:click=move |_| app.cmd_open.set(true)
                        title="Command Palette (⌘K)"
                    >
                        <span class="flex">
                            {dom::icon(IconKind::Search, 14)}
                            <span class="cmd-trigger-text">"Search or jump to…"</span>
                        </span>
                        <kbd>"⌘K"</kbd>
                    </button>
                    <div class="topbar-title-group">
                        <h1 class="topbar-title">{move || app.route.get().title()}</h1>
                    </div>
                </div>

                <div class="topbar-right">
                    <button class="btn sm status-toggle" type="button" aria-expanded="false" aria-controls="runtime-tools"
                        title="Transfer controls" aria-label="Transfer controls">
                        {dom::icon(IconKind::Pipeline, 16)}
                        <span>"Transfers ▾"</span>
                    </button>
                    <div class="topbar-tools" id="runtime-tools">
                    {move || {
                        let (dl, ul, read_only) = status_summary();
                        let routing_val = routing_info.get();
                        let default_be = s_field(&routing_val, &["default_backend"]).to_string();
                        let speed_title = if default_be.is_empty() {
                            "BT Client & Speed Control — click to switch default client or adjust speed limits".to_string()
                        } else {
                            crate::api::fmt_wrap("BT Client & Speed Control · Default: ", &(backend_display_name(&default_be)), " — click to switch default client or adjust limits")
                        };
                        view! {
                            {read_only.then(|| {
                                dom::btn("btn xs warning", "Read-Only", move || {
                                    app.navigate(Route::Settings(SettingsTab::Setup));
                                })
                            })}
                            {app.module_active("bt-external").then(|| view! {
                                <button
                                    class="live-rate-pill desktop-only"
                                    type="button"
                                    aria-expanded=move || app.speed_popover_open.get().to_string()
                                    title=speed_title
                                    on:click=move |_| {
                                        app.modules_popover_open.set(false);
                                        app.display_popover_open.set(false);
                                        app.speed_popover_open.update(|v| *v = !*v);
                                    }
                                >
                                    {(!default_be.is_empty()).then(|| {
                                        dom::span_t("badge accent", backend_short_badge(&default_be).to_string())
                                    })}
                                    {rate_spans(dl, ul)}
                                </button>
                            })}
                            {speed_limits_toggle(
                                app, routing_info, speed_inst, dl_lim_kib, ul_lim_kib, lim_busy, true,
                            )}
                            {dom::dyn_v_boxed(Box::new(move || {
                                if !app.qbit_session_paused.get() || !app.module_active("bt-external") {
                                    return dom::empty();
                                }
                                dom::btn_kids(
                                    "qbit-fleet-btn",
                                    "qBittorrent session is paused — click to resume or inspect speed control".to_string(),
                                    "Session Paused".to_string(),
                                    Box::new(move || {
                                        app.modules_popover_open.set(false);
                                        app.display_popover_open.set(false);
                                        app.speed_popover_open.set(true);
                                    }),
                                    vec![dom::badge_icon("warn", "Session Paused".to_string(), IconKind::Warn)],
                                )
                            }))}
                            {dom::dyn_v_boxed(Box::new(move || {
                                let audit = app.qbit_ip_audit.get();
                                let audit_err = app.qbit_ip_audit_error.get();
                                if audit.is_null() && audit_err.is_none() {
                                    return dom::empty();
                                }
                                if let Some(err) = audit_err {
                                    let lbl = if audit.is_null() {
                                        "IP Audit Err".to_string()
                                    } else {
                                        let ips = arr_field(&audit, &["distinct_ips"]);
                                        let max_ip = i_field(&audit, &["max_allowed"]).max(3) as usize;
                                        crate::api::sbuf!(ips.len(), "/", max_ip, " IPs · Stale")
                                    };
                                    return dom::btn_kids(
                                        "qbit-fleet-btn desktop-only",
                                        crate::api::fmt_pre(
                                            "3-IP fleet audit failed (click to retry): ",
                                            &err,
                                        ),
                                        "Retry 3-IP Fleet Egress Audit".to_string(),
                                        Box::new(move || fetch_qbit_ip_audit(app)),
                                        vec![dom::badge_icon("warn", lbl, IconKind::Warn)],
                                    );
                                }
                                let ips = arr_field(&audit, &["distinct_ips"]);
                                let max_ip = i_field(&audit, &["max_allowed"]).max(3) as usize;
                                let exceeded = b_field(&audit, &["exceeded"]) || ips.len() > max_ip;
                                let tone = if exceeded {
                                    "danger"
                                } else if ips.is_empty() {
                                    "info"
                                } else {
                                    "ok"
                                };
                                let lbl = if exceeded {
                                    crate::api::sbuf!(ips.len(), "/", max_ip, " IPs!")
                                } else {
                                    crate::api::sbuf!(ips.len(), "/", max_ip, " IPs")
                                };
                                let tip = if app.incognito.get() {
                                    "Strict-tracker 3-IP egress audit (IPs masked in Privacy Mode) — click for details".to_string()
                                } else if ips.is_empty() {
                                    "Strict-tracker 3-IP egress audit: no external IPs reported yet".to_string()
                                } else {
                                    let joined = ips
                                        .iter()
                                        .filter_map(Value::as_str)
                                        .collect::<Vec<_>>()
                                        .join(", ");
                                    crate::api::sbuf!(
                                        "Fleet egress IPs (",
                                        ips.len(),
                                        "/",
                                        max_ip,
                                        " BTN/PTP max): ",
                                        joined
                                    )
                                };
                                dom::btn_kids(
                                    "qbit-fleet-btn desktop-only",
                                    tip,
                                    "3-IP Fleet Egress Audit".to_string(),
                                    Box::new(move || {
                                        app.navigate(Route::Settings(SettingsTab::Setup));
                                    }),
                                    vec![dom::badge_icon(
                                        tone,
                                        lbl,
                                        if exceeded { IconKind::Alert } else { IconKind::Shield },
                                    )],
                                )
                            }))}
                            {dom::dyn_v_boxed(Box::new(move || {
                                let insts = app.qbit_instances.get();
                                if !app.module_active("bt-external") {
                                    return dom::empty();
                                }
                                if let Some(err) = app.qbit_fleet_error.get() {
                                    let lbl = if insts.is_empty() {
                                        "qBit Poll Err".to_string()
                                    } else {
                                        "qBit Stale".to_string()
                                    };
                                    return dom::btn_kids(
                                        "qbit-fleet-btn desktop-only",
                                        crate::api::fmt_pre(
                                            "qBit fleet poll failed (click to retry): ",
                                            &err,
                                        ),
                                        "Retry qBittorrent Fleet Poll".to_string(),
                                        Box::new(move || fetch_qbit_instances(app)),
                                        vec![dom::badge_icon("warn", lbl, IconKind::Warn)],
                                    );
                                }
                                qbit_topbar_summary(&insts)
                                    .map(|(tone, icon, lbl, tip)| {
                                        dom::btn_kids(
                                            "qbit-fleet-btn desktop-only",
                                            incognito_title(app, &tip),
                                            "Open qBittorrent Fleet, VPN & Preferences".to_string(),
                                            Box::new(move || {
                                                app.qbit_drawer_open.set(true);
                                                app.navigate(Route::Pipeline(PipelineTab::Transfers));
                                            }),
                                            vec![dom::badge_icon(tone, lbl, icon)],
                                        )
                                    })
                                    .unwrap_or_else(dom::empty)
                            }))}
                        }
                    }}
                    </div>
                    {services::button(app)}
                    {dom::show_if(
                        move || app.incognito.get(),
                        move || {
                            view! {
                                <button
                                    class="btn sm warning privacy-pill"
                                    type="button"
                                    aria-pressed="true"
                                    title="Privacy Mask ON — media titles, trackers, file paths & peer IPs are blurred for screenshots (hover 0.2s to peek). Click or press Shift+I to disable."
                                    on:click=move |_| app.toggle_incognito()
                                >
                                    {dom::icon(IconKind::EyeOff, 14)}
                                    <span>"Privacy ON"</span>
                                </button>
                            }
                            .into_any()
                        },
                    )}
                    <button
                        class=move || if app.display_popover_open.get() { "btn sm primary" } else { "btn sm" }
                        type="button"
                        aria-expanded=move || app.display_popover_open.get().to_string()
                        title="Display settings" aria-label="Display settings"
                        on:click=move |_| {
                            app.speed_popover_open.set(false);
                            app.modules_popover_open.set(false);
                            app.display_popover_open.update(|v| *v = !*v);
                        }
                    >
                        {dom::icon(IconKind::Sliders, 14)}
                        <span class="display-label">"Display ▾"</span>
                    </button>
                    <button
                        class="btn sm ghost desktop-only"
                        type="button"
                        title="Help & AI Assistant — diagnose warnings, inspect logs, or propose fixes"
                        aria-label="Help"
                        on:click=move |_| {
                            let topic = app.route.get_untracked().title().to_string();
                            app.help_ctx.set(Some(HelpContext {
                                topic,
                                summary: "Ask Monarr's built-in assistant to diagnose warnings, inspect logs, or propose fixes.".to_string(),
                            }));
                        }
                    >
                        {dom::icon(IconKind::Help, 14)}
                        <span>"Help"</span>
                    </button>
                    <button
                        class="btn sm"
                        type="button"
                        title="Refresh current view"
                        aria-label="Refresh"
                        on:click=move |_| app.trigger_refresh()
                    >
                        {dom::icon(IconKind::Refresh, 14)}
                        <span class="desktop-only">"Refresh"</span>
                    </button>
                </div>
            </header>

            {dom::show_if_boxed(
                Box::new(move || app.display_popover_open.get()),
                Box::new(move || display_popover_view(app)),
            )}

            {dom::show_if_boxed(
                Box::new(move || app.speed_popover_open.get()),
                Box::new(move || {
                    speed_popover_view(SpeedPopoverCtx {
                        app,
                        routing_info,
                        speed_inst,
                        dl_lim_kib,
                        ul_lim_kib,
                        alt_dl_kib,
                        alt_up_kib,
                        alt_speed,
                        lim_busy,
                        route_busy,
                        lim_err,
                        refresh_seq,
                    })
                }),
            )}

            {dom::show_if_boxed(
                Box::new(move || app.modules_popover_open.get()),
                Box::new(move || modules_popover_view(app)),
            )}

            <main class="app-main">
                {ws_disconnect_banner(app)}
                {shell_sync_banner(app)}
                {tv_nag_banner()}
                {children}
            </main>

            {cmd_palette()}
            {global_modals()}
            {danger_confirm_modal()}
            {toast_stack()}
        </div>
    }
    .into_any()
}

#[inline(never)]
pub fn portal_shell(children: AnyView) -> AnyView {
    let app = expect_context::<AppState>();

    let requests_label = if app
        .auth
        .get_untracked()
        .role
        .eq_ignore_ascii_case("manager")
    {
        "All Requests"
    } else {
        "My Requests"
    };
    view! {
        <div class="portal-shell">
            <header class="portal-header">
                <div class="flex">
                    <span class="brand-badge">{dom::icon(IconKind::Brand, 18)}</span>
                    <div>
                        <div class="brand-title">"MONARR REQUESTS"</div>
                        <div class="field-hint sensitive-text">{move || crate::api::fmt_pre("Signed in as ", &(app.auth.get().username))}</div>
                    </div>
                </div>
                <div class="segmented desktop-only">
                    {portal_seg_tab(app, RequestsTab::Discover, "Discover")}
                    {portal_seg_tab(app, RequestsTab::Requests, requests_label)}
                    {portal_seg_tab(app, RequestsTab::Issues, "Issues")}
                </div>
                <div class="flex">
                    {dom::btn_kids(
                        "btn sm ghost",
                        "Toggle theme".to_string(),
                        "Toggle theme".to_string(),
                        Box::new(move || app.toggle_theme()),
                        vec![dom::icon(IconKind::Theme, 15)],
                    )}
                    {dom::btn("btn sm", "Sign Out", move || lock_or_logout(app))}
                </div>
            </header>

            <main class="portal-main">
                {children}
            </main>

            <nav class="portal-bottom-nav" aria-label="Requests Portal Navigation">
                {portal_bottom_btn(app, RequestsTab::Discover, IconKind::Requests, "Discover")}
                {portal_bottom_btn(app, RequestsTab::Requests, IconKind::Schedule, requests_label)}
                {portal_bottom_btn(app, RequestsTab::Issues, IconKind::Help, "Issues")}
            </nav>

            {toast_stack()}
        </div>
    }
    .into_any()
}

#[inline(never)]
fn ws_disconnect_banner(app: AppState) -> AnyView {
    dom::dyn_v_boxed(Box::new(move || {
        let st = app.ws_state.get();
        let last_live = app.ws_last_live_ms.get();
        if st.is_live() || (matches!(st, WsConnState::Connecting) && last_live.is_none()) {
            return dom::empty();
        }
        let is_auth = matches!(st, WsConnState::AuthPaused);
        let is_alert = matches!(st, WsConnState::AuthPaused | WsConnState::Offline);
        let cls = if is_alert {
            "banner danger banner-flush ws-disconnect-banner"
        } else {
            "banner warn banner-flush ws-disconnect-banner"
        };
        let role = if is_alert { "alert" } else { "status" };
        let age = format_staleness_age(last_live, js_sys::Date::now());
        let detail = if is_auth {
            "Live updates paused — sign in again to resume real-time telemetry.".to_string()
        } else {
            crate::api::sbuf!(st.label(), " · ", age)
        };
        let can_reauth = is_auth
            && app
                .auth
                .get()
                .can_lock_session(crate::api::get_token().is_some());
        let cta = if can_reauth {
            dom::btn("btn xs primary", "Sign in again", move || {
                lock_or_logout(app)
            })
        } else {
            dom::btn("btn xs primary", "Reconnect now", move || {
                reconnect_events_ws(app)
            })
        };
        dom::el_role(
            cls,
            role,
            String::new(),
            false,
            vec![
                dom::el(
                    "flex wrap mw-0 g-6 ai-c",
                    vec![
                        dom::badge_icon(st.badge_tone(), st.label(), st.icon_kind()),
                        dom::span_t("fs-12", detail),
                    ],
                ),
                dom::el("flex g-6 shrink-0", vec![cta]),
            ],
        )
    }))
}

#[inline(never)]
fn shell_sync_banner(app: AppState) -> AnyView {
    dom::dyn_v_boxed(Box::new(move || {
        let Some(msg) = app.shell_sync_error.get() else {
            return dom::empty();
        };
        dom::el_role(
            "banner warn banner-flush",
            "status",
            String::new(),
            false,
            vec![
                dom::el(
                    "flex wrap mw-0 g-6 ai-c",
                    vec![
                        dom::badge_icon("warn", "Sync Stale".to_string(), IconKind::Warn),
                        dom::span_t("fs-12", msg),
                    ],
                ),
                dom::el(
                    "flex g-6 shrink-0",
                    vec![
                        dom::btn("btn xs primary", "Retry", move || hydrate_shell(app)),
                        dom::btn("btn xs ghost", "Dismiss", move || {
                            app.shell_sync_error.set(None);
                        }),
                    ],
                ),
            ],
        )
    }))
}

pub fn format_shell_sync_errors(errs: &[(&str, String)]) -> Option<String> {
    if errs.is_empty() {
        return None;
    }
    let mut names = String::new();
    for (idx, (label, _)) in errs.iter().enumerate() {
        if idx > 0 {
            names.push_str(", ");
        }
        names.push_str(label);
    }
    let first: String = errs[0].1.chars().take(120).collect();
    Some(crate::api::sbuf!(
        "Shell sync failed (",
        names,
        "): ",
        first
    ))
}

pub fn hydrate_shell(app: AppState) {
    spawn_local(async move {
        let mut errs: Vec<(&'static str, String)> = Vec::new();
        match api_get("/api/v1/status").await {
            Ok(v) => {
                let _ = app.status.try_set(v);
            }
            Err(e) => errs.push(("status", e.to_string())),
        }
        let epoch = app.module_epoch.get_untracked();
        match api_get("/api/v1/modules").await {
            Ok(_)
                if app.module_epoch.get_untracked() != epoch
                    || app.module_change.get_untracked().is_some() => {}
            Ok(v) => {
                let _ = app.modules.try_set(arr_field(&v, &["modules"]).to_vec());
            }
            Err(e) => errs.push(("modules", e.to_string())),
        }
        match api_get("/api/v1/events/recent").await {
            Ok(v) => {
                let list = if let Some(a) = v.as_array() {
                    a.clone()
                } else {
                    arr_field(&v, &["events"]).to_vec()
                };
                let _ = app.events.try_set(list);
            }
            Err(e) => errs.push(("events", e.to_string())),
        }
        match api_get("/api/v1/tv-alerts").await {
            Ok(v) => {
                let _ = app
                    .tv_alerts
                    .try_set(arr_field(&v, &["alerts", "items"]).to_vec());
            }
            Err(e) => errs.push(("tv-alerts", e.to_string())),
        }
        if !app.module_active("bt-external") && !app.module_active("usenet") {
            let _ = app.dl_rate_bps.try_set(0);
            let _ = app.ul_rate_bps.try_set(0);
            let _ = app
                .shell_sync_error
                .try_set(format_shell_sync_errors(&errs));
            return;
        }
        match api_get("/api/v1/transfers?summary=true").await {
            Ok(v) => {
                if let (Some(dl), Some(ul)) = (
                    v.get("download_rate_bps").and_then(Value::as_u64),
                    v.get("upload_rate_bps").and_then(Value::as_u64),
                ) {
                    let _ = app.dl_rate_bps.try_set(dl);
                    let _ = app.ul_rate_bps.try_set(ul);
                } else {
                    errs.push(("transfers", "Transfer rates unavailable".into()));
                }
            }
            Err(e) => errs.push(("transfers", e.to_string())),
        }
        let _ = app
            .shell_sync_error
            .try_set(format_shell_sync_errors(&errs));
    });
}

#[cfg(test)]
mod shell_sync_tests {
    use super::{
        format_mib_preview, format_shell_sync_errors, format_staleness_age, parse_kib_limit,
        route_matches_group, use_qbit_v2_limits,
    };
    use crate::state::{LibraryTab, OpsTab, PipelineTab, RequestsTab, Route, SettingsTab};

    #[test]
    fn formats_empty_single_and_multi_sync_errors() {
        assert_eq!(format_shell_sync_errors(&[]), None);
        assert_eq!(
            format_shell_sync_errors(&[("status", "HTTP 502: bad gateway".to_string())]).as_deref(),
            Some("Shell sync failed (status): HTTP 502: bad gateway")
        );
        assert_eq!(
            format_shell_sync_errors(&[
                ("status", "network error".to_string()),
                ("transfers", "HTTP 503: down".to_string()),
            ])
            .as_deref(),
            Some("Shell sync failed (status, transfers): network error")
        );
    }

    #[test]
    fn route_group_matches_across_subtabs() {
        assert!(route_matches_group(&Route::Overview, &Route::Overview));
        assert!(route_matches_group(&Route::Globe, &Route::Globe));
        assert!(route_matches_group(
            &Route::Library(LibraryTab::Movies),
            &Route::Library(LibraryTab::Tv),
        ));
        assert!(!route_matches_group(
            &Route::Requests(RequestsTab::Issues),
            &Route::Requests(RequestsTab::Discover),
        ));
        assert!(route_matches_group(
            &Route::Requests(RequestsTab::Issues),
            &Route::Pipeline(PipelineTab::Transfers),
        ));
        assert!(route_matches_group(
            &Route::Ops(OpsTab::Guardian),
            &Route::Settings(SettingsTab::Setup)
        ));
        assert!(!route_matches_group(
            &Route::Library(LibraryTab::Schedule),
            &Route::Overview
        ));
        assert!(route_matches_group(
            &Route::Library(LibraryTab::Schedule),
            &Route::Library(LibraryTab::Schedule)
        ));
        assert!(!route_matches_group(
            &Route::Globe,
            &Route::Pipeline(PipelineTab::Transfers)
        ));
        assert!(route_matches_group(
            &Route::Pipeline(PipelineTab::History),
            &Route::Pipeline(PipelineTab::Transfers),
        ));
        assert!(route_matches_group(
            &Route::Ops(OpsTab::Plex),
            &Route::Ops(OpsTab::Guardian),
        ));
        assert!(route_matches_group(
            &Route::Settings(SettingsTab::System),
            &Route::Settings(SettingsTab::Indexers),
        ));
        assert!(!route_matches_group(
            &Route::Overview,
            &Route::Settings(SettingsTab::Indexers),
        ));
    }

    #[test]
    fn formats_mib_preview_values() {
        assert_eq!(format_mib_preview(""), "Unlimited");
        assert_eq!(format_mib_preview("0"), "Unlimited");
        assert_eq!(format_mib_preview("5120"), "5.00 MiB/s");
        assert_eq!(format_mib_preview("abc"), "Invalid");
    }

    #[test]
    fn speed_limit_validation_and_backend_selection() {
        assert_eq!(parse_kib_limit("", "DL Cap"), Ok(0));
        assert_eq!(parse_kib_limit("0", "DL Cap"), Ok(0));
        assert_eq!(parse_kib_limit("1024", "DL Cap"), Ok(1_048_576));
        assert!(parse_kib_limit("abc", "DL Cap").is_err());
        assert!(parse_kib_limit("-5", "DL Cap").is_err());
        assert!(parse_kib_limit("1.5", "DL Cap").is_err());

        assert!(use_qbit_v2_limits("qbittorrent", true));
        assert!(use_qbit_v2_limits("", true));
        assert!(!use_qbit_v2_limits("transmission", true));
        assert!(!use_qbit_v2_limits("qbittorrent", false));

        assert_eq!(
            format_staleness_age(None, 10_000.0),
            "Live stream unavailable"
        );
        assert_eq!(
            format_staleness_age(Some(8_000.0), 10_000.0),
            "Last live <5s ago"
        );
        assert_eq!(
            format_staleness_age(Some(10_000.0), 42_000.0),
            "Last live 32s ago"
        );
        assert_eq!(
            format_staleness_age(Some(0.0), 180_000.0),
            "Last live 3m ago"
        );
    }
}
