use crate::api::{
    api_delete, api_get, api_patch, api_post, arr_field, b_field, copy_to_clipboard, i_field,
    s_field, url_encode,
};
use crate::components::primitives::{EmptyState, ScoreBreakdown, StatusBadge, StructuredData};
use crate::state::{
    canonical_mod_id, parse_module_status, AppState, ModuleStatus, Route, SettingsTab,
};
use leptos::prelude::*;
use serde_json::{json, Value};
use wasm_bindgen_futures::spawn_local;

#[component]
pub fn SettingsView(tab: Signal<SettingsTab>) -> impl IntoView {
    let app = expect_context::<AppState>();

    view! {
        <div>
            <div class="subnav-bar">
                <div class="subnav-tabs">
                    {[(SettingsTab::Indexers, "Indexers & Scorer"),
                      (SettingsTab::Profiles, "Profiles, Naming & Lists"),
                      (SettingsTab::Vault, "Secrets Vault"),
                      (SettingsTab::Setup, "Setup, Modules & *arr Port"),
                      (SettingsTab::Transition, "Transition Studio"),
                      (SettingsTab::System, "System & MCP")]
                        .into_iter()
                        .map(|(t, lbl)| {
                            view! {
                                <button
                                    class=move || if tab.get() == t { "subnav-tab active" } else { "subnav-tab" }
                                    type="button"
                                    on:click=move |_| app.navigate(Route::Settings(t))
                                >{lbl}</button>
                            }
                        })
                        .collect_view()}
                </div>
            </div>

            {move || match tab.get() {
                SettingsTab::Indexers => view! { <IndexersWorkspace /> }.into_any(),
                SettingsTab::Profiles => view! { <ProfilesWorkspace /> }.into_any(),
                SettingsTab::Vault => view! { <VaultWorkspace /> }.into_any(),
                SettingsTab::Setup => view! { <SetupWorkspace /> }.into_any(),
                SettingsTab::Transition => view! { <crate::views::transition::TransitionWorkspace /> }.into_any(),
                SettingsTab::System => view! { <SystemWorkspace /> }.into_any(),
            }}
        </div>
    }
}

