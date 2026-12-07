use crate::api::{api_get, api_post, arr_field, b_field, clear_token, fmt_speed, i_field, s_field};
use crate::components::cmd_palette::CmdPalette;
use crate::components::icons::{Icon, IconKind};
use crate::components::modals::GlobalModals;
use crate::components::overlays::{DangerConfirmModal, ToastStack, TvNagBanner};
use crate::components::primitives::StatusBadge;
use crate::state::{
    parse_module_status, AppState, HelpContext, LibraryTab, ModuleStatus, OpsTab, PipelineTab,
    RequestsTab, Route, SettingsTab,
};
use leptos::prelude::*;
use serde_json::{json, Value};
use wasm_bindgen_futures::spawn_local;

fn backend_display_name(kind: &str) -> &str {
    match kind.trim() {
        "qbittorrent" => "qBittorrent",
        "native_bt" => "Monarr BT",
        "transmission" => "Transmission",
        "usenet" => "Usenet",
        other if !other.is_empty() => other,
        _ => "Unknown",
    }
}

fn backend_short_badge(kind: &str) -> &str {
    match kind.trim() {
        "qbittorrent" => "qBit",
        "native_bt" => "mBT",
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
        Ok(kib) => format!("{:.2} MiB/s", kib as f64 / 1024.0),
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
            format!("{domain} → {}", backend_display_name(b))
        })
        .collect();
    let short_pairs: Vec<String> = routes
        .iter()
        .take(3)
        .map(|(domain, backend)| {
            let b = backend.as_str().unwrap_or("");
            format!(
                "{} → {}",
                format_tracker_pin_label(domain),
                backend_display_name(b)
            )
        })
        .collect();
    let extra = if routes.len() > 3 {
        format!(" (+{} more)", routes.len() - 3)
    } else {
        String::new()
    };
    (
        format!("Tracker pins active: {}{extra}", short_pairs.join(", ")),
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

fn spawn_routing_and_limits_refresh(
    routing_info: RwSignal<Value>,
    dl_lim_kib: RwSignal<String>,
    ul_lim_kib: RwSignal<String>,
    alt_speed: RwSignal<bool>,
) {
    spawn_local(async move {
        if let Ok(r) = api_get("/api/v1/transfers/routing").await {
            routing_info.set(r);
        }
        if let Ok(v) = api_get("/api/v1/transfers/limits").await {
            apply_limits_value(&v, dl_lim_kib, ul_lim_kib, alt_speed);
        }
    });
}

#[component]
pub fn AdminShell(children: Children) -> impl IntoView {
    let app = expect_context::<AppState>();

    let dl_lim_kib = RwSignal::new("0".to_string());
    let ul_lim_kib = RwSignal::new("0".to_string());
    let alt_speed = RwSignal::new(false);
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
        spawn_routing_and_limits_refresh(routing_info, dl_lim_kib, ul_lim_kib, alt_speed);
    });

    Effect::new(move |_| {
        if app.speed_popover_open.get() {
            spawn_routing_and_limits_refresh(routing_info, dl_lim_kib, ul_lim_kib, alt_speed);
        }
    });

    let is_active = move |r: &Route| -> bool {
        let cur = app.route.get();
        matches!(
            (r, &cur),
            (Route::Overview, Route::Overview)
                | (Route::Library(_), Route::Library(_))
                | (Route::Schedule, Route::Schedule)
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
                            <Icon kind=IconKind::Brand size=18 />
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
                            view! { <Icon kind=IconKind::ChevronRight size=15 /> }.into_any()
                        } else {
                            view! { <Icon kind=IconKind::ChevronLeft size=15 /> }.into_any()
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
                            <span class="rail-item-main"><Icon kind=IconKind::Overview size=16 /><span class="rail-label">"Overview"</span></span>
                        </button>
                        <button
                            class=move || if is_active(&Route::Library(LibraryTab::Tv)) { "rail-item active" } else { "rail-item" }
                            type="button"
                            on:click=move |_| app.navigate(Route::Library(LibraryTab::Tv))
                        >
                            <span class="rail-item-main"><Icon kind=IconKind::Library size=16 /><span class="rail-label">"Library"</span></span>
                        </button>
                        <button
                            class=move || if is_active(&Route::Schedule) { "rail-item active" } else { "rail-item" }
                            type="button"
                            on:click=move |_| app.navigate(Route::Schedule)
                        >
                            <span class="rail-item-main"><Icon kind=IconKind::Schedule size=16 /><span class="rail-label">"Schedule"</span></span>
                        </button>
                        <button
                            class=move || if is_active(&Route::Requests(RequestsTab::Discover)) { "rail-item active" } else { "rail-item" }
                            type="button"
                            on:click=move |_| app.navigate(Route::Requests(RequestsTab::Discover))
                        >
                            <span class="rail-item-main"><Icon kind=IconKind::Requests size=16 /><span class="rail-label">"Requests"</span></span>
                        </button>
                    </div>

                    <div class="rail-group">
                        <div class="rail-group-label">"Move & Protect"</div>
                        <button
                            class=move || if is_active(&Route::Pipeline(PipelineTab::Transfers)) { "rail-item active" } else { "rail-item" }
                            type="button"
                            on:click=move |_| app.navigate(Route::Pipeline(PipelineTab::Transfers))
                        >
                            <span class="rail-item-main"><Icon kind=IconKind::Pipeline size=16 /><span class="rail-label">"Pipeline"</span></span>
                        </button>
                        <button
                            class=move || if is_active(&Route::Globe) { "rail-item active" } else { "rail-item" }
                            type="button"
                            on:click=move |_| app.navigate(Route::Globe)
                        >
                            <span class="rail-item-main"><Icon kind=IconKind::Globe size=16 /><span class="rail-label">"Swarm Globe"</span></span>
                        </button>
                        <button
                            class=move || if is_active(&Route::Ops(OpsTab::Guardian)) { "rail-item active" } else { "rail-item" }
                            type="button"
                            on:click=move |_| app.navigate(Route::Ops(OpsTab::Guardian))
                        >
                            <span class="rail-item-main"><Icon kind=IconKind::Ops size=16 /><span class="rail-label">"Operations"</span></span>
                        </button>
                    </div>

                    <div class="rail-group">
                        <div class="rail-group-label">"Configure"</div>
                        <button
                            class=move || if is_active(&Route::Settings(SettingsTab::Indexers)) { "rail-item active" } else { "rail-item" }
                            type="button"
                            on:click=move |_| app.navigate(Route::Settings(SettingsTab::Indexers))
                        >
                            <span class="rail-item-main"><Icon kind=IconKind::Settings size=16 /><span class="rail-label">"Settings"</span></span>
                        </button>
                    </div>
                </nav>

                <div class="rail-footer">
                    <div class="ws-status">
                        <div class="flex" style="min-width:0;">
                            <span class=move || match app.ws_state.get().as_str() {
                                "live" => "ws-dot live",
                                "error" => "ws-dot err",
                                _ => "ws-dot warn",
                            }></span>
                            <span class="rail-footer-text trunc">{move || format!("WS {}", app.ws_state.get())}</span>
                        </div>
                        <button
                            class="btn xs ghost rail-footer-text"
                            type="button"
                            title="Lock session"
                            on:click=move |_| {
                                clear_token();
                                spawn_local(async { let _ = api_post("/api/v1/auth/logout", json!({})).await; });
                                app.auth.update(|a| a.unlocked = false);
                            }
                        >
                            <Icon kind=IconKind::Lock size=13 />
                        </button>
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
                        <Icon kind=IconKind::Menu size=18 />
                    </button>
                    <button
                        class="cmd-trigger"
                        type="button"
                        on:click=move |_| app.cmd_open.set(true)
                        title="Command Palette (⌘K)"
                    >
                        <span class="flex">
                            <Icon kind=IconKind::Search size=14 />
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
                        let mod_btn_title = format!(
                            "Runtime Modules: {running} running / {compiled} compiled ({unhealthy} unhealthy)"
                        );
                        let routing_val = routing_info.get();
                        let default_be = s_field(&routing_val, &["default_backend"]).to_string();
                        let speed_title = if default_be.is_empty() {
                            "BT Client & Speed Control — click to switch default client or adjust speed limits".to_string()
                        } else {
                            format!(
                                "BT Client & Speed Control · Default: {} — click to switch default client or adjust limits",
                                backend_display_name(&default_be)
                            )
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
                                <span style="color:var(--accent-fg);">{format!("↓ {}", fmt_speed(dl))}</span>
                                <span style="color:var(--warn-fg);">{format!("↑ {}", fmt_speed(ul))}</span>
                                {move || alt_speed.get().then(|| view! { <span class="badge warn">"ALT"</span> })}
                            </button>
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
                                {format!("Modules ({running}/{compiled})")}
                            </button>
                        }
                    }}
                    <Show when=move || app.incognito.get()>
                        <button
                            class="btn sm warning privacy-pill"
                            type="button"
                            aria-pressed="true"
                            title="Privacy Mask ON — media titles, trackers, file paths & peer IPs are blurred for screenshots (hover 0.2s to peek). Click or press Shift+I to disable."
                            on:click=move |_| app.toggle_incognito()
                        >
                            <Icon kind=IconKind::EyeOff size=14 />
                            <span>"Privacy ON"</span>
                        </button>
                    </Show>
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
                        <Icon kind=IconKind::Sliders size=14 />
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
                        <Icon kind=IconKind::Help size=14 />
                        <span>"Help"</span>
                    </button>
                    <button
                        class="btn sm"
                        type="button"
                        title="Refresh current view"
                        aria-label="Refresh"
                        on:click=move |_| app.trigger_refresh()
                    >
                        <Icon kind=IconKind::Refresh size=14 />
                        <span class="desktop-only">"Refresh"</span>
                    </button>
                </div>
            </header>

            <Show when=move || app.display_popover_open.get()>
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
                        <div class="stack" style="gap:2px;">
                            <span class="field-label flex" style="gap:5px;"><Icon kind=IconKind::Eye size=13 />"Privacy Mask"</span>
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
            </Show>

            <Show when=move || app.speed_popover_open.get()>
                <div class="popover-backdrop" on:click=move |_| app.speed_popover_open.set(false)></div>
                <div class="popover-card speed-popover" role="dialog" aria-label="BT Client and Speed Control">
                    <div class="row">
                        <div class="stack" style="gap:2px;">
                            <strong>"BT Client & Speed Control"</strong>
                            <span class="field-hint">"Default torrent routing & global bandwidth limits"</span>
                        </div>
                        <button class="btn xs" type="button" on:click=move |_| app.speed_popover_open.set(false)>"Close"</button>
                    </div>

                    <div class="speed-section">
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
                                                    format!("Client unreachable: {err}")
                                                };
                                                Some(("danger", "offline".to_string(), tip))
                                            } else if !ver.is_empty() && ver != "unknown" {
                                                Some(("ok", ver.to_string(), format!("{label} {ver}")))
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
                                                                app.toast("ok", format!("Default BT client set to {next_label}"));
                                                                app.trigger_refresh();
                                                            }
                                                            Err(e) => {
                                                                route_busy.set(false);
                                                                app.toast("danger", format!("Default client switch failed: {e}"));
                                                            }
                                                        }
                                                    });
                                                }
                                            >
                                                <span>{label}</span>
                                                {ver_badge.map(|(tone, txt, tip)| {
                                                    let cls = format!("badge {tone} mono");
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
                        <div class="row">
                            <span class="field-label">
                                {move || {
                                    let r = routing_info.get();
                                    let def = s_field(&r, &["default_backend"]);
                                    if def.is_empty() {
                                        "Speed Limits".to_string()
                                    } else {
                                        format!("Speed Limits · Default: {}", backend_display_name(def))
                                    }
                                }}
                            </span>
                            <div class="speed-live-readout">
                                {move || {
                                    let (_, _, _, dl, ul, _) = status_summary();
                                    view! {
                                        <span style="color:var(--accent-fg);">{format!("↓ {}", fmt_speed(dl))}</span>
                                        <span style="color:var(--warn-fg);">{format!("↑ {}", fmt_speed(ul))}</span>
                                    }
                                }}
                            </div>
                        </div>

                        <div class="row">
                            <span class="field-hint">"Alt-Speed Mode"</span>
                            <button
                                class=move || if alt_speed.get() { "btn sm warning" } else { "btn sm" }
                                type="button"
                                disabled=move || lim_busy.get()
                                on:click=move |_| {
                                    let next = !alt_speed.get_untracked();
                                    lim_busy.set(true);
                                    spawn_local(async move {
                                        let res = api_post("/api/v1/transfers/limits", json!({ "alt_speed_enabled": next })).await;
                                        lim_busy.set(false);
                                        match res {
                                            Ok(v) => {
                                                apply_limits_value(&v, dl_lim_kib, ul_lim_kib, alt_speed);
                                                let effective_alt = if v.get("alt_speed_enabled").is_some() {
                                                    b_field(&v, &["alt_speed_enabled"])
                                                } else {
                                                    alt_speed.set(next);
                                                    next
                                                };
                                                app.toast("ok", if effective_alt { "Alt-Speed enabled" } else { "Alt-Speed disabled" });
                                            }
                                            Err(e) => app.toast("danger", format!("Alt-Speed toggle failed: {e}")),
                                        }
                                    });
                                }
                            >
                                {move || if alt_speed.get() { "Alt-Speed: ON" } else { "Alt-Speed: OFF" }}
                            </button>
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
                                    let alt = alt_speed.get_untracked();
                                    lim_busy.set(true);
                                    spawn_local(async move {
                                        let res = api_post(
                                            "/api/v1/transfers/limits",
                                            json!({ "download_limit_bps": dl, "upload_limit_bps": ul, "alt_speed_enabled": alt }),
                                        ).await;
                                        lim_busy.set(false);
                                        match res {
                                            Ok(v) => {
                                                apply_limits_value(&v, dl_lim_kib, ul_lim_kib, alt_speed);
                                                app.toast("ok", "Global speed limits saved");
                                                app.trigger_refresh();
                                            }
                                            Err(e) => app.toast("danger", format!("Save limits failed: {e}")),
                                        }
                                    });
                                }
                            >"Apply Limits"</button>
                        </div>
                    </div>
                </div>
            </Show>

            <Show when=move || app.modules_popover_open.get()>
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
                                        format!("{id}: {}", st.label())
                                    } else {
                                        format!("{id}: {} — {err}", st.label())
                                    };
                                    view! {
                                        <span title=tip>
                                            <StatusBadge tone=st.badge_tone() label=format!("{id} · {}", st.label()) />
                                        </span>
                                    }
                                }).collect_view()}
                            </div>
                            {(!uncompiled_mods.is_empty()).then(|| {
                                let cnt = uncompiled_mods.len();
                                view! {
                                    <details class="debug-raw">
                                        <summary>{format!("Not compiled in this build ({cnt})")}</summary>
                                        <div class="flex wrap" style="margin-top:8px;">
                                            {uncompiled_mods.into_iter().map(|m| {
                                                let id = s_field(&m, &["id", "name"]).to_string();
                                                let desc = s_field(&m, &["description"]).to_string();
                                                let tip = if desc.is_empty() {
                                                    format!("{id}: Not Compiled")
                                                } else {
                                                    format!("{id}: Not Compiled — {desc}")
                                                };
                                                view! { <span class="badge" title=tip>{format!("{id} · Not Compiled")}</span> }
                                            }).collect_view()}
                                        </div>
                                    </details>
                                }
                            })}
                        }
                    }}
                </div>
            </Show>

            <main class="app-main">
                <TvNagBanner />
                {children()}
            </main>

            <CmdPalette />
            <GlobalModals />
            <DangerConfirmModal />
            <ToastStack />
        </div>
    }
}

