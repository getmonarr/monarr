use crate::api::{api_get, api_post, arr_field, b_field, s_field, url_encode};
use crate::state::{AppState, Route, SettingsTab};
use crate::views::schedule::kit as sk;
use leptos::prelude::*;
use serde_json::{json, Value};
use wasm_bindgen_futures::spawn_local;

#[component]
pub fn SettingsView(tab: Signal<SettingsTab>) -> impl IntoView {
    let app = expect_context::<AppState>();
    let tab_btns: Vec<AnyView> = [
        (SettingsTab::Indexers, "Indexers & Scorer"),
        (SettingsTab::Profiles, "Profiles, Naming & Lists"),
        (SettingsTab::Vault, "Secrets Vault"),
        (SettingsTab::Setup, "Setup, Modules & *arr Port"),
        (SettingsTab::Transition, "Transition Studio"),
        (SettingsTab::System, "System & MCP"),
    ]
    .into_iter()
    .map(|(t, lbl)| {
        sk::btn_dyn(
            move || {
                if tab.get() == t {
                    "subnav-tab active"
                } else {
                    "subnav-tab"
                }
            },
            || false,
            move || lbl.to_string(),
            move || app.navigate(Route::Settings(t)),
        )
    })
    .collect();

    sk::el(
        "",
        vec![
            sk::el("subnav-bar", vec![sk::el("subnav-tabs", tab_btns)]),
            sk::dyn_v(move || match tab.get() {
                SettingsTab::Indexers => {
                    view! { <crate::views::settings_indexers::IndexersWorkspace /> }.into_any()
                }
                SettingsTab::Profiles => {
                    view! { <crate::views::settings_profiles::ProfilesWorkspace /> }.into_any()
                }
                SettingsTab::Vault => render_vault_workspace(app),
                SettingsTab::Setup => {
                    view! { <crate::views::settings_setup::SetupWorkspace /> }.into_any()
                }
                SettingsTab::Transition => {
                    view! { <crate::views::transition::TransitionWorkspace /> }.into_any()
                }
                SettingsTab::System => {
                    view! { <crate::views::settings_system::SystemWorkspace /> }.into_any()
                }
            }),
        ],
    )
}

#[inline(never)]
fn extract_passkey(app: AppState, extract_res: RwSignal<Value>, body: Value, ok_msg: &'static str) {
    spawn_local(async move {
        match api_post("/api/v1/secrets/extract-passkey", body).await {
            Ok(v) => {
                extract_res.set(v);
                app.toast("ok", ok_msg);
            }
            Err(e) => app.toast("danger", e.to_string()),
        }
    });
}

#[inline(never)]
fn render_vault_workspace(app: AppState) -> AnyView {
    let secrets = RwSignal::new(Vec::<Value>::new());
    let edit_key = RwSignal::new(Option::<String>::None);
    let edit_open = RwSignal::new(false);
    let edit_val = RwSignal::new(String::new());
    let announce_url = RwSignal::new(String::new());
    let extract_res = RwSignal::new(Value::Null);

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/secrets").await {
                secrets.set(arr_field(&v, &["secrets", "items"]).to_vec());
            }
        });
    });

    let slots_card = sk::el(
        "card",
        vec![
            sk::div_t("card-title", "Stored Secret Slots".to_string()),
            sk::dyn_v(move || {
                let list = secrets.get();
                if list.is_empty() {
                    return sk::empty_state("No secrets fetched", "");
                }
                let cards: Vec<AnyView> = list
                    .into_iter()
                    .map(|s| {
                        let k = s_field(&s, &["key", "name"]).to_string();
                        let set = b_field(&s, &["is_set", "present", "configured"]);
                        let k_ed = k.clone();
                        let k_tst = k.clone();
                        let mut btns = vec![sk::btn("btn xs primary", "Set", move || {
                            edit_key.set(Some(k_ed.clone()));
                            edit_val.set(String::new());
                            edit_open.set(true);
                        })];
                        if set {
                            btns.push(sk::btn("btn xs", "Test", move || {
                                sk::fire_post(
                                    app,
                                    format!("/api/v1/secrets/{}/test", url_encode(&k_tst)),
                                    json!({}),
                                    "Secret test passed",
                                    false,
                                );
                            }));
                        }
                        sk::el(
                            "subbox row",
                            vec![
                                sk::el_s(
                                    "",
                                    "min-width:0;",
                                    vec![
                                        sk::div_ts("mono trunc", "font-weight:600;", k),
                                        sk::status_badge(
                                            if set { "ok" } else { "warn" },
                                            if set { "Sealed" } else { "Unset" }.to_string(),
                                        ),
                                    ],
                                ),
                                sk::el("flex", btns),
                            ],
                        )
                    })
                    .collect();
                sk::el("auto-grid", cards)
            }),
        ],
    );

    let extractor_card = sk::el(
        "card",
        vec![
            sk::div_t("card-title", "Zero-Exposure Passkey Extractor".to_string()),
            sk::el(
                "flex wrap",
                vec![
                    sk::btn(
                        "btn sm primary",
                        "Harvest from Active Transfers",
                        move || {
                            extract_passkey(
                                app,
                                extract_res,
                                json!({ "from_transfers": true }),
                                "Harvested passkeys directly to Vault",
                            );
                        },
                    ),
                    sk::input_sig(
                        "password",
                        "",
                        "flex:1;min-width:240px;",
                        "Paste announce URL (masked, sealed immediately)...",
                        announce_url,
                    ),
                    sk::btn("btn sm", "Extract & Seal URL", move || {
                        let u = announce_url.get_untracked();
                        if u.trim().is_empty() {
                            return;
                        }
                        announce_url.set(String::new());
                        extract_passkey(
                            app,
                            extract_res,
                            json!({ "announce_url": u }),
                            "Passkey sealed in Vault",
                        );
                    }),
                ],
            ),
            sk::show_if(
                move || !extract_res.get().is_null(),
                move || sk::structured(extract_res.get(), "", false),
            ),
        ],
    );

    let seal_modal = sk::modal_narrow(edit_open, "Seal Secret in Vault", move || {
        let key = edit_key.get().unwrap_or_default();
        let k_save = key.clone();
        sk::el(
            "stack",
            vec![
                sk::div_ts("mono trunc", "font-weight:600;", key),
                sk::input_sig(
                    "password",
                    "",
                    "",
                    "Paste API key, token, or passkey...",
                    edit_val,
                ),
                sk::btn("btn primary", "Seal in Vault", move || {
                    let val = edit_val.get_untracked().trim().to_string();
                    if val.is_empty() {
                        app.toast("warn", "Enter a secret value");
                        return;
                    }
                    let k = k_save.clone();
                    edit_val.set(String::new());
                    spawn_local(async move {
                        match api_post(
                            &format!("/api/v1/secrets/{}", url_encode(&k)),
                            json!({ "value": val }),
                        )
                        .await
                        {
                            Ok(_) => {
                                edit_open.set(false);
                                edit_key.set(None);
                                app.toast("ok", "Secret sealed in AES-256-GCM Vault");
                                app.trigger_refresh();
                            }
                            Err(e) => app.toast("danger", e.to_string()),
                        }
                    });
                }),
            ],
        )
    });

    sk::el(
        "page-wrap",
        vec![
            sk::el(
                "banner info",
                vec![sk::span_kids(
                    "",
                    vec![
                        sk::strong_t("Write-Only AES-256-GCM Vault".to_string()),
                        sk::text(" — credentials sealed here are never echoed by any API, log, or MCP tool."),
                    ],
                )],
            ),
            slots_card,
            extractor_card,
            seal_modal,
        ],
    )
}
