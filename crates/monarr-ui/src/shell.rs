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
use serde_json::json;
use wasm_bindgen_futures::spawn_local;

#[component]
pub fn AdminShell(children: Children) -> impl IntoView {
    let app = expect_context::<AppState>();

    let dl_lim_kib = RwSignal::new("0".to_string());
    let ul_lim_kib = RwSignal::new("0".to_string());
    let alt_speed = RwSignal::new(false);
    let lim_busy = RwSignal::new(false);

    Effect::new(move |_| {
        if app.speed_popover_open.get() {
            spawn_local(async move {
                if let Ok(v) = api_get("/api/v1/transfers/limits").await {
                    let dl = i_field(&v, &["download_limit_bps"]).max(0) / 1024;
                    let ul = i_field(&v, &["upload_limit_bps"]).max(0) / 1024;
                    dl_lim_kib.set(dl.to_string());
                    ul_lim_kib.set(ul.to_string());
                    alt_speed.set(b_field(&v, &["alt_speed_enabled"]));
                }
            });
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
                            "{running} running / {compiled} compiled ({unhealthy} unhealthy)"
                        );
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
                                title="Global speed & Alt-Speed limits (click to configure)"
                                on:click=move |_| {
                                    app.modules_popover_open.set(false);
                                    app.speed_popover_open.update(|v| *v = !*v);
                                }
                            >
                                <span style="color:var(--accent-fg);">{format!("↓ {}", fmt_speed(dl))}</span>
                                <span style="color:var(--warn-fg);">{format!("↑ {}", fmt_speed(ul))}</span>
                                {move || alt_speed.get().then(|| view! { <span class="badge warn">"ALT"</span> })}
                            </button>
                            <button
                                class=mod_btn_cls
                                type="button"
                                on:click=move |_| {
                                    app.speed_popover_open.set(false);
                                    app.modules_popover_open.update(|v| *v = !*v);
                                }
                                title=mod_btn_title
                            >
                                {format!("{running}/{compiled} mod")}
                            </button>
                        }
                    }}
                    <button
                        class=move || if app.incognito.get() { "btn sm warning" } else { "btn sm ghost" }
                        type="button"
                        title="Incognito Privacy Mask (Shift+I)"
                        on:click=move |_| app.toggle_incognito()
                    >
                        {move || if app.incognito.get() {
                            view! { <Icon kind=IconKind::EyeOff size=15 /> }.into_any()
                        } else {
                            view! { <Icon kind=IconKind::Eye size=15 /> }.into_any()
                        }}
                    </button>
                    <button
                        class="btn sm ghost desktop-only"
                        type="button"
                        title="Toggle Comfortable / Compact Density"
                        on:click=move |_| app.toggle_density()
                    >
                        <Icon kind=IconKind::Sliders size=15 />
                    </button>
                    <button
                        class="btn sm ghost"
                        type="button"
                        title="Toggle Dark / Light Theme"
                        on:click=move |_| app.toggle_theme()
                    >
                        <Icon kind=IconKind::Theme size=15 />
                    </button>
                    <button
                        class="btn sm ghost desktop-only"
                        type="button"
                        title="Help & AI Assistant"
                        on:click=move |_| {
                            let topic = app.route.get_untracked().title().to_string();
                            app.help_ctx.set(Some(HelpContext {
                                topic,
                                summary: "Ask Monarr's built-in assistant to diagnose warnings, inspect logs, or propose fixes.".to_string(),
                            }));
                        }
                    >
                        <Icon kind=IconKind::Help size=15 />
                    </button>
                    <button
                        class="btn sm"
                        type="button"
                        title="Refresh current view"
                        on:click=move |_| app.trigger_refresh()
                    >
                        <Icon kind=IconKind::Refresh size=14 />
                    </button>
                </div>
            </header>

            <Show when=move || app.speed_popover_open.get()>
                <div class="popover-card" role="dialog" aria-label="Global Speed and Alt-Speed Limits">
                    <div class="row">
                        <strong>"Global Speed & Alt-Speed"</strong>
                        <button class="btn xs" type="button" on:click=move |_| app.speed_popover_open.set(false)>"Close"</button>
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
                                        Ok(_) => {
                                            alt_speed.set(next);
                                            app.toast("ok", if next { "Alt-Speed enabled" } else { "Alt-Speed disabled" });
                                        }
                                        Err(e) => app.toast("danger", format!("Alt-Speed toggle failed: {e}")),
                                    }
                                });
                            }
                        >
                            {move || if alt_speed.get() { "Alt-Speed: ON" } else { "Alt-Speed: OFF" }}
                        </button>
                    </div>
                    <div class="two-col">
                        <div class="field">
                            <label class="field-label">"DL Cap (KiB/s)"</label>
                            <input type="number" min="0" class="input-sm mono" prop:value=move || dl_lim_kib.get() on:input=move |ev| dl_lim_kib.set(event_target_value(&ev)) />
                        </div>
                        <div class="field">
                            <label class="field-label">"UL Cap (KiB/s)"</label>
                            <input type="number" min="0" class="input-sm mono" prop:value=move || ul_lim_kib.get() on:input=move |ev| ul_lim_kib.set(event_target_value(&ev)) />
                        </div>
                    </div>
                    <div class="row">
                        <span class="field-hint">"0 = Unlimited"</span>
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
                                        Ok(_) => {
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
            </Show>

            <Show when=move || app.modules_popover_open.get()>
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