#[component]
fn IndexersWorkspace() -> impl IntoView {
    let app = expect_context::<AppState>();
    let indexers = RwSignal::new(Vec::<Value>::new());
    let presets = RwSignal::new(Vec::<Value>::new());
    let add_open = RwSignal::new(false);
    let new_name = RwSignal::new(String::new());
    let new_url = RwSignal::new(String::new());
    let new_kind = RwSignal::new("torznab".to_string());
    let new_key = RwSignal::new(String::new());
    let lab_in = RwSignal::new(String::new());
    let lab_profile = RwSignal::new("default".to_string());
    let lab_out = RwSignal::new(Value::Null);

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/indexers").await {
                indexers.set(arr_field(&v, &["indexers", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/indexers/presets").await {
                presets.set(arr_field(&v, &["presets", "items"]).to_vec());
            }
        });
    });

    view! {
        <div class="page-wrap">
            <div class="toolbar">
                <div class="toolbar-group">
                    <button class="btn sm primary" type="button" on:click=move |_| add_open.set(true)>"+ Add Indexer"</button>
                    <button class="btn sm" type="button" on:click=move |_| {
                        spawn_local(async move {
                            let _ = api_post("/api/v1/indexers/sync", json!({})).await;
                            app.toast("ok", "Indexers synced");
                        });
                    }>"Sync *arr"</button>
                    <button class="btn sm" type="button" on:click=move |_| {
                        let origin = crate::api::window().location().origin().unwrap_or_default();
                        copy_to_clipboard(&format!("{origin}/torznab/all/api"));
                        app.toast("ok", "Copied Torznab URL");
                    }>"Copy Torznab URL"</button>
                </div>
            </div>

            <div class="auto-grid">
                {move || indexers.get().into_iter().map(|idx| {
                    let id = s_field(&idx, &["id"]).to_string();
                    let name = s_field(&idx, &["name"]).to_string();
                    let url = s_field(&idx, &["redacted_url", "domain", "base_url", "url"]).to_string();
                    let stats = idx.get("stats");
                    let queries = stats.map(|s| i_field(s, &["queries"])).unwrap_or(0);
                    let avg_ms = stats.map(|s| i_field(s, &["avgResponseTimeMs"])).unwrap_or(0);
                    let enabled = b_field(&idx, &["enabled"]);
                    let id_t = id.clone();
                    let id_c = id.clone();
                    let id_d = id.clone();
                    view! {
                        <div class="card">
                            <div class="row">
                                <div style="min-width:0;">
                                    <strong class="sensitive-text">{name}</strong>
                                    <div class="field-hint trunc sensitive-text">{url}</div>
                                    {(queries > 0 || avg_ms > 0).then(|| view! {
                                        <div class="field-hint mono">{format!("{queries} queries · avg {avg_ms} ms")}</div>
                                    })}
                                </div>
                                <StatusBadge tone=if enabled { "ok" } else { "info" } label=if enabled { "Enabled".to_string() } else { "Disabled".to_string() } />
                            </div>
                            <div class="flex wrap">
                                <button class="btn xs primary" type="button" on:click=move |_| {
                                    let i = id_t.clone();
                                    spawn_local(async move {
                                        match api_post(&format!("/api/v1/indexers/{}/test", url_encode(&i)), json!({})).await {
                                            Ok(_) => app.toast("ok", "Indexer probe passed"),
                                            Err(e) => app.toast("danger", e.to_string()),
                                        }
                                    });
                                }>"Test"</button>
                                <button class="btn xs" type="button" on:click=move |_| {
                                    let i = id_c.clone();
                                    spawn_local(async move { let _ = api_post(&format!("/api/v1/indexers/{}/reset-circuit", url_encode(&i)), json!({})).await; app.toast("ok", "Circuit reset"); });
                                }>"Reset Circuit"</button>
                                <button class="btn xs danger" type="button" on:click=move |_| {
                                    let i = id_d.clone();
                                    spawn_local(async move { let _ = api_delete(&format!("/api/v1/indexers/{}", url_encode(&i))).await; app.trigger_refresh(); });
                                }>"Delete"</button>
                            </div>
                        </div>
                    }
                }).collect_view()}
            </div>

            <div class="card">
                <div class="card-title">"Release Scorer & Parser Lab"</div>
                <div class="flex wrap">
                    <input type="text" style="flex:1;min-width:260px;" placeholder="Dune.Part.Two.2024.2160p.UHD.BluRay.REMUX.DV.TrueHD.Atmos-FraMeSToR" prop:value=move || lab_in.get() on:input=move |ev| lab_in.set(event_target_value(&ev)) />
                    <select on:change=move |ev| lab_profile.set(event_target_value(&ev))>
                        <option value="default">"default"</option>
                        <option value="uhd-remux">"uhd-remux"</option>
                        <option value="hd-web">"hd-web"</option>
                        <option value="lossless-flac">"lossless-flac"</option>
                    </select>
                    <button class="btn primary" type="button" on:click=move |_| {
                        let t = lab_in.get_untracked();
                        let p = lab_profile.get_untracked();
                        spawn_local(async move {
                            if let Ok(v) = api_get(&format!("/api/v1/scoring/explain?title={}&profile={}", url_encode(&t), url_encode(&p))).await {
                                lab_out.set(v);
                            }
                        });
                    }>"Evaluate"</button>
                </div>
                {move || view! { <ScoreBreakdown value=lab_out.get() /> }}
            </div>

            <Show when=move || add_open.get()>
                <div class="backdrop" on:click=move |_| add_open.set(false)>
                    <div class="modal-card narrow" role="dialog" aria-modal="true" on:click=move |ev| ev.stop_propagation()>
                        <div class="modal-head"><h3>"Add Native Indexer"</h3><button class="btn sm" type="button" on:click=move |_| add_open.set(false)>"Close"</button></div>
                        <div class="modal-body">
                            <div class="flex wrap">
                                {move || presets.get().into_iter().take(12).map(|p| {
                                    let pn = s_field(&p, &["name"]).to_string();
                                    let pu = s_field(&p, &["base_url", "url"]).to_string();
                                    let pk = s_field(&p, &["kind", "protocol"]).to_string();
                                    view! {
                                        <button class="chip" type="button" on:click=move |_| {
                                            new_name.set(pn.clone());
                                            new_url.set(pu.clone());
                                            if !pk.is_empty() { new_kind.set(pk.clone()); }
                                        }>{s_field(&p, &["name"]).to_string()}</button>
                                    }
                                }).collect_view()}
                            </div>
                            <input type="text" placeholder="Indexer Name" prop:value=move || new_name.get() on:input=move |ev| new_name.set(event_target_value(&ev)) />
                            <input type="url" placeholder="Base URL" prop:value=move || new_url.get() on:input=move |ev| new_url.set(event_target_value(&ev)) />
                            <input type="text" placeholder="Kind (torznab, newznab, ptp, btn, hdbits, unit3d...)" prop:value=move || new_kind.get() on:input=move |ev| new_kind.set(event_target_value(&ev)) />
                            <input type="password" placeholder="API Key / Cookie (sealed in Vault)" prop:value=move || new_key.get() on:input=move |ev| new_key.set(event_target_value(&ev)) />
                            <button class="btn primary" type="button" on:click=move |_| {
                                let name = new_name.get_untracked();
                                let url = new_url.get_untracked();
                                let kind = new_kind.get_untracked();
                                let key = new_key.get_untracked();
                                spawn_local(async move {
                                    match api_post("/api/v1/indexers", json!({ "name": name, "url": url, "kind": kind, "api_key": key, "enabled": true })).await {
                                        Ok(_) => { add_open.set(false); app.toast("ok", "Indexer saved"); app.trigger_refresh(); }
                                        Err(e) => app.toast("danger", e.to_string()),
                                    }
                                });
                            }>"Save Indexer"</button>
                        </div>
                    </div>
                </div>
            </Show>
        </div>
    }
}

