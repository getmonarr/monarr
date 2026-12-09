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
    parse_module_status, AppState, HelpContext, LibraryTab, ModuleStatus, OpsTab, PipelineTab,
    RequestsTab, Route, SettingsTab,
};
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
fn spawn_routing_and_limits_refresh(
    app: AppState,
    inst_id: String,
    routing_info: RwSignal<Value>,
    dl_lim_kib: RwSignal<String>,
    ul_lim_kib: RwSignal<String>,
    alt_dl_kib: RwSignal<String>,
    alt_up_kib: RwSignal<String>,
) {
    spawn_req_cb(
        app,
        "GET",
        "/api/v1/transfers/routing".to_string(),
        None,
        None,
        "",
        Box::new(move |r| {
            let _ = routing_info.try_set(r);
        }),
    );
    let qid = resolve_qbit_target_id(app, &inst_id);
    if !qid.is_empty() {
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
                apply_speed_limits_v2(&v, dl_lim_kib, ul_lim_kib, alt_dl_kib, alt_up_kib);
            }),
        );
    }
    spawn_req_cb(
        app,
        "GET",
        limits_endpoint(&inst_id),
        None,
        None,
        "",
        Box::new(move |v| {
            apply_limits_value(&v, dl_lim_kib, ul_lim_kib, app.qbit_alt_speed);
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
        "Alt-Speed toggle failed",
        Box::new(move |v| {
            apply_limits_value(&v, dl_lim_kib, ul_lim_kib, app.qbit_alt_speed);
            if v.get("alt_speed_enabled").is_none() {
                app.qbit_alt_speed.set(next);
            }
            app.toast(
                "ok",
                if app.qbit_alt_speed.get_untracked() {
                    "Alt-Speed (Turtle) enabled"
                } else {
                    "Alt-Speed (Turtle) disabled"
                },
            );
        }),
    );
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
        fetch_qbit_instances(app);
        spawn_routing_and_limits_refresh(
            app,
            speed_inst.get_untracked(),
            routing_info,
            dl_lim_kib,
            ul_lim_kib,
            alt_dl_kib,
            alt_up_kib,
        );
    });

    Effect::new(move |_| {
        if app.speed_popover_open.get() {
            spawn_routing_and_limits_refresh(
                app,
                speed_inst.get(),
                routing_info,
                dl_lim_kib,
                ul_lim_kib,
                alt_dl_kib,
                alt_up_kib,
            );
        }
    });

    let is_active = move |r: &Route| -> bool {
        let cur = app.route.get();
        matches!(
            (r, &cur),
            (Route::Overview, Route::Overview)
                | (Route::Library(_), Route::Library(_))
                | (Route::Requests(_), Route::Requests(_))
                | (Route::Pipeline(_), Route::Pipeline(_))
                | (Route::Globe, Route::Globe)
                | (Route::Ops(_), Route::Ops(_))
                | (Route::Settings(_), Route::Settings(_))
        )
    };

    let status_summary = move || {
        let st = app.status.get();
        let (running, compiled, unhealthy, _uncompiled) = app.module_counts();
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
        (running, compiled, unhealthy, dl, ul, read_only)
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

            <aside class=move || if app.mobile_rail_open.get() { "app-rail open" } else { "app-rail" } aria-label="Primary Navigation">
                <div class="rail-brand">
                    <button class="brand-btn" type="button" on:click=move |_| app.navigate(Route::Overview)>
                        <span class="brand-badge">
                            {dom::icon(IconKind::Brand, 18)}
                        </span>
                        <span class="brand-meta">
                            <span class="brand-title">"MONARR"</span>
                            <span class="brand-sub trunc">"Control Plane"</span>
                        </span>
                    </button>
                    <button
                        class="rail-collapse-btn desktop-only"
                        type="button"
                        aria-label="Toggle sidebar width"
                        on:click=move |_| app.rail_collapsed.update(|v| *v = !*v)
                    >
                        {move || if app.rail_collapsed.get() {
                            dom::icon(IconKind::ChevronRight, 15)
                        } else {
                            dom::icon(IconKind::ChevronLeft, 15)
                        }}
                    </button>
                </div>

                <nav class="rail-scroll">
                    <div class="rail-group">
                        <div class="rail-group-label">"Observe & Browse"</div>
                        <button
                            class=move || if is_active(&Route::Overview) { "rail-item active" } else { "rail-item" }
                            type="button"
                            on:click=move |_| app.navigate(Route::Overview)
                        >
                            <span class="rail-item-main">{dom::icon(IconKind::Overview, 16)}<span class="rail-label">"Overview"</span></span>
                        </button>
                        <button
                            class=move || if is_active(&Route::Library(LibraryTab::Tv)) { "rail-item active" } else { "rail-item" }
                            type="button"
                            on:click=move |_| app.navigate(Route::Library(LibraryTab::Tv))
                        >
                            <span class="rail-item-main">{dom::icon(IconKind::Library, 16)}<span class="rail-label">"Library"</span></span>
                        </button>
                        <button
                            class=move || if is_active(&Route::Requests(RequestsTab::Discover)) { "rail-item active" } else { "rail-item" }
                            type="button"
                            on:click=move |_| app.navigate(Route::Requests(RequestsTab::Discover))
                        >
                            <span class="rail-item-main">{dom::icon(IconKind::Requests, 16)}<span class="rail-label">"Requests"</span></span>
                        </button>
                    </div>

                    <div class="rail-group">
                        <div class="rail-group-label">"Move & Protect"</div>
                        <button
                            class=move || if is_active(&Route::Pipeline(PipelineTab::Transfers)) { "rail-item active" } else { "rail-item" }
                            type="button"
                            on:click=move |_| app.navigate(Route::Pipeline(PipelineTab::Transfers))
                        >
                            <span class="rail-item-main">{dom::icon(IconKind::Pipeline, 16)}<span class="rail-label">"Pipeline"</span></span>
                        </button>
                        <button
                            class=move || if is_active(&Route::Globe) { "rail-item active" } else { "rail-item" }
                            type="button"
                            on:click=move |_| app.navigate(Route::Globe)
                        >
                            <span class="rail-item-main">{dom::icon(IconKind::Globe, 16)}<span class="rail-label">"Swarm Globe"</span></span>
                        </button>
                        <button
                            class=move || if is_active(&Route::Ops(OpsTab::Guardian)) { "rail-item active" } else { "rail-item" }
                            type="button"
                            on:click=move |_| app.navigate(Route::Ops(OpsTab::Guardian))
                        >
                            <span class="rail-item-main">{dom::icon(IconKind::Ops, 16)}<span class="rail-label">"Operations"</span></span>
                        </button>
                    </div>

                    <div class="rail-group">
                        <div class="rail-group-label">"Configure"</div>
                        <button
                            class=move || if is_active(&Route::Settings(SettingsTab::Indexers)) { "rail-item active" } else { "rail-item" }
                            type="button"
                            on:click=move |_| app.navigate(Route::Settings(SettingsTab::Indexers))
                        >
                            <span class="rail-item-main">{dom::icon(IconKind::Settings, 16)}<span class="rail-label">"Settings"</span></span>
                        </button>
                    </div>
                </nav>

                <div class="rail-footer">
                    <div class="ws-status" title=move || app.ws_state.get().label()>
                        <div class="flex mw-0 g-4">
                            <span class=move || app.ws_state.get().dot_class()></span>
                            <span class="rail-footer-text flex mw-0 g-4">
                                {move || dom::icon(app.ws_state.get().icon_kind(), 12)}
                                <span class="trunc">{move || app.ws_state.get().label()}</span>
                            </span>
                        </div>
                        <div class="flex g-2 shrink-0">
                            {move || {
                                (!app.ws_state.get().is_live()).then(|| {
                                    view! {
                                        <button
                                            class="btn xs ghost rail-footer-text"
                                            type="button"
                                            title="Reconnect live stream"
                                            on:click=move |_| reconnect_events_ws(app)
                                        >"Reconnect"</button>
                                    }
                                })
                            }}
                            <button
                                class="btn xs ghost rail-footer-text"
                                type="button"
                                title="Lock session"
                                on:click=move |_| {
                                    clear_token();
                                    stop_events_ws(app);
                                    globe_disconnect();
                                    spawn_local(async { let _ = api_post("/api/v1/auth/logout", json!({})).await; });
                                    app.auth.update(|a| a.unlocked = false);
                                }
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
                        on:click=move |_| app.mobile_rail_open.update(|v| *v = !*v)
                    >
                        {dom::icon(IconKind::Menu, 18)}
                    </button>
                    <button
                        class="cmd-trigger"
                        type="button"
                        on:click=move |_| app.cmd_open.set(true)
                        title="Command Palette (⌘K)"
                    >
                        <span class="flex">
                            {dom::icon(IconKind::Search, 14)}
                            <span class="cmd-trigger-text">"Search library, transfers, jump..."</span>
                        </span>
                        <kbd>"⌘K"</kbd>
                    </button>
                    <div class="topbar-title-group">
                        <h1 class="topbar-title">{move || app.route.get().title()}</h1>
                    </div>
                </div>

                <div class="topbar-right">
                    {move || {
                        let (running, compiled, unhealthy, dl, ul, read_only) = status_summary();
                        let mod_btn_cls = if unhealthy > 0 { "btn sm warning" } else { "btn sm" };
                        let mod_btn_title = crate::api::sbuf!("Runtime Modules: ", running, " running / ", compiled, " compiled (", unhealthy, " unhealthy)");
                        let routing_val = routing_info.get();
                        let default_be = s_field(&routing_val, &["default_backend"]).to_string();
                        let speed_title = if default_be.is_empty() {
                            "BT Client & Speed Control — click to switch default client or adjust speed limits".to_string()
                        } else {
                            crate::api::fmt_wrap("BT Client & Speed Control · Default: ", &(backend_display_name(&default_be)), " — click to switch default client or adjust limits")
                        };
                        view! {
                            {read_only.then(|| view! {
                                <button
                                    class="btn xs warning"
                                    type="button"
                                    on:click=move |_| app.navigate(Route::Settings(SettingsTab::Setup))
                                >"Read-Only"</button>
                            })}
                            <button
                                class=move || if alt_speed.get() { "live-rate-pill desktop-only alt-on" } else { "live-rate-pill desktop-only" }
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
                                    let short_lbl = backend_short_badge(&default_be).to_string();
                                    view! { <span class="badge accent">{short_lbl}</span> }
                                })}
                                <span class="fg-accent">{crate::api::fmt_pre("↓ ", &(fmt_speed(dl)))}</span>
                                <span class="fg-warn">{crate::api::fmt_pre("↑ ", &(fmt_speed(ul)))}</span>
                                {move || alt_speed.get().then(|| view! { <span class="badge warn">"ALT"</span> })}
                            </button>
                            {dom::btn_dyn_boxed(
                                Box::new(move || if alt_speed.get() { "btn sm warning desktop-only" } else { "btn sm desktop-only" }),
                                Box::new(move || lim_busy.get()),
                                Box::new(move || if alt_speed.get() { "Turtle ON".to_string() } else { "Turtle".to_string() }),
                                Box::new(move || {
                                    spawn_toggle_alt_speed(
                                        app,
                                        speed_inst.get_untracked(),
                                        dl_lim_kib,
                                        ul_lim_kib,
                                        lim_busy,
                                    )
                                }),
                            )}
                            {dom::dyn_v_boxed(Box::new(move || {
                                if !app.qbit_session_paused.get() {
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
                                            tip,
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
                            <button
                                class=mod_btn_cls
                                type="button"
                                on:click=move |_| {
                                    app.speed_popover_open.set(false);
                                    app.display_popover_open.set(false);
                                    app.modules_popover_open.update(|v| *v = !*v);
                                }
                                title=mod_btn_title
                            >
                                {crate::api::sbuf!("Modules (", running, "/", compiled, ")")}
                            </button>
                        }
                    }}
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
                        title="Display settings: Theme, Density, UI Scale & Privacy Mask"
                        on:click=move |_| {
                            app.speed_popover_open.set(false);
                            app.modules_popover_open.set(false);
                            app.display_popover_open.update(|v| *v = !*v);
                        }
                    >
                        {dom::icon(IconKind::Sliders, 14)}
                        <span>"Display ▾"</span>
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

            {dom::show_if(
                move || app.display_popover_open.get(),
                move || {
                    view! {
                        <div class="popover-backdrop" on:click=move |_| app.display_popover_open.set(false)></div>
                        <div class="popover-card display-popover" role="dialog" aria-label="Display Settings">
                            <div class="row">
                                <strong>"Display"</strong>
                                <button class="btn xs" type="button" on:click=move |_| app.display_popover_open.set(false)>"Close"</button>
                            </div>
                            <div class="display-section">
                                <span class="field-label">"Theme"</span>
                                <div class="segmented">
                                    {[("dark", "Dark"), ("light", "Light")].into_iter().map(|(val, lbl)| view! {
                                        <button
                                            type="button"
                                            class=move || if app.theme.get() == val { "seg-btn active" } else { "seg-btn" }
                                            on:click=move |_| app.set_theme(val)
                                        >{lbl}</button>
                                    }).collect_view()}
                                </div>
                            </div>
                            <div class="display-section">
                                <span class="field-label">"Density"</span>
                                <div class="segmented">
                                    {[("comfortable", "Comfortable"), ("compact", "Compact")].into_iter().map(|(val, lbl)| view! {
                                        <button
                                            type="button"
                                            class=move || if app.density.get() == val { "seg-btn active" } else { "seg-btn" }
                                            on:click=move |_| app.set_density(val)
                                        >{lbl}</button>
                                    }).collect_view()}
                                </div>
                            </div>
                            <div class="display-section">
                                <span class="field-label">"UI Scale"</span>
                                <div class="segmented">
                                    {[("90", "90%"), ("100", "100%"), ("110", "110%"), ("125", "125%")].into_iter().map(|(val, lbl)| view! {
                                        <button
                                            type="button"
                                            class=move || if app.ui_scale.get() == val { "seg-btn active" } else { "seg-btn" }
                                            on:click=move |_| app.set_ui_scale(val)
                                        >{lbl}</button>
                                    }).collect_view()}
                                </div>
                            </div>
                            <div class="display-section">
                                <div class="stack g-2">
                                    <span class="field-label flex g-5">{dom::icon(IconKind::Eye, 13)}"Privacy Mask"</span>
                                    <span class="field-hint">"Blurs titles, trackers, paths, peer IPs · Shift+I"</span>
                                </div>
                                <div class="segmented">
                                    {[(false, "Off"), (true, "On")].into_iter().map(|(on, lbl)| view! {
                                        <button
                                            type="button"
                                            class=move || if app.incognito.get() == on { "seg-btn active" } else { "seg-btn" }
                                            on:click=move |_| {
                                                if app.incognito.get_untracked() != on {
                                                    app.toggle_incognito();
                                                }
                                            }
                                        >{lbl}</button>
                                    }).collect_view()}
                                </div>
                            </div>
                        </div>
                    }
                    .into_any()
                },
            )}

            {dom::show_if(
                move || app.speed_popover_open.get(),
                move || {
                    view! {
                        <div class="popover-backdrop" on:click=move |_| app.speed_popover_open.set(false)></div>
                        <div class="popover-card speed-popover" role="dialog" aria-label="BT Client and Speed Control">
                            <div class="row">
                                <div class="stack g-2">
                                    <strong>"BT Client & Speed Control"</strong>
                            <span class="field-hint">"Default torrent routing & global bandwidth limits"</span>
                        </div>
                        <button class="btn xs" type="button" on:click=move |_| app.speed_popover_open.set(false)>"Close"</button>
                    </div>

                    <div class="speed-section">
                        {move || {
                            let insts = app.qbit_instances.get();
                            if insts.len() <= 1 {
                                return dom::empty();
                            }
                            let mut opts = vec![(String::new(), "Default Instance".to_string())];
                            for i in &insts {
                                let id = s_field(i, &["instance_id"]).to_string();
                                let dn = s_field(i, &["display_name"]);
                                let lbl = if dn.is_empty() { id.clone() } else { crate::api::sbuf!(dn, " (", id, ")") };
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
                        }}
                        <div class="row">
                            <span class="field-label">"Default BT Client"</span>
                            {move || {
                                let r = routing_info.get();
                                let def = s_field(&r, &["default_backend"]);
                                if def.is_empty() {
                                    view! { <span class="field-hint">"Loading..."</span> }.into_any()
                                } else {
                                    view! { <span class="badge accent">{backend_display_name(def).to_string()}</span> }.into_any()
                                }
                            }}
                        </div>
                        {move || {
                            let r = routing_info.get();
                            let def = s_field(&r, &["default_backend"]).to_string();
                            let reg: Vec<String> = arr_field(&r, &["registered_backends"])
                                .iter()
                                .filter_map(|v| v.as_str().map(ToString::to_string))
                                .collect();
                            let clients = arr_field(&r, &["clients"]).to_vec();

                            if r.is_null() {
                                return view! { <div class="field-hint">"Fetching client routing..."</div> }.into_any();
                            }
                            if reg.is_empty() {
                                return view! { <div class="field-hint">"No transfer backends registered."</div> }.into_any();
                            }

                            view! {
                                <div class="segmented speed-clients">
                                    {reg.into_iter().map(|kind| {
                                        let label = backend_display_name(&kind).to_string();
                                        let is_active = kind == def;
                                        let client_info = clients.iter().find(|c| s_field(c, &["backend"]) == kind);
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
                                                Some(("ok", ver.to_string(), crate::api::sbuf!(label, " ", ver)))
                                            } else {
                                                None
                                            }
                                        });
                                        let kind_click = kind.clone();
                                        let label_toast = label.clone();
                                        view! {
                                            <button
                                                type="button"
                                                class=if is_active { "seg-btn active" } else { "seg-btn" }
                                                disabled=move || route_busy.get()
                                                aria-pressed=is_active.to_string()
                                                on:click=move |_| {
                                                    if is_active || route_busy.get_untracked() {
                                                        return;
                                                    }
                                                    let next_kind = kind_click.clone();
                                                    let next_label = label_toast.clone();
                                                    route_busy.set(true);
                                                    spawn_local(async move {
                                                        let res = api_post(
                                                            "/api/v1/transfers/routing",
                                                            json!({ "default_backend": next_kind }),
                                                        ).await;
                                                        match res {
                                                            Ok(updated) => {
                                                                routing_info.set(updated);
                                                                if let Ok(lim) = api_get("/api/v1/transfers/limits").await {
                                                                    apply_limits_value(&lim, dl_lim_kib, ul_lim_kib, alt_speed);
                                                                }
                                                                route_busy.set(false);
                                                                app.toast("ok", crate::api::fmt_pre("Default BT client set to ", &(next_label)));
                                                                app.trigger_refresh();
                                                            }
                                                            Err(e) => {
                                                                route_busy.set(false);
                                                                app.toast("danger", crate::api::fmt_pre("Default client switch failed: ", &(e)));
                                                            }
                                                        }
                                                    });
                                                }
                                            >
                                                <span>{label}</span>
                                                {ver_badge.map(|(tone, txt, tip)| {
                                                    let cls = crate::api::fmt_wrap("badge ", &(tone), " mono");
                                                    view! { <span class=cls title=tip>{txt}</span> }
                                                })}
                                            </button>
                                        }
                                    }).collect_view()}
                                </div>
                            }.into_any()
                        }}
                        {move || {
                            let r = routing_info.get();
                            if r.is_null() {
                                return ().into_any();
                            }
                            let (summary, full_tip) = format_tracker_pins_summary(&r);
                            view! {
                                <div class="field-hint" title=full_tip>{summary}</div>
                            }.into_any()
                        }}
                    </div>

                    <div class="speed-section">
                        {move || {
                            let insts = app.qbit_instances.get();
                            if insts.len() <= 1 {
                                return dom::empty();
                            }
                            let mut opts = vec![(String::new(), "Default Instance".to_string())];
                            for i in &insts {
                                let id = s_field(i, &["instance_id"]).to_string();
                                let dn = s_field(i, &["display_name"]);
                                let lbl = if dn.is_empty() { id.clone() } else { crate::api::sbuf!(dn, " (", id, ")") };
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
                        }}
                        <div class="row">
                            <span class="field-label">
                                {move || {
                                    let r = routing_info.get();
                                    let def = s_field(&r, &["default_backend"]);
                                    if def.is_empty() {
                                        "Speed Limits".to_string()
                                    } else {
                                        crate::api::fmt_pre("Speed Limits · Default: ", &(backend_display_name(def)))
                                    }
                                }}
                            </span>
                            <div class="speed-live-readout">
                                {move || {
                                    let (_, _, _, dl, ul, _) = status_summary();
                                    view! {
                                        <span class="fg-accent">{crate::api::fmt_pre("↓ ", &(fmt_speed(dl)))}</span>
                                        <span class="fg-warn">{crate::api::fmt_pre("↑ ", &(fmt_speed(ul)))}</span>
                                    }
                                }}
                            </div>
                        </div>

                        <div class="row">
                            <span class="field-hint">"Session & Alt-Speed"</span>
                            <div class="flex g-6">
                                {dom::dyn_v_boxed(Box::new(move || {
                                    if app.qbit_instances.with(Vec::is_empty) {
                                        return dom::empty();
                                    }
                                    let paused = app.qbit_session_paused.get();
                                    dom::btn_dis(
                                        if paused { "btn sm primary" } else { "btn sm warning" },
                                        if paused { "Resume Session" } else { "Pause Session" }.to_string(),
                                        lim_busy.get(),
                                        move || {
                                            let qid = resolve_qbit_target_id(app, &speed_inst.get_untracked());
                                            spawn_qbit_session_toggle(app, qid, paused, lim_busy);
                                        },
                                    )
                                }))}
                                <button
                                    class=move || if alt_speed.get() { "btn sm warning" } else { "btn sm" }
                                    type="button"
                                    disabled=move || lim_busy.get()
                                    on:click=move |_| {
                                        spawn_toggle_alt_speed(
                                            app,
                                            speed_inst.get_untracked(),
                                            dl_lim_kib,
                                            ul_lim_kib,
                                            lim_busy,
                                        );
                                    }
                                >
                                    {move || if alt_speed.get() { "Alt-Speed: ON" } else { "Alt-Speed: OFF" }}
                                </button>
                            </div>
                        </div>

                        <div class="chip-bar speed-presets" role="group" aria-label="Speed Limit Presets">
                            {[
                                ("0", "Unlimited"),
                                ("5120", "5 MiB/s"),
                                ("25600", "25 MiB/s"),
                                ("51200", "50 MiB/s"),
                            ].into_iter().map(|(kib, label)| {
                                view! {
                                    <button
                                        type="button"
                                        class=move || {
                                            if dl_lim_kib.get().trim() == kib && ul_lim_kib.get().trim() == kib {
                                                "chip active"
                                            } else {
                                                "chip"
                                            }
                                        }
                                        on:click=move |_| {
                                            dl_lim_kib.set(kib.to_string());
                                            ul_lim_kib.set(kib.to_string());
                                        }
                                    >{label}</button>
                                }
                            }).collect_view()}
                        </div>

                        <div class="speed-cap-grid">
                            <div class="speed-cap-row">
                                <label class="field-label" for="speed-dl-cap">"DL Cap (KiB/s)"</label>
                                <input
                                    id="speed-dl-cap"
                                    type="number"
                                    min="0"
                                    class="input-sm mono"
                                    prop:value=move || dl_lim_kib.get()
                                    on:input=move |ev| dl_lim_kib.set(event_target_value(&ev))
                                />
                                <span class="speed-mib-preview mono">{move || format_mib_preview(&dl_lim_kib.get())}</span>
                            </div>
                            <div class="speed-cap-row">
                                <label class="field-label" for="speed-ul-cap">"UL Cap (KiB/s)"</label>
                                <input
                                    id="speed-ul-cap"
                                    type="number"
                                    min="0"
                                    class="input-sm mono"
                                    prop:value=move || ul_lim_kib.get()
                                    on:input=move |ev| ul_lim_kib.set(event_target_value(&ev))
                                />
                                <span class="speed-mib-preview mono">{move || format_mib_preview(&ul_lim_kib.get())}</span>
                            </div>
                            {dom::show_if(
                                move || !app.qbit_instances.with(Vec::is_empty),
                                move || {
                                    dom::el(
                                        "stack g-6",
                                        vec![
                                            dom::el(
                                                "speed-cap-row",
                                                vec![
                                                    dom::span_t("field-label", "Alt DL (KiB/s)".to_string()),
                                                    dom::input_aria("number", "input-sm mono", "0", "Alt download limit KiB/s", alt_dl_kib, None),
                                                    dom::span_dyn("speed-mib-preview mono", Box::new(move || format_mib_preview(&alt_dl_kib.get()))),
                                                ],
                                            ),
                                            dom::el(
                                                "speed-cap-row",
                                                vec![
                                                    dom::span_t("field-label", "Alt UL (KiB/s)".to_string()),
                                                    dom::input_aria("number", "input-sm mono", "0", "Alt upload limit KiB/s", alt_up_kib, None),
                                                    dom::span_dyn("speed-mib-preview mono", Box::new(move || format_mib_preview(&alt_up_kib.get()))),
                                                ],
                                            ),
                                        ],
                                    )
                                },
                            )}
                        </div>

                        <div class="row">
                            <span class="field-hint">"0 KiB/s = Unlimited"</span>
                            <button
                                class="btn sm primary"
                                type="button"
                                disabled=move || lim_busy.get()
                                on:click=move |_| {
                                    let dl = dl_lim_kib.get_untracked().trim().parse::<u64>().unwrap_or(0).saturating_mul(1024);
                                    let ul = ul_lim_kib.get_untracked().trim().parse::<u64>().unwrap_or(0).saturating_mul(1024);
                                    let alt_dl = alt_dl_kib.get_untracked().trim().parse::<u64>().unwrap_or(0).saturating_mul(1024);
                                    let alt_ul = alt_up_kib.get_untracked().trim().parse::<u64>().unwrap_or(0).saturating_mul(1024);
                                    let alt = alt_speed.get_untracked();
                                    let raw_inst = speed_inst.get_untracked();
                                    let qid = resolve_qbit_target_id(app, &raw_inst);
                                    if !qid.is_empty() {
                                        spawn_req_cb(
                                            app,
                                            "PUT",
                                            crate::api::fmt_wrap("/api/v1/qbit/instances/", &url_encode(&qid), "/speed-limits"),
                                            Some(json!({
                                                "dl_limit": dl as i64,
                                                "up_limit": ul as i64,
                                                "alt_dl_limit": alt_dl as i64,
                                                "alt_up_limit": alt_ul as i64,
                                            })),
                                            Some(lim_busy),
                                            "Save Speed Limits V2 failed",
                                            Box::new(move |v| {
                                                apply_speed_limits_v2(&v, dl_lim_kib, ul_lim_kib, alt_dl_kib, alt_up_kib);
                                                app.toast("ok", "Global & Alt speed limits saved");
                                                app.trigger_refresh();
                                            }),
                                        );
                                    } else {
                                        spawn_req_cb(
                                            app,
                                            "PUT",
                                            limits_endpoint(&raw_inst),
                                            Some(json!({ "download_limit_bps": dl, "upload_limit_bps": ul, "alt_speed_enabled": alt })),
                                            Some(lim_busy),
                                            "Save limits failed",
                                            Box::new(move |v| {
                                                apply_limits_value(&v, dl_lim_kib, ul_lim_kib, alt_speed);
                                                app.toast("ok", "Global speed limits saved");
                                                app.trigger_refresh();
                                            }),
                                        );
                                    }
                                }
                            >"Apply Limits"</button>
                        </div>
                    </div>
                </div>
                    }
                    .into_any()
                },
            )}

            {dom::show_if(
                move || app.modules_popover_open.get(),
                move || {
                    view! {
                        <div class="popover-backdrop" on:click=move |_| app.modules_popover_open.set(false)></div>
                        <div class="popover-card" role="dialog" aria-label="Module Status">
                            <div class="row">
                                <strong>"Runtime Modules"</strong>
                                <div class="flex">
                                    <button class="btn xs primary" type="button" on:click=move |_| app.navigate(Route::Settings(SettingsTab::Setup))>"Manage"</button>
                                    <button class="btn xs" type="button" on:click=move |_| app.modules_popover_open.set(false)>"Close"</button>
                                </div>
                            </div>
                            {move || {
                                let mut compiled_mods = Vec::new();
                                let mut uncompiled_mods = Vec::new();
                                for m in app.modules.get() {
                                    let st = parse_module_status(&m);
                                    if st == ModuleStatus::NotCompiled {
                                        uncompiled_mods.push(m);
                                    } else {
                                        compiled_mods.push((m, st));
                                    }
                                }
                                view! {
                                    <div class="flex wrap">
                                        {compiled_mods.into_iter().map(|(m, st)| {
                                            let id = s_field(&m, &["id", "name"]).to_string();
                                            let err = s_field(&m, &["last_error"]);
                                            let tip = if err.is_empty() {
                                                crate::api::sbuf!(id, ": ", st.label())
                                            } else {
                                                crate::api::sbuf!(id, ": ", st.label(), " — ", err)
                                            };
                                            view! {
                                                <span title=tip>
                                                    {dom::status_badge(st.badge_tone(), crate::api::sbuf!(id, " · ", st.label()))}
                                                </span>
                                            }
                                        }).collect_view()}
                                    </div>
                                    {(!uncompiled_mods.is_empty()).then(|| {
                                        let cnt = uncompiled_mods.len();
                                        view! {
                                            <details class="debug-raw">
                                                <summary>{crate::api::fmt_wrap("Not compiled in this build (", &(cnt), ")")}</summary>
                                                <div class="flex wrap mt-8">
                                                    {uncompiled_mods.into_iter().map(|m| {
                                                        let id = s_field(&m, &["id", "name"]).to_string();
                                                        let desc = s_field(&m, &["description"]).to_string();
                                                        let tip = if desc.is_empty() {
                                                            crate::api::fmt_suf(&(id), ": Not Compiled")
                                                        } else {
                                                            crate::api::sbuf!(id, ": Not Compiled — ", desc)
                                                        };
                                                        view! { <span class="badge" title=tip>{crate::api::fmt_suf(&(id), " · Not Compiled")}</span> }
                                                    }).collect_view()}
                                                </div>
                                            </details>
                                        }
                                    })}
                                }
                            }}
                        </div>
                    }
                    .into_any()
                },
            )}

            <main class="app-main">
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

    let is_tab = move |t: RequestsTab| matches!(app.route.get(), Route::Requests(cur) if cur == t);

    view! {
        <div class="portal-shell">
            <header class="portal-header">
                <div class="flex">
                    <span class="brand-badge">{dom::icon(IconKind::Brand, 18)}</span>
                    <div>
                        <div class="brand-title">"MONARR REQUESTS"</div>
                        <div class="field-hint">{move || crate::api::fmt_pre("Signed in as ", &(app.auth.get().username))}</div>
                    </div>
                </div>
                <div class="segmented desktop-only">
                    <button
                        class=move || if is_tab(RequestsTab::Discover) { "seg-btn active" } else { "seg-btn" }
                        type="button"
                        on:click=move |_| app.navigate(Route::Requests(RequestsTab::Discover))
                    >"Discover"</button>
                    <button
                        class=move || if is_tab(RequestsTab::Requests) { "seg-btn active" } else { "seg-btn" }
                        type="button"
                        on:click=move |_| app.navigate(Route::Requests(RequestsTab::Requests))
                    >"My Requests"</button>
                    <button
                        class=move || if is_tab(RequestsTab::Issues) { "seg-btn active" } else { "seg-btn" }
                        type="button"
                        on:click=move |_| app.navigate(Route::Requests(RequestsTab::Issues))
                    >"Issues"</button>
                </div>
                <div class="flex">
                    <button class="btn sm ghost" type="button" on:click=move |_| app.toggle_theme()>
                        {dom::icon(IconKind::Theme, 15)}
                    </button>
                    <button
                        class="btn sm"
                        type="button"
                        on:click=move |_| {
                            clear_token();
                            stop_events_ws(app);
                            globe_disconnect();
                            spawn_local(async { let _ = api_post("/api/v1/auth/logout", json!({})).await; });
                            app.auth.update(|a| a.unlocked = false);
                        }
                    >"Sign Out"</button>
                </div>
            </header>

            <main class="portal-main">
                {children}
            </main>

            <nav class="portal-bottom-nav" aria-label="Requests Portal Navigation">
                <button
                    class=move || if is_tab(RequestsTab::Discover) { "portal-bottom-btn active" } else { "portal-bottom-btn" }
                    type="button"
                    on:click=move |_| app.navigate(Route::Requests(RequestsTab::Discover))
                >
                    {dom::icon(IconKind::Requests, 18)}
                    <span>"Discover"</span>
                </button>
                <button
                    class=move || if is_tab(RequestsTab::Requests) { "portal-bottom-btn active" } else { "portal-bottom-btn" }
                    type="button"
                    on:click=move |_| app.navigate(Route::Requests(RequestsTab::Requests))
                >
                    {dom::icon(IconKind::Schedule, 18)}
                    <span>"Requests"</span>
                </button>
                <button
                    class=move || if is_tab(RequestsTab::Issues) { "portal-bottom-btn active" } else { "portal-bottom-btn" }
                    type="button"
                    on:click=move |_| app.navigate(Route::Requests(RequestsTab::Issues))
                >
                    {dom::icon(IconKind::Help, 18)}
                    <span>"Issues"</span>
                </button>
            </nav>

            {toast_stack()}
        </div>
    }
    .into_any()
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
    fetch_qbit_instances(app);
    spawn_local(async move {
        let mut errs: Vec<(&'static str, String)> = Vec::new();
        match api_get("/api/v1/status").await {
            Ok(v) => {
                let _ = app.status.try_set(v);
            }
            Err(e) => errs.push(("status", e.to_string())),
        }
        match api_get("/api/v1/modules").await {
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
        match api_get("/api/v1/transfers").await {
            Ok(v) => {
                let mut dl = 0u64;
                let mut ul = 0u64;
                for t in arr_field(&v, &["transfers", "items"]) {
                    dl = dl.saturating_add(
                        i_field(t, &["download_rate_bps", "dl_speed_bps", "download_rate"]).max(0)
                            as u64,
                    );
                    ul = ul.saturating_add(
                        i_field(t, &["upload_rate_bps", "ul_speed_bps", "upload_rate"]).max(0)
                            as u64,
                    );
                }
                let _ = app.dl_rate_bps.try_set(dl);
                let _ = app.ul_rate_bps.try_set(ul);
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
    use super::format_shell_sync_errors;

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
}