#[component]
pub fn PortalShell(children: Children) -> impl IntoView {
    let app = expect_context::<AppState>();

    let is_tab = move |t: RequestsTab| matches!(app.route.get(), Route::Requests(cur) if cur == t);

    view! {
        <div class="portal-shell">
            <header class="portal-header">
                <div class="flex">
                    <span class="brand-badge"><Icon kind=IconKind::Brand size=18 /></span>
                    <div>
                        <div class="brand-title">"MONARR REQUESTS"</div>
                        <div class="field-hint">{move || format!("Signed in as {}", app.auth.get().username)}</div>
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
                        <Icon kind=IconKind::Theme size=15 />
                    </button>
                    <button
                        class="btn sm"
                        type="button"
                        on:click=move |_| {
                            clear_token();
                            spawn_local(async { let _ = api_post("/api/v1/auth/logout", json!({})).await; });
                            app.auth.update(|a| a.unlocked = false);
                        }
                    >"Sign Out"</button>
                </div>
            </header>

            <main class="portal-main">
                {children()}
            </main>

            <nav class="portal-bottom-nav" aria-label="Requests Portal Navigation">
                <button
                    class=move || if is_tab(RequestsTab::Discover) { "portal-bottom-btn active" } else { "portal-bottom-btn" }
                    type="button"
                    on:click=move |_| app.navigate(Route::Requests(RequestsTab::Discover))
                >
                    <Icon kind=IconKind::Requests size=18 />
                    <span>"Discover"</span>
                </button>
                <button
                    class=move || if is_tab(RequestsTab::Requests) { "portal-bottom-btn active" } else { "portal-bottom-btn" }
                    type="button"
                    on:click=move |_| app.navigate(Route::Requests(RequestsTab::Requests))
                >
                    <Icon kind=IconKind::Schedule size=18 />
                    <span>"Requests"</span>
                </button>
                <button
                    class=move || if is_tab(RequestsTab::Issues) { "portal-bottom-btn active" } else { "portal-bottom-btn" }
                    type="button"
                    on:click=move |_| app.navigate(Route::Requests(RequestsTab::Issues))
                >
                    <Icon kind=IconKind::Help size=18 />
                    <span>"Issues"</span>
                </button>
            </nav>

            <ToastStack />
        </div>
    }
}