#[component]
fn ProfilesWorkspace() -> impl IntoView {
    let app = expect_context::<AppState>();
    let kind = RwSignal::new("tv".to_string());
    let qp = RwSignal::new(Vec::<Value>::new());
    let cfs = RwSignal::new(Vec::<Value>::new());
    let naming = RwSignal::new(String::new());
    let naming_preview = RwSignal::new(Value::Null);
    let yaml_open = RwSignal::new(false);
    let yaml_txt = RwSignal::new(String::new());

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let k = kind.get();
        spawn_local(async move {
            if let Ok(v) = api_get(&format!("/api/v1/profiles/quality?kind={k}")).await {
                qp.set(arr_field(&v, &["profiles", "items"]).to_vec());
            }
            if let Ok(v) = api_get(&format!("/api/v1/profiles/custom-formats?kind={k}")).await {
                cfs.set(arr_field(&v, &["custom_formats", "items"]).to_vec());
            }
            if let Ok(v) = api_get(&format!("/api/v1/naming/{k}")).await {
                naming.set(serde_json::to_string_pretty(&v).unwrap_or_default());
            }
        });
    });

    view! {
        <div class="page-wrap">
            <div class="toolbar">
                <div class="segmented">
                    <button class=move || if kind.get() == "tv" { "seg-btn active" } else { "seg-btn" } type="button" on:click=move |_| kind.set("tv".to_string())>"TV Series"</button>
                    <button class=move || if kind.get() == "movie" { "seg-btn active" } else { "seg-btn" } type="button" on:click=move |_| kind.set("movie".to_string())>"Movies"</button>
                </div>
                <button class="btn sm primary" type="button" on:click=move |_| yaml_open.set(true)>"Import Recyclarr YAML"</button>
            </div>

            <div class="two-col">
                <div class="card">
                    <div class="card-title">{move || format!("Quality Profiles ({})", qp.get().len())}</div>
                    {move || qp.get().into_iter().map(|p| {
                        let cutoff_str = s_field(&p, &["cutoff"]).to_string();
                        let badge = if !cutoff_str.is_empty() {
                            cutoff_str
                        } else {
                            let score = p
                                .get("profile_json")
                                .map(|pj| i_field(pj, &["cutoff_format_score", "cutoff_id"]))
                                .unwrap_or(0);
                            if score != 0 { format!("Cutoff {score}") } else { "Active".to_string() }
                        };
                        view! { <div class="subbox row"><strong>{s_field(&p, &["name"]).to_string()}</strong><span class="badge">{badge}</span></div> }
                    }).collect_view()}
                </div>
                <div class="card">
                    <div class="card-title">{move || format!("Custom Formats ({})", cfs.get().len())}</div>
                    <div class="stack" style="max-height:280px;overflow-y:auto;">
                        {move || cfs.get().into_iter().map(|c| {
                            let score = i_field(&c, &["score", "default_score"]);
                            let badge = if score != 0 {
                                score.to_string()
                            } else {
                                let specs = arr_field(&c, &["specs_json", "specifications"]).len();
                                format!("{specs} specs")
                            };
                            view! { <div class="subbox row"><strong>{s_field(&c, &["name"]).to_string()}</strong><span class="badge mono">{badge}</span></div> }
                        }).collect_view()}
                    </div>
                </div>
            </div>

            <div class="card">
                <div class="card-head">
                    <div class="card-title">"Organizer Naming Configuration"</div>
                    <div class="flex">
                        <button class="btn sm" type="button" on:click=move |_| {
                            let k = kind.get_untracked();
                            let raw = naming.get_untracked();
                            spawn_local(async move {
                                let body: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({}));
                                if let Ok(v) = api_post(&format!("/api/v1/naming/{k}/preview"), body).await {
                                    naming_preview.set(v);
                                }
                            });
                        }>"Preview Naming"</button>
                        <button class="btn sm primary" type="button" on:click=move |_| {
                            let k = kind.get_untracked();
                            let raw = naming.get_untracked();
                            spawn_local(async move {
                                let body: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({}));
                                match api_patch(&format!("/api/v1/naming/{k}"), body).await {
                                    Ok(_) => app.toast("ok", "Naming saved"),
                                    Err(e) => app.toast("danger", e.to_string()),
                                }
                            });
                        }>"Save Naming"</button>
                    </div>
                </div>
                <textarea rows="8" class="mono" prop:value=move || naming.get() on:input=move |ev| naming.set(event_target_value(&ev))></textarea>
                <Show when=move || !naming_preview.get().is_null()>
                    {move || view! { <StructuredData value=naming_preview.get() /> }}
                </Show>
            </div>

            <Show when=move || yaml_open.get()>
                <div class="backdrop" on:click=move |_| yaml_open.set(false)>
                    <div class="modal-card narrow" role="dialog" aria-modal="true" on:click=move |ev| ev.stop_propagation()>
                        <div class="modal-head"><h3>"Import Recyclarr YAML"</h3><button class="btn sm" type="button" on:click=move |_| yaml_open.set(false)>"Close"</button></div>
                        <div class="modal-body">
                            <textarea rows="8" class="mono" placeholder="Paste recyclarr.yml..." prop:value=move || yaml_txt.get() on:input=move |ev| yaml_txt.set(event_target_value(&ev))></textarea>
                            <button class="btn primary" type="button" on:click=move |_| {
                                let y = yaml_txt.get_untracked();
                                spawn_local(async move {
                                    match api_post("/api/v1/policy/import-yaml", json!({ "yaml": y })).await {
                                        Ok(_) => { yaml_open.set(false); app.toast("ok", "Recyclarr YAML imported"); app.trigger_refresh(); }
                                        Err(e) => app.toast("danger", e.to_string()),
                                    }
                                });
                            }>"Import YAML"</button>
                        </div>
                    </div>
                </div>
            </Show>
        </div>
    }
}

