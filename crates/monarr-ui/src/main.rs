mod api;
mod components;
mod json_lite;
#[cfg(any(test, target_arch = "wasm32"))]
mod player;
mod shell;
mod state;
mod views;

use api::{
    api_get, b_field, fetch_qbit_instances, globe_disconnect, i_field, register_leave_globe,
    s_field, start_events_ws, stop_events_ws, window,
};
use components::auth_gate::{auth_gate, take_invite_from_url, with_invite_notice};
use leptos::prelude::*;
use state::{
    resolve_route_and_canonicalize, AppState, AuthSession, LibraryTab, LiveTvSubTab, OpsTab,
    PipelineTab, RequestsTab, Route, SettingsTab,
};
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

// Operations (`monarr_admin.wasm`) and Settings (`monarr_settings.wasm`) load
// independently on demand so `/settings` never pulls the admin/library bundle.
#[derive(Clone, Copy)]
pub(crate) struct AdminViews {
    loader: &'static str,
    label: &'static str,
    ready: RwSignal<Option<bool>>,
    loading: RwSignal<bool>,
}

impl AdminViews {
    fn new(loader: &'static str, label: &'static str) -> Self {
        Self {
            loader,
            label,
            ready: RwSignal::new(None),
            loading: RwSignal::new(false),
        }
    }

    pub(crate) fn pending(self) -> Option<AnyView> {
        let Self {
            loader,
            label,
            ready: mod_ready,
            loading: mod_loading,
        } = self;
        let status = mod_ready.get();
        if status == Some(false) {
            return Some(view! {
                <div class="card stack" role="alert">
                    <p>{format!("Couldn’t load the {label}. Refresh to get the latest version.")}</p>
                    <button class="btn" on:click=move |_| { let _ = window().location().reload(); }>"Refresh"</button>
                </div>
            }.into_any());
        }
        if status.is_none() {
            if let Ok(load) = js_sys::Reflect::get(&window(), &loader.into())
                .and_then(|v| v.dyn_into::<js_sys::Function>())
            {
                if !mod_loading.get_untracked() {
                    mod_loading.set(true);
                    spawn_local(async move {
                        let ok = match load.call0(&JsValue::UNDEFINED) {
                            Ok(promise) => wasm_bindgen_futures::JsFuture::from(
                                js_sys::Promise::resolve(&promise),
                            )
                            .await
                            .is_ok(),
                            Err(_) => false,
                        };
                        let _ = mod_ready.try_set(Some(ok));
                    });
                }
                return Some(view! { <p role="status">"Loading workspace…"</p> }.into_any());
            }
        }
        None
    }
}

