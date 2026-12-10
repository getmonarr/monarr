mod api;
mod components;
mod json_lite;
mod shell;
mod state;
mod views;

use api::{
    api_get, b_field, fetch_qbit_instances, globe_disconnect, i_field, register_leave_globe,
    s_field, start_events_ws, stop_events_ws, window,
};
use components::auth_gate::auth_gate;
use leptos::prelude::*;
use state::{
    resolve_route_and_canonicalize, AppState, AuthSession, LibraryTab, LiveTvSubTab, OpsTab,
    PipelineTab, RequestsTab, Route, SettingsTab,
};
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

#[component]
fn App() -> impl IntoView {
    let initial = resolve_route_and_canonicalize();
    let app = AppState::new(initial);
    provide_context(app);

    // Expose window.leaveGlobe for globe.js exit button / Escape key
    register_leave_globe(move || {
        let back = app.prev_non_globe_route.get_untracked();
        app.navigate(back);
    });

    // Browser back / forward (popstate)
    {
        let on_pop = Closure::<dyn FnMut()>::new(move || {
            app.route.set(resolve_route_and_canonicalize());
        });
        let _ =
            window().add_event_listener_with_callback("popstate", on_pop.as_ref().unchecked_ref());
        on_pop.forget();
    }

    // Global Keyboard Shortcuts (Cmd/Ctrl+K, Shift+I, ?, Escape, g <chord>)
    {
        let chord_armed = RwSignal::new(false);
        let on_key =
            Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new(move |ev: web_sys::KeyboardEvent| {
                let key = ev.key();
                if (ev.meta_key() || ev.ctrl_key()) && key.eq_ignore_ascii_case("k") {
                    ev.prevent_default();
                    app.cmd_open.update(|v| *v = !*v);
                    return;
                }
                if key == "Escape" {
                    app.cmd_open.set(false);
                    app.shortcuts_open.set(false);
                    app.modules_popover_open.set(false);
                    app.speed_popover_open.set(false);
                    app.danger_confirm.set(None);
                    app.delete_target.set(None);
                    app.transfer_remove_target.set(None);
                    app.transfer_add_open.set(false);
                    app.torrent_create_open.set(false);
                    app.qbit_drawer_open.set(false);
                    app.qbit_cats_open.set(false);
                    app.isearch_target.set(None);
                    app.find_add_open.set(None);
                    app.help_ctx.set(None);
                    app.pr_merge_target.set(None);
                    app.detail_target.set(None);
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

                if ev.shift_key() && key.eq_ignore_ascii_case("i") {
                    ev.prevent_default();
                    app.toggle_incognito();
                    return;
                }
                if key == "?" {
                    ev.prevent_default();
                    app.shortcuts_open.update(|v| *v = !*v);
                    return;
                }

                if !app.auth.get_untracked().is_admin {
                    return;
                }
                if chord_armed.get_untracked() {
                    chord_armed.set(false);
                    match key.to_ascii_lowercase().as_str() {
                        "o" => app.navigate(Route::Overview),
                        "l" => app.navigate(Route::Library(LibraryTab::Tv)),
                        "c" => app.navigate(Route::Library(LibraryTab::Schedule)),
                        "r" => app.navigate(Route::Requests(RequestsTab::Discover)),
                        "p" => app.navigate(Route::Pipeline(PipelineTab::Transfers)),
                        "g" => app.navigate(Route::Globe),
                        "x" => app.navigate(Route::Ops(OpsTab::Guardian)),
                        "v" => app.navigate(Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Dashboard))),
                        "s" => app.navigate(Route::Settings(SettingsTab::Indexers)),
                        "t" => app.navigate(Route::Settings(SettingsTab::Transition)),
                        _ => {}
                    }
                } else if key.eq_ignore_ascii_case("g") && !ev.meta_key() && !ev.ctrl_key() {
                    chord_armed.set(true);
                    let ca = chord_armed;
                    let cb = Closure::once(move || ca.set(false));
                    let _ = window().set_timeout_with_callback_and_timeout_and_arguments_0(
                        cb.as_ref().unchecked_ref(),
                        1000,
                    );
                    cb.forget();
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
                        if ss.get("session_paused").is_some() || ss.get("session_state").is_some() {
                            app.qbit_session_paused
                                .set(b_field(ss, &["session_paused", "session_state"]));
                        }
                    }
                }
                app.last_transfer_delta.set(ev_val);
                app.transfer_delta_tick.update(|n| *n += 1);
                return;
            }
            if kind == "client_health_changed" {
                fetch_qbit_instances(app);
                app.transfer_delta_tick.update(|n| *n += 1);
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
            match api_get("/api/v1/auth/me").await {
                Ok(v) => {
                    // Fail closed: a response that omits `auth_required`
                    // must never unlock the admin shell on its own.
                    let auth_req = v
                        .get("auth_required")
                        .and_then(|x| x.as_bool())
                        .unwrap_or(true);
                    let authed = b_field(&v, &["authenticated"]) || !auth_req;
                    let is_admin = if !auth_req {
                        true
                    } else {
                        b_field(&v, &["is_admin"])
                    };
                    let role = s_field(&v, &["role"]).to_string();
                    let username = s_field(&v, &["username"]).to_string();
                    app.auth.set(AuthSession {
                        checked: true,
                        unlocked: authed,
                        auth_required: auth_req,
                        is_admin,
                        role: if role.is_empty() {
                            "admin".to_string()
                        } else {
                            role
                        },
                        username: if username.is_empty() {
                            "admin".to_string()
                        } else {
                            username
                        },
                        portal_preview: false,
                    });
                    if authed {
                        if !is_admin && !matches!(app.route.get_untracked(), Route::Requests(_)) {
                            app.navigate(Route::Requests(RequestsTab::Discover));
                        }
                        start_runtime();
                    }
                }
                Err(_) => {
                    app.auth.set(AuthSession {
                        checked: true,
                        unlocked: false,
                        auth_required: true,
                        ..AuthSession::default()
                    });
                }
            }
        });
    });

    let route_body = move || {
        let r = app.route.get();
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
                return auth_gate(std::sync::Arc::new(start_runtime));
            }
            if !auth.is_admin {
                let req_sig = Signal::derive(move || match app.route.get() {
                    Route::Requests(cur) => cur,
                    _ => RequestsTab::Discover,
                });
                return shell::portal_shell(
                    views::requests::requests_view(req_sig),
                );
            }
            shell::admin_shell(route_body())
        }}
    }
}

fn main() {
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