#[component]
fn VaultWorkspace() -> impl IntoView {
    let app = expect_context::<AppState>();
    let secrets = RwSignal::new(Vec::<Value>::new());
    let edit_key = RwSignal::new(Option::<String>::None);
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

    view! {
        <div class="page-wrap">
            <div class="banner info">
                <span><strong>"Write-Only AES-256-GCM Vault"</strong>" — credentials sealed here are never echoed by any API, log, or MCP tool."</span>
            </div>

            <div class="card">
                <div class="card-title">"Stored Secret Slots"</div>
                {move || {
                    let list = secrets.get();
                    if list.is_empty() {
                        return view! { <EmptyState title="No secrets fetched".to_string() /> }.into_any();
                    }
                    view! {
                        <div class="auto-grid">
                            {list.into_iter().map(|s| {
                                let k = s_field(&s, &["key", "name"]).to_string();
                                let set = b_field(&s, &["is_set", "present", "configured"]);
                                let k_ed = k.clone();
                                let k_tst = k.clone();
                                view! {
                                    <div class="subbox row">
                                        <div style="min-width:0;">
                                            <div class="mono trunc" style="font-weight:600;">{k}</div>
                                            <StatusBadge tone=if set { "ok" } else { "warn" } label=if set { "Sealed".to_string() } else { "Unset".to_string() } />
                                        </div>
                                        <div class="flex">
                                            <button class="btn xs primary" type="button" on:click=move |_| { edit_key.set(Some(k_ed.clone())); edit_val.set(String::new()); }>"Set"</button>
                                            {set.then(|| view! {
                                                <button class="btn xs" type="button" on:click=move |_| {
                                                    let key = k_tst.clone();
                                                    spawn_local(async move {
                                                        match api_post(&format!("/api/v1/secrets/{}/test", url_encode(&key)), json!({})).await {
                                                            Ok(_) => app.toast("ok", "Secret test passed"),
                                                            Err(e) => app.toast("danger", e.to_string()),
                                                        }
                                                    });
                                                }>"Test"</button>
                                            })}
                                        </div>
                                    </div>
                                }
                            }).collect_view()}
                        </div>
                    }.into_any()
                }}
            </div>

            <div class="card">
                <div class="card-title">"Zero-Exposure Passkey Extractor"</div>
                <div class="flex wrap">
                    <button class="btn sm primary" type="button" on:click=move |_| {
                        spawn_local(async move {
                            match api_post("/api/v1/secrets/extract-passkey", json!({ "from_transfers": true })).await {
                                Ok(v) => { extract_res.set(v); app.toast("ok", "Harvested passkeys directly to Vault"); }
                                Err(e) => app.toast("danger", e.to_string()),
                            }
                        });
                    }>"Harvest from Active Transfers"</button>
                    <input type="password" style="flex:1;min-width:240px;" placeholder="Paste announce URL (masked, sealed immediately)..." prop:value=move || announce_url.get() on:input=move |ev| announce_url.set(event_target_value(&ev)) />
                    <button class="btn sm" type="button" on:click=move |_| {
                        let u = announce_url.get_untracked();
                        if u.trim().is_empty() { return; }
                        announce_url.set(String::new());
                        spawn_local(async move {
                            match api_post("/api/v1/secrets/extract-passkey", json!({ "announce_url": u })).await {
                                Ok(v) => { extract_res.set(v); app.toast("ok", "Passkey sealed in Vault"); }
                                Err(e) => app.toast("danger", e.to_string()),
                            }
                        });
                    }>"Extract & Seal URL"</button>
                </div>
                <Show when=move || !extract_res.get().is_null()>
                    {move || view! { <StructuredData value=extract_res.get() /> }}
                </Show>
            </div>

            <Show when=move || edit_key.get().is_some()>
                {move || {
                    let key = edit_key.get().unwrap();
                    let k_save = key.clone();
                    view! {
                        <div class="backdrop" on:click=move |_| edit_key.set(None)>
                            <div class="modal-card narrow" role="dialog" aria-modal="true" on:click=move |ev| ev.stop_propagation()>
                                <div class="modal-head"><h3>{format!("Seal Secret — {key}")}</h3><button class="btn sm" type="button" on:click=move |_| edit_key.set(None)>"Close"</button></div>
                                <div class="modal-body">
                                    <input type="password" placeholder="Paste API key, token, or passkey..." prop:value=move || edit_val.get() on:input=move |ev| edit_val.set(event_target_value(&ev)) />
                                    <button class="btn primary" type="button" on:click=move |_| {
                                        let val = edit_val.get_untracked();
                                        let k = k_save.clone();
                                        edit_val.set(String::new());
                                        spawn_local(async move {
                                            match api_post("/api/v1/secrets", json!({ "key": k, "value": val })).await {
                                                Ok(_) => { edit_key.set(None); app.toast("ok", "Secret sealed in AES-256-GCM Vault"); app.trigger_refresh(); }
                                                Err(e) => app.toast("danger", e.to_string()),
                                            }
                                        });
                                    }>"Seal in Vault"</button>
                                </div>
                            </div>
                        </div>
                    }
                }}
            </Show>
        </div>
    }
}