#[component]
fn App() -> impl IntoView {
    // Remove invitation credentials before routing or making the session check.
    let pending_invite = RwSignal::new(take_invite_from_url());
    let initial = resolve_route_and_canonicalize();
    let app = AppState::new(initial);
    provide_context(app);

    // Expose window.leaveGlobe for globe.js exit button / Escape key
    register_leave_globe(move || {
        let back = app.prev_non_globe_route.get_untracked();
        app.navigate(back);
    });

    // Globe shares the shell queue, including its session and dismissal rules.
    let notify = Closure::<dyn FnMut(String, String)>::new(move |kind: String, message: String| {
        if matches!(app.route.get_untracked(), Route::Globe) && app.auth.get_untracked().is_admin {
            app.for_session().toast(&kind, message);
        }
    });
    let _ = js_sys::Reflect::set(
        &window(),
        &JsValue::from_str("monarrGlobeNotice"),
        notify.as_ref(),
    );
    notify.forget();

    // Keep tabs and history recognizable without including a title, account or file.
    Effect::new(move |_| {
        let auth = app.auth.get();
        let screen = if !auth.unlocked {
            "Sign in"
        } else if auth.is_admin {
            app.route.get().title()
        } else {
            match app.route.get() {
                Route::Requests(RequestsTab::Requests)
                    if auth.role.eq_ignore_ascii_case("manager") =>
                {
                    "All requests"
                }
                Route::Requests(RequestsTab::Requests) => "My requests",
                Route::Requests(RequestsTab::Issues) => "Issues",
                _ => "Discover",
            }
        };
        api::document().set_title(&format!("{screen} · Monarr"));
    });

    // Browser back / forward (popstate)
    {
        let read_invite = move || {
            let Some(code) = take_invite_from_url() else {
                return false;
            };
            pending_invite.set(Some(code));
            true
        };
        let on_pop = Closure::<dyn FnMut()>::new(move || {
            let received = read_invite();
            let route = resolve_route_and_canonicalize();
            if received && route == app.route.get_untracked() {
                return;
            }
            app.remember_home();
            app.route.set(route);
        });
        let _ =
            window().add_event_listener_with_callback("popstate", on_pop.as_ref().unchecked_ref());
        on_pop.forget();

        // A fragment-only invitation may open on the current page without a reload.
        let on_hash = Closure::<dyn FnMut()>::new(move || {
            read_invite();
        });
        let _ = window()
            .add_event_listener_with_callback("hashchange", on_hash.as_ref().unchecked_ref());
        on_hash.forget();
    }

    // Global Keyboard Shortcuts (Cmd/Ctrl+K, Shift+I, ?, Escape, g <chord>)
    {
        let chord_until = RwSignal::new(0.0);
        let on_key =
            Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new(move |ev: web_sys::KeyboardEvent| {
                let key = ev.key();
                let now = ev.time_stamp();
                let armed = now < chord_until.get_untracked();
                chord_until.set(0.0);
                if ev.default_prevented() || ev.is_composing() {
                    return;
                }
                let auth = app.auth.get_untracked();
                let is_unlocked_admin = auth.unlocked && auth.is_admin;
                if (ev.meta_key() || ev.ctrl_key()) && key.eq_ignore_ascii_case("k") {
                    if is_unlocked_admin {
                        ev.prevent_default();
                        app.cmd_open.update(|v| *v = !*v);
                    }
                    return;
                }
                // shell.js handles the top layer first. Escape here is for
                // inline controls, e.g. an armed indexer removal.
                if key == "Escape" && !ev.repeat() {
                    app.escape_tick.update(|n| *n += 1);
                    return;
                }

                if let Some(target) = ev
                    .target()
                    .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
                {
                    let tag = target.tag_name().to_ascii_uppercase();
                    if matches!(tag.as_str(), "INPUT" | "TEXTAREA" | "SELECT") {
                        return;
                    }
                }

                if !is_unlocked_admin {
                    return;
                }
                if ev.shift_key()
                    && !ev.ctrl_key()
                    && !ev.meta_key()
                    && !ev.alt_key()
                    && key.eq_ignore_ascii_case("i")
                {
                    ev.prevent_default();
                    app.toggle_incognito();
                    return;
                }
                if key == "?" {
                    ev.prevent_default();
                    app.shortcuts_open.update(|v| *v = !*v);
                    return;
                }
                if armed {
                    match key.to_ascii_lowercase().as_str() {
                        "o" => app.navigate(Route::Overview),
                        "l" => app.navigate(Route::Library(LibraryTab::All)),
                        "c" => app.navigate(Route::Library(LibraryTab::Schedule)),
                        "r" => app.navigate(Route::Requests(RequestsTab::Discover)),
                        "p" => app.navigate(Route::Pipeline(PipelineTab::Transfers)),
                        "g" => app.navigate(Route::Globe),
                        "x" => app.navigate(Route::Ops(OpsTab::Guardian)),
                        "v" if app.is_module_compiled("live-tv") => {
                            app.navigate(Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Dashboard)))
                        }
                        "s" => app.navigate(Route::Settings(SettingsTab::Setup)),
                        "t" => app.navigate(Route::Settings(SettingsTab::Transition)),
                        _ => {}
                    }
                } else if key.eq_ignore_ascii_case("g") && !ev.meta_key() && !ev.ctrl_key() {
                    chord_until.set(now + 1000.0);
                }
            });
        if let Some(doc) = window().document() {
            let _ =
                doc.add_event_listener_with_callback("keydown", on_key.as_ref().unchecked_ref());
        }
        on_key.forget();
    }

    // Admin-shell hydration (status, modules, transfers, event stream) hits
    // admin-only endpoints; the requester portal loads its own data.
    let start_runtime = move || {
        let app = app.for_session();
        if !app.auth.get_untracked().unlocked || !app.auth.get_untracked().is_admin {
            return;
        }
        shell::hydrate_shell(app);
        start_events_ws(app, move |ev_val| {
            let kind = s_field(&ev_val, &["type", "event_type", "kind"]);
            if kind == "live_tv_telemetry_tick" {
                app.livetv_telemetry.set(ev_val);
                return;
            }
            if kind == "transfer_delta" {
                if let Some(ss) = ev_val.get("server_state") {
                    if !ss.is_null() {
                        let dl = i_field(ss, &["dl_info_speed"]).max(0) as u64;
                        let ul = i_field(ss, &["up_info_speed"]).max(0) as u64;
                        app.dl_rate_bps.set(dl);
                        app.ul_rate_bps.set(ul);
                        if ss.get("use_alt_speed_limits").is_some() {
                            app.qbit_alt_speed
                                .set(b_field(ss, &["use_alt_speed_limits"]));
                        }
                        if let Some(paused) = api::parse_session_paused(ss) {
                            app.qbit_session_paused.set(paused);
                        }
                    }
                }
                app.last_transfer_delta.set(ev_val);
                app.transfer_delta_tick.update(|n| *n += 1);
                return;
            }
            if kind == "client_health_changed" {
                // A health change has no rows. Replaying the last delta here
                // would overwrite a newer transfer list with stale badges.
                fetch_qbit_instances(app);
            }
            if kind == "swarm_alert"
                || (kind == "notification_dispatched"
                    && s_field(&ev_val, &["tier"]).eq_ignore_ascii_case("urgent"))
            {
                app.trigger_refresh();
                let tier = s_field(&ev_val, &["tier"]);
                if kind == "notification_dispatched"
                    || tier.is_empty()
                    || tier.eq_ignore_ascii_case("urgent")
                {
                    let msg = s_field(&ev_val, &["summary", "title", "message"]);
                    let toast_msg = if msg.is_empty() {
                        "Mycelium urgent alert"
                    } else {
                        msg
                    };
                    app.toast("warn", toast_msg);
                }
            }
            if kind.starts_with("live_tv_") {
                app.livetv_event_tick.update(|n| *n += 1);
            }
            app.events.update(|list| {
                list.insert(0, ev_val);
                if list.len() > 200 {
                    list.truncate(200);
                }
            });
        });
    };

    Effect::new(move |_| {
        if !app.auth.get().unlocked {
            stop_events_ws(app);
            globe_disconnect();
        }
    });

    Effect::new(move |_| {
        spawn_local(async move {
            let mut auth = AuthSession {
                checked: true,
                auth_required: true,
                logout_pending: api::get_stored(components::auth_gate::LOGOUT_PENDING).is_some(),
                ..AuthSession::default()
            };
            if !auth.logout_pending {
                if let Ok(me) = api_get("/api/v1/auth/me").await {
                    auth = AuthSession::verified(&me);
                    if !auth.unlocked || auth.session_user {
                        api::clear_token();
                    }
                }
            }
            let unlocked = auth.unlocked;
            app.auth.set(auth);
            if unlocked {
                start_runtime();
            }
        });
    });

    // Cover direct links and browser history without pushing a second history entry.
    Effect::new(move |_| {
        let auth = app.auth.get();
        if auth.unlocked
            && !auth.is_admin
            && !matches!(
                app.route.get(),
                Route::Requests(
                    RequestsTab::Discover | RequestsTab::Requests | RequestsTab::Issues
                )
            )
        {
            let target = Route::Requests(RequestsTab::Discover);
            if let Ok(hist) = window().history() {
                let _ = hist.replace_state_with_url(&JsValue::NULL, "", Some(&target.to_path()));
            }
            app.route.set(target);
        }
    });

    // The release loader links the administrative and settings views into this
    // instance's function table independently on first use.
    let admin = AdminViews::new("monarrLoadAdmin", "administration tools");
    let settings = AdminViews::new("monarrLoadSettings", "settings workspace");
    provide_context(admin);
    let route_body = move || {
        let r = app.route.get();
        if matches!(r, Route::Pipeline(_) | Route::Library(_) | Route::Ops(_)) {
            if let Some(pending) = admin.pending() {
                return pending;
            }
        } else if matches!(r, Route::Settings(_)) {
            if let Some(pending) = settings.pending() {
                return pending;
            }
        }
        match r {
            Route::Overview => views::overview::overview_view(),
            Route::Library(t) => {
                let sig = Signal::derive(move || match app.route.get() {
                    Route::Library(cur) => cur,
                    _ => t,
                });
                views::library::library_view(sig)
            }
            Route::Requests(t) => {
                let sig = Signal::derive(move || match app.route.get() {
                    Route::Requests(cur) => cur,
                    _ => t,
                });
                views::requests::requests_view(sig)
            }
            Route::Pipeline(t) => {
                let sig = Signal::derive(move || match app.route.get() {
                    Route::Pipeline(cur) => cur,
                    _ => t,
                });
                view! { <views::pipeline::PipelineView tab=sig /> }.into_any()
            }
            Route::Globe => views::globe::globe_view(),
            Route::Ops(t) => {
                let sig = Signal::derive(move || match app.route.get() {
                    Route::Ops(cur) => cur,
                    _ => t,
                });
                view! { <views::ops::OpsView tab=sig /> }.into_any()
            }
            Route::Settings(t) => {
                let sig = Signal::derive(move || match app.route.get() {
                    Route::Settings(cur) => cur,
                    _ => t,
                });
                views::settings::settings_view(sig)
            }
        }
    };

    view! {
        {move || {
            let auth = app.auth.get();
            if !auth.checked {
                return view! {
                    <div class="auth-gate">
                        <div class="auth-card boot-splash-card">
                            <div class="brand-title">"MONARR"</div>
                            <div class="field-hint">"Verifying session..."</div>
                        </div>
                    </div>
                }.into_any();
            }
            if !auth.unlocked {
                return auth_gate(std::sync::Arc::new(start_runtime), pending_invite);
            }
            provide_context(app.for_session());
            if !auth.is_admin {
                let req_sig = Signal::derive(move || match app.route.get() {
                    Route::Requests(cur @ (RequestsTab::Requests | RequestsTab::Issues)) => cur,
                    _ => RequestsTab::Discover,
                });
                return shell::portal_shell(
                    with_invite_notice(pending_invite, &auth, views::requests::requests_view(req_sig)),
                );
            }
            shell::services::provide(app);
            shell::nav::Queue::provide(app);
            shell::admin_shell(with_invite_notice(
                pending_invite, &auth, components::dom::dyn_v(route_body),
            ))
        }}
    }
}

fn main() {
    #[cfg(target_arch = "wasm32")]
    player::install();
    #[cfg(debug_assertions)]
    console_error_panic_hook::set_once();
    let app_el = window()
        .document()
        .and_then(|d| d.get_element_by_id("app"))
        .and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok());
    if let Some(el) = app_el {
        let handle = mount_to(el, App);
        handle.forget();
    } else {
        mount_to_body(App);
    }
}
