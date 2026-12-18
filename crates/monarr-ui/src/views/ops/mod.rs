mod automation;
mod guardian;
mod plex;

use crate::components::dom;
use crate::components::modals::ui_kit as k;
use crate::state::{AppState, LiveTvSubTab, OpsTab, Route, SettingsTab};
use crate::views::schedule::kit as sk;
use crate::views::settings_setup::set_kit as hk;
use automation::automation_workspace;
use guardian::guardian_workspace;
use leptos::prelude::*;
use plex::plex_workspace;

fn tab_btn_kids(
    selected: Box<dyn Fn() -> bool + Send + Sync>,
    on_click: Box<dyn Fn()>,
    kids: Vec<AnyView>,
) -> AnyView {
    let sel = std::sync::Arc::new(selected);
    let s1 = sel.clone();
    view! {
        <button
            class=move || if sel() { "seg-btn active if-c g-6" } else { "seg-btn if-c g-6" }
            type="button"
            role="tab"
            aria-selected=move || if s1() { "true" } else { "false" }
            on:click=move |_| on_click()
        >{kids}</button>
    }
    .into_any()
}

fn btn_expanded_kids(
    cls: Box<dyn Fn() -> &'static str + Send + Sync>,
    expanded: Box<dyn Fn() -> bool + Send + Sync>,
    on_click: Box<dyn Fn()>,
    kids: Vec<AnyView>,
) -> AnyView {
    view! {
        <button
            class=cls
            type="button"
            aria-expanded=move || if expanded() { "true" } else { "false" }
            on:click=move |_| on_click()
        >{kids}</button>
    }
    .into_any()
}

pub(super) fn manage_nav(app: AppState) -> AnyView {
    let mut tab_btns = vec![dom::subnav_tab(
        Box::new(move || matches!(app.route.get(), Route::Settings(_))),
        "Settings",
        Box::new(move || app.navigate(Route::Settings(SettingsTab::Setup))),
    )];
    tab_btns.push(dom::subnav_tab(
        Box::new(move || app.route.get() == Route::Requests(crate::state::RequestsTab::Users)),
        "Users & invites",
        Box::new(move || app.navigate(Route::Requests(crate::state::RequestsTab::Users))),
    ));
    tab_btns.extend(
        [
            (OpsTab::Guardian, "Seeding protection"),
            (OpsTab::Automation, "Automation"),
            (OpsTab::Plex, "Plex"),
        ]
        .into_iter()
        .map(|(t, lbl)| {
            dom::subnav_tab(
                Box::new(move || app.route.get() == Route::Ops(t)),
                lbl,
                Box::new(move || app.navigate(Route::Ops(t))),
            )
        }),
    );

    tab_btns.push(k::show_if(
        Box::new(move || app.is_module_compiled("live-tv")),
        Box::new(move || {
            dom::subnav_tab(
                Box::new(move || matches!(app.route.get(), Route::Ops(OpsTab::LiveTv(_)))),
                "Live TV",
                Box::new(move || app.navigate(Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Dashboard)))),
            )
        }),
    ));

    k::div("subnav-bar", vec![k::div("subnav-tabs", tab_btns)])
}

#[component]
pub fn OpsView(tab: Signal<OpsTab>) -> impl IntoView {
    let app = expect_context::<AppState>();

    let body = k::dyn_v(Box::new(move || match tab.get() {
        OpsTab::Guardian => guardian_workspace(),
        OpsTab::Automation => automation_workspace(),
        OpsTab::Plex => plex_workspace(),
        OpsTab::LiveTv(sub) => {
            if !app.is_module_compiled("live-tv") {
                if app.modules.get().is_empty() {
                    return k::div(
                        "page-wrap",
                        vec![sk::empty_state(
                            "Checking Live TV module status...",
                            "Waiting for runtime module manifest before initializing Live TV.",
                        )],
                    );
                }
                return k::div(
                    "page-wrap",
                    vec![
                        hk::div_role(
                            "banner warn",
                            "",
                            "alert",
                            "",
                            vec![
                                k::div(
                                    "flex wrap",
                                    vec![
                                        sk::status_badge(
                                            "warn",
                                            "Live TV Not Compiled".to_string(),
                                        ),
                                        k::span(
                                            "field-hint",
                                            "This build excludes the live-tv module. Live TV streams, EPG, and HDHomeRun/XC endpoints are offline."
                                                .to_string(),
                                        ),
                                    ],
                                ),
                                k::btn(
                                    "btn sm primary",
                                    "Open Setup & Modules",
                                    Box::new(move || {
                                        app.navigate(Route::Settings(SettingsTab::Setup))
                                    }),
                                ),
                            ],
                        ),
                        sk::empty_state(
                            "Live TV module is not compiled in this build",
                            "Use HnR Guardian, Automation, or Plex Server above, or deploy a build with the live-tv feature enabled.",
                        ),
                    ],
                );
            }
            let sub_sig = Signal::derive(move || match tab.get() {
                OpsTab::LiveTv(cur) => cur,
                _ => sub,
            });
            view! { <crate::views::livetv::LiveTvWorkspace sub=sub_sig /> }.into_any()
        }
    }));

    k::div("", vec![manage_nav(app), body])
}