#[component]
fn SetupWorkspace() -> impl IntoView {
    let app = expect_context::<AppState>();
    let onboarding = RwSignal::new(Value::Null);
    let arr_apps = RwSignal::new(Vec::<Value>::new());
    let port_out = RwSignal::new(Value::Null);

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/onboarding/status").await {
                onboarding.set(v);
            }
            if let Ok(v) = api_get("/api/v1/arr/discover").await {
                arr_apps.set(arr_field(&v, &["apps", "discovered", "items"]).to_vec());
            }
        });
    });

    view! {
        <div class="page-wrap">
            <div class="card">
                <div class="card-head">
                    <div>
                        <div class="card-title">"Stack Onboarding & Readiness"</div>
                        <div class="card-sub">"Vault, Clients, Indexers, Plex, Alerts & Safety Locks"</div>
                    </div>
                </div>
                {move || view! { <StructuredData value=onboarding.get() empty_hint="Loading onboarding & readiness status...".to_string() /> }}
            </div>

            <div class="card">
                <div class="card-head">
                    <div>
                        <div class="card-title">"Local *arr Discovery & Read-Only Shadow Port"</div>
                        <div class="card-sub">"Probe companion services and ingest catalogs, profiles, CFs & indexers safely"</div>
                    </div>
                    <div class="flex">
                        <button class="btn sm" type="button" on:click=move |_| app.navigate(Route::Settings(SettingsTab::Transition))>"Open Transition Studio"</button>
                        <button class="btn sm" type="button" on:click=move |_| app.trigger_refresh()>"Scan Stack"</button>
                        <button class="btn sm primary" type="button" on:click=move |_| {
                            spawn_local(async move {
                                match api_post("/api/v1/arr/port", json!({ "read_only": true })).await {
                                    Ok(v) => { port_out.set(v); app.toast("ok", "Shadow *arr port complete"); app.trigger_refresh(); }
                                    Err(e) => app.toast("danger", e.to_string()),
                                }
                            });
                        }>"Port *arr (Read-Only)"</button>
                    </div>
                </div>
                <div class="auto-grid">
                    {move || arr_apps.get().into_iter().map(|a| {
                        view! {
                            <div class="subbox row">
                                <div><strong>{s_field(&a, &["name", "kind"]).to_string()}</strong><div class="field-hint">{s_field(&a, &["url"]).to_string()}</div></div>
                                <StatusBadge tone=if b_field(&a, &["reachable", "ok"]) { "ok" } else { "warn" } label=if b_field(&a, &["reachable", "ok"]) { "Online".to_string() } else { "Offline".to_string() } />
                            </div>
                        }
                    }).collect_view()}
                </div>
                <Show when=move || !port_out.get().is_null()>
                    {move || view! { <StructuredData value=port_out.get() /> }}
                </Show>
            </div>

            <div class="card">
                <div class="card-title">"Modular Capabilities (Runtime Toggleable)"</div>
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
                        <div class="auto-grid">
                            {compiled_mods.into_iter().map(|(m, st)| {
                                let id = s_field(&m, &["id", "name"]).to_string();
                                let dn = s_field(&m, &["display_name"]);
                                let name = if dn.is_empty() { id.clone() } else { dn.to_string() };
                                let desc = s_field(&m, &["description"]).to_string();
                                let last_err = s_field(&m, &["last_error"]).to_string();
                                let is_web = canonical_mod_id(&id).eq_ignore_ascii_case("web");
                                let is_enabled = m
                                    .get("enabled")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(st == ModuleStatus::Running);
                                let id_t = id.clone();
                                view! {
                                    <div class="subbox row">
                                        <div style="min-width:0;flex:1;">
                                            <div class="flex wrap" style="gap:6px;">
                                                <strong>{name}</strong>
                                                <span class="badge mono">{id}</span>
                                            </div>
                                            {(!desc.is_empty()).then(|| view! { <div class="field-hint">{desc}</div> })}
                                            {(!last_err.is_empty()).then(|| view! {
                                                <div class="field-hint" style="color:var(--danger-fg);">{last_err}</div>
                                            })}
                                        </div>
                                        <div class="flex">
                                            {if is_web {
                                                view! {
                                                    <StatusBadge tone="accent" label="Core (Always On)".to_string() />
                                                }.into_any()
                                            } else {
                                                view! {
                                                    <StatusBadge tone=st.badge_tone() label=st.label().to_string() />
                                                    <button
                                                        class=if is_enabled { "btn xs" } else { "btn xs primary" }
                                                        type="button"
                                                        on:click=move |_| {
                                                            let i = id_t.clone();
                                                            let next = !is_enabled;
                                                            spawn_local(async move {
                                                                match api_post(&format!("/api/v1/modules/{}/toggle", url_encode(&i)), json!({ "enabled": next })).await {
                                                                    Ok(_) => {
                                                                        if let Ok(v) = api_get("/api/v1/modules").await {
                                                                            app.modules.set(arr_field(&v, &["modules"]).to_vec());
                                                                        }
                                                                        if let Ok(v) = api_get("/api/v1/status").await {
                                                                            app.status.set(v);
                                                                        }
                                                                        app.toast("ok", format!("{i} {}", if next { "enabled" } else { "disabled" }));
                                                                    }
                                                                    Err(e) => app.toast("danger", e.to_string()),
                                                                }
                                                            });
                                                        }
                                                    >{if is_enabled { "Disable" } else { "Enable" }}</button>
                                                }.into_any()
                                            }}
                                        </div>
                                    </div>
                                }
                            }).collect_view()}
                        </div>
                        {(!uncompiled_mods.is_empty()).then(|| {
                            let cnt = uncompiled_mods.len();
                            view! {
                                <details class="debug-raw">
                                    <summary>{format!("Not compiled in this build ({cnt})")}</summary>
                                    <div class="auto-grid" style="margin-top:10px;">
                                        {uncompiled_mods.into_iter().map(|m| {
                                            let id = s_field(&m, &["id", "name"]).to_string();
                                            let dn = s_field(&m, &["display_name"]);
                                            let name = if dn.is_empty() { id.clone() } else { dn.to_string() };
                                            let desc = s_field(&m, &["description"]).to_string();
                                            view! {
                                                <div class="subbox row">
                                                    <div style="min-width:0;flex:1;">
                                                        <div class="flex wrap" style="gap:6px;">
                                                            <strong>{name}</strong>
                                                            <span class="badge mono">{id}</span>
                                                        </div>
                                                        {(!desc.is_empty()).then(|| view! { <div class="field-hint">{desc}</div> })}
                                                    </div>
                                                    <span class="badge">"Not Compiled"</span>
                                                </div>
                                            }
                                        }).collect_view()}
                                    </div>
                                </details>
                            }
                        })}
                    }
                }}
            </div>
        </div>
    }
}

