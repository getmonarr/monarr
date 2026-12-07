mod automation;
mod guardian;
mod plex;

use crate::components::modals::ui_kit as k;
use crate::state::{AppState, LiveTvSubTab, OpsTab, Route, SettingsTab};
use crate::views::schedule::kit as sk;
use automation::AutomationWorkspace;
use guardian::GuardianWorkspace;
use leptos::prelude::*;
use plex::PlexWorkspace;

/// Shared non-generic `AnyView` leaf helpers for `views/ops/*` complementing
/// `modals::ui_kit` and `schedule::kit`.
pub(super) mod ops_kit {
    use crate::components::icons::{Icon, IconKind};
    use crate::components::modals::ui_kit as k;
    use crate::views::schedule::kit as sk;
    use leptos::prelude::*;
    use std::sync::Arc;

    pub fn div_role(
        cls: &'static str,
        style: &'static str,
        role: &'static str,
        aria_label: &'static str,
        kids: Vec<AnyView>,
    ) -> AnyView {
        let r = (!role.is_empty()).then_some(role);
        let a = (!aria_label.is_empty()).then_some(aria_label);
        view! { <div class=cls style=style role=r aria-label=a>{kids}</div> }.into_any()
    }

    #[allow(dead_code)]
    pub fn label_for(for_id: &'static str, text: String) -> AnyView {
        let f = (!for_id.is_empty()).then_some(for_id);
        view! { <label class="field-label" for=f>{text}</label> }.into_any()
    }

    #[allow(dead_code)]
    pub fn ext_link(cls: &'static str, href: String, label: &'static str) -> AnyView {
        view! {
            <a class=cls href=href target="_blank" rel="noopener noreferrer">{label}</a>
        }
        .into_any()
    }

    #[allow(dead_code)]
    pub fn tab_btn_dyn(
        selected: Box<dyn Fn() -> bool + Send + Sync>,
        label: Box<dyn Fn() -> String + Send + Sync>,
        on_click: Box<dyn Fn()>,
    ) -> AnyView {
        let sel = Arc::new(selected);
        let s1 = sel.clone();
        view! {
            <button
                type="button"
                role="tab"
                aria-selected=move || if s1() { "true" } else { "false" }
                class=move || if sel() { "seg-btn active" } else { "seg-btn" }
                on:click=move |_| on_click()
            >{move || label()}</button>
        }
        .into_any()
    }

    #[allow(dead_code)]
    pub fn btn_expanded(
        cls: &'static str,
        expanded: Box<dyn Fn() -> bool + Send + Sync>,
        label: Box<dyn Fn() -> String + Send + Sync>,
        on_click: Box<dyn Fn()>,
    ) -> AnyView {
        view! {
            <button
                class=cls
                type="button"
                aria-expanded=move || if expanded() { "true" } else { "false" }
                on:click=move |_| on_click()
            >{move || label()}</button>
        }
        .into_any()
    }

    #[allow(dead_code)]
    pub fn input_aria(
        kind: &'static str,
        cls: &'static str,
        style: &'static str,
        ph: &'static str,
        aria: &'static str,
        sig: RwSignal<String>,
    ) -> AnyView {
        let a = (!aria.is_empty()).then_some(aria);
        view! {
            <input
                type=kind
                class=cls
                style=style
                placeholder=ph
                aria-label=a
                prop:value=move || sig.get()
                on:input=move |ev| sig.set(event_target_value(&ev))
            />
        }
        .into_any()
    }

    #[allow(dead_code)]
    pub fn span_dyn(cls: &'static str, text: Box<dyn Fn() -> String + Send + Sync>) -> AnyView {
        view! { <span class=cls>{move || text()}</span> }.into_any()
    }

    #[allow(dead_code)]
    pub fn btn_icon_dis(
        cls: &'static str,
        ico: IconKind,
        size: u32,
        label: Box<dyn Fn() -> String + Send + Sync>,
        disabled: Box<dyn Fn() -> bool + Send + Sync>,
        on_click: Box<dyn Fn()>,
    ) -> AnyView {
        view! {
            <button class=cls type="button" disabled=disabled on:click=move |_| on_click()>
                <Icon kind=ico size=size />
                <span>{move || label()}</span>
            </button>
        }
        .into_any()
    }

    pub fn subnav_tab(
        active: Box<dyn Fn() -> bool + Send + Sync>,
        label: &'static str,
        on_click: Box<dyn Fn()>,
    ) -> AnyView {
        sk::btn_dyn(
            move || {
                if active() {
                    "subnav-tab active"
                } else {
                    "subnav-tab"
                }
            },
            || false,
            move || label.to_string(),
            on_click,
        )
    }

    #[allow(dead_code)]
    pub fn label_field(for_id: &'static str, label: &'static str, control: AnyView) -> AnyView {
        k::div("field", vec![label_for(for_id, label.to_string()), control])
    }
}

#[component]
pub fn OpsView(tab: Signal<OpsTab>) -> impl IntoView {
    let app = expect_context::<AppState>();

    let mut tab_btns: Vec<AnyView> = [
        (OpsTab::Guardian, "HnR Guardian & BTN"),
        (OpsTab::Automation, "Automation, IRC & Retention"),
        (OpsTab::Plex, "Plex Server"),
    ]
    .into_iter()
    .map(|(t, lbl)| {
        ops_kit::subnav_tab(
            Box::new(move || tab.get() == t),
            lbl,
            Box::new(move || app.navigate(Route::Ops(t))),
        )
    })
    .collect();

    tab_btns.push(k::show_if(
        Box::new(move || app.is_module_compiled("live-tv")),
        Box::new(move || {
            ops_kit::subnav_tab(
                Box::new(move || matches!(tab.get(), OpsTab::LiveTv(_))),
                "Live TV",
                Box::new(move || app.navigate(Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Dashboard)))),
            )
        }),
    ));

    let body = k::dyn_v(Box::new(move || match tab.get() {
        OpsTab::Guardian => view! { <GuardianWorkspace /> }.into_any(),
        OpsTab::Automation => view! { <AutomationWorkspace /> }.into_any(),
        OpsTab::Plex => view! { <PlexWorkspace /> }.into_any(),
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
                        ops_kit::div_role(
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

    k::div(
        "",
        vec![
            k::div("subnav-bar", vec![k::div("subnav-tabs", tab_btns)]),
            body,
        ],
    )
}