pub fn hydrate_shell(app: AppState) {
    spawn_local(async move {
        if let Ok(v) = api_get("/api/v1/status").await {
            app.status.set(v);
        }
        if let Ok(v) = api_get("/api/v1/modules").await {
            app.modules.set(arr_field(&v, &["modules"]).to_vec());
        }
        if let Ok(v) = api_get("/api/v1/events/recent").await {
            let list = if let Some(a) = v.as_array() {
                a.clone()
            } else {
                arr_field(&v, &["events"]).to_vec()
            };
            app.events.set(list);
        }
        if let Ok(v) = api_get("/api/v1/tv-alerts").await {
            app.tv_alerts
                .set(arr_field(&v, &["alerts", "items"]).to_vec());
        }
        if let Ok(v) = api_get("/api/v1/transfers").await {
            let mut dl = 0u64;
            let mut ul = 0u64;
            for t in arr_field(&v, &["transfers", "items"]) {
                dl = dl.saturating_add(
                    i_field(t, &["download_rate_bps", "dl_speed_bps", "download_rate"]).max(0)
                        as u64,
                );
                ul = ul.saturating_add(
                    i_field(t, &["upload_rate_bps", "ul_speed_bps", "upload_rate"]).max(0) as u64,
                );
            }
            app.dl_rate_bps.set(dl);
            app.ul_rate_bps.set(ul);
        }
    });
}