#[component]
fn SystemWorkspace() -> impl IntoView {
    let app = expect_context::<AppState>();
    let cfg = RwSignal::new(Value::Null);
    let tel = RwSignal::new(Value::Null);

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/config").await {
                cfg.set(v);
            }
            if let Ok(v) = api_get("/api/v1/web/telemetry").await {
                tel.set(v);
            }
        });
    });

    view! {
        <div class="page-wrap">
            <div class="card">
                <div class="card-head">
                    <div>
                        <div class="card-title">"Streamable HTTP MCP Endpoint"</div>
                        <div class="card-sub">"Connect coding agents or automations directly to Monarr"</div>
                    </div>
                    <button class="btn sm primary" type="button" on:click=move |_| {
                        let origin = crate::api::window().location().origin().unwrap_or_default();
                        copy_to_clipboard(&format!("{origin}/mcp"));
                        app.toast("ok", "Copied /mcp URL");
                    }>"Copy /mcp URL"</button>
                </div>
            </div>

            <div class="two-col">
                <div class="card">
                    <div class="card-title">"Active Configuration (Secrets Redacted)"</div>
                    <pre class="code-block" style="max-height:420px;">{move || serde_json::to_string_pretty(&cfg.get()).unwrap_or_default()}</pre>
                </div>
                <div class="card">
                    <div class="card-title">"Web Telemetry & Route Latency"</div>
                    {move || view! { <StructuredData value=tel.get() empty_hint="Loading route & asset telemetry...".to_string() /> }}
                </div>
            </div>
        </div>
    }
}
