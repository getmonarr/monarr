mod dashboard;
mod dvr;
mod guide;
mod kit;
mod player;
mod sources;
mod studio;
#[path = "../livetv_vod.rs"]
mod vod;

use crate::api::i_field;
use crate::components::dom::{self, IconKind};
use crate::components::modals::ui_kit as k;
use crate::json_lite::Value;
use crate::state::{AppState, LiveTvSubTab, ModuleStatus, OpsTab, Route};
use kit::{self as lt, ask_danger, trigger_vod_download};
use leptos::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;

#[derive(Clone, Copy)]
pub(crate) struct LiveTvCtx {
    pub app: AppState,
    pub watch_target: RwSignal<Option<Value>>,
    pub telemetry: RwSignal<Value>,
    pub clock_secs: RwSignal<i64>,
    pub last_loaded_ms: RwSignal<f64>,
}

impl LiveTvCtx {
    pub fn mark_loaded(self) {
        let _ = self.last_loaded_ms.try_set(kit::now_ms());
    }
}

#[component]
pub fn LiveTvWorkspace(sub: Signal<LiveTvSubTab>) -> impl IntoView {
    let app = expect_context::<AppState>();
    // Module availability and a failed status request are separate. A brief
    // outage must not unmount the workspace and discard a form in progress.
    let module_unavail = Memo::new(move |_| !app.module_active("live-tv"));
    let status_failed = dom::sig_bool(false);
    let telemetry = dom::sig_null();
    let watch_target = crate::components::dom::sig_opt_val();
    let clock_secs = RwSignal::new(kit::now_epoch_secs());
    let clock_ms = RwSignal::new(kit::now_ms());
    let last_loaded_ms = RwSignal::new(0.0f64);
    let probe_gen = crate::components::dom::sig_u64(0);

    // 30s ticker keeps freshness age, EPG now-line, and DVR countdowns truthful.
    let cb = Closure::<dyn FnMut()>::new(move || {
        let _ = clock_secs.try_set(kit::now_epoch_secs());
        let _ = clock_ms.try_set(kit::now_ms());
    });
    let interval_id = crate::api::window()
        .set_interval_with_callback_and_timeout_and_arguments_0(cb.as_ref().unchecked_ref(), 30_000)
        .ok();
    let cb_stored = StoredValue::new_local(cb);
    on_cleanup(move || {
        if let Some(id) = interval_id {
            crate::api::window().clear_interval_with_handle(id);
        }
        cb_stored.dispose();
    });

    k::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        // Invalidate any outstanding success even when the module just went offline.
        let my_gen = probe_gen.get_untracked().wrapping_add(1);
        probe_gen.set(my_gen);
        if module_unavail.get() {
            status_failed.set(false);
            telemetry.set(Value::Null);
            return;
        }
        kit::fetch_json_gen(
            probe_gen,
            my_gen,
            "/api/v1/livetv/telemetry".to_string(),
            Box::new(move |snapshot| {
                let _ = telemetry.try_set(snapshot);
                let _ = status_failed.try_set(false);
                let _ = last_loaded_ms.try_set(kit::now_ms());
            }),
            Box::new(move |_, _| {
                let _ = status_failed.try_set(true);
            }),
        );
    }));

    let ctx = LiveTvCtx {
        app,
        watch_target,
        telemetry,
        clock_secs,
        last_loaded_ms,
    };

    let destinations = [
        (LiveTvSubTab::Dashboard, "Now Playing"),
        (LiveTvSubTab::Guide, "Guide"),
        (LiveTvSubTab::Dvr, "DVR"),
        (LiveTvSubTab::Studio, "Channels"),
        (LiveTvSubTab::Vod, "On Demand"),
        (LiveTvSubTab::Endpoints, "Sources & Clients"),
    ];
    let picker = crate::shell::nav::section_picker(
        app,
        "Live TV",
        &destinations
            .iter()
            .map(|(t, l)| (Route::Ops(OpsTab::LiveTv(*t)), *l))
            .collect::<Vec<_>>(),
    );
    let tabs = destinations
        .into_iter()
        .map(|(t, lbl)| lt_tab_btn(app, sub, t, lbl))
        .collect();

    let status_pill = k::dyn_v(Box::new(move || {
        if module_unavail.get() {
            return dom::empty();
        }
        let ws = app.ws_state.get();
        let live = app.livetv_telemetry.get();
        let live = if !ws.is_live() || live.is_null() {
            if status_failed.get() {
                return dom::span_s("field-hint", "Live counts unavailable");
            }
            telemetry.get()
        } else {
            live
        };
        if live.is_null() {
            return dom::empty();
        }
        let ws_live = ws.is_live();
        let active = i_field(&live, &["active_channels"]);
        let viewers = i_field(&live, &["active_clients"]);
        let now_m = clock_ms.get();
        let loaded = last_loaded_ms.get();
        let fresh_txt = if !ws_live && loaded > 0.0 {
            crate::api::sbuf!(ws.label(), " · ", kit::fmt_rel_age(loaded, now_m))
        } else if ws_live {
            kit::fmt_rel_age(loaded, now_m)
        } else {
            ws.label().to_string()
        };
        let dot_cls = if !ws_live && loaded <= 0.0 {
            "lt-status-dot warn"
        } else if active > 0 {
            "lt-status-dot live"
        } else {
            "lt-status-dot"
        };
        if active == 0 && viewers == 0 && ws_live {
            return dom::empty();
        }
        let counts = if active > 0 || viewers > 0 {
            crate::api::sbuf!(active, " live · ", viewers, " watching")
        } else {
            "No active streams".to_string()
        };
        dom::el_role(
            "lt-live-pill",
            "status",
            String::new(),
            false,
            vec![
                dom::el_role(dot_cls, "", String::new(), true, vec![]),
                dom::span_t("lt-live-counts", counts),
                dom::span_t("lt-live-age", fresh_txt),
            ],
        )
    }));

    let header = crate::components::dom::el3(
        "lt-header",
        picker,
        dom::el_role("lt-tabs", "tablist", "Live TV sections".into(), false, tabs),
        crate::components::dom::el2(
            "lt-header-right",
            status_pill,
            dom::btn_icon("btn sm", IconKind::Refresh, 14, "Refresh", move || {
                app.trigger_refresh();
            }),
        ),
    );

    let unavail = k::show_if(
        Box::new(move || module_unavail.get()),
        Box::new(move || {
            if app.modules.with(Vec::is_empty) {
                return kit::loading_box("Checking Live TV…");
            }
            let message = match app.module_status("live-tv") {
                ModuleStatus::NotCompiled => "This build does not include Live TV.",
                ModuleStatus::Disabled => {
                    "Enable Live TV to stream channels, browse the guide or schedule recordings."
                }
                ModuleStatus::Starting => "Live TV is starting. Refresh to check again.",
                ModuleStatus::Stopping => "Live TV is stopping. Refresh to check again.",
                _ => "Live TV could not start. Check its status in module settings.",
            };
            dom::el_role(
                "banner warn lt-alert-row",
                "alert",
                String::new(),
                false,
                vec![
                    dom::span_s("f-1", message),
                    k::btn(
                        "btn sm primary",
                        "Open module settings",
                        Box::new(move || app.open_modules("live-tv")),
                    ),
                ],
            )
        }),
    );

    let active_panel = Memo::new(move |_| (!module_unavail.get()).then(|| sub.get()));
    let panel = k::dyn_v(Box::new(move || {
        let Some(active) = active_panel.get() else {
            return dom::empty();
        };
        let body = match active {
            LiveTvSubTab::Dashboard => dashboard::view(ctx),
            LiveTvSubTab::Guide => guide::view(ctx),
            LiveTvSubTab::Dvr => dvr::view(ctx),
            LiveTvSubTab::Studio => studio::view(ctx),
            LiveTvSubTab::Vod => vod::live_tv_vod(ctx.app, ctx.watch_target),
            LiveTvSubTab::Endpoints => sources::view(ctx),
        };
        dom::el_role("lt-panel", "tabpanel", String::new(), false, vec![body])
    }));

    crate::components::dom::el4(
        "page-wrap livetv-page",
        header,
        unavail,
        panel,
        player::render_watch_modal(watch_target),
    )
}

#[inline(never)]
fn lt_tab_btn(
    app: AppState,
    sub: Signal<LiveTvSubTab>,
    t: LiveTvSubTab,
    lbl: &'static str,
) -> AnyView {
    view! {
        <button
            type="button"
            role="tab"
            class=move || if sub.get() == t { "lt-tab active" } else { "lt-tab" }
            aria-selected=move || if sub.get() == t { "true" } else { "false" }
            on:click=move |_| app.navigate(Route::Ops(OpsTab::LiveTv(t)))
        >{lbl}</button>
    }
    .into_any()
}
