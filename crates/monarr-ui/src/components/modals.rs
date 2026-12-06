use crate::api::{
    api_delete, api_get, api_patch, api_post, api_post_form, arr_field, b_field, fmt_bytes,
    i_field, item_fanart_url, item_poster_url, s_field, spawn_mutation, url_encode,
};
use crate::components::icons::{Icon, IconKind};
use crate::components::overlays::safe_http_url;
use crate::components::primitives::{SensitiveText, StatusBadge, StructuredData};
use crate::state::{AppState, ISearchTarget};
use leptos::prelude::*;
use serde_json::{json, Value};
use wasm_bindgen_futures::spawn_local;

#[component]
pub fn GlobalModals() -> impl IntoView {
    view! {
        <DetailDrawer />
        <InteractiveSearchModal />
        <HelpAssistantModal />
        <PrMergeModal />
        <UnifiedDeleteModal />
        <TransferRemoveModal />
    }
}

#[component]
fn DetailDrawer() -> impl IntoView {
    let app = expect_context::<AppState>();
    let prov = RwSignal::new(Value::Null);
    let rename_out = RwSignal::new(Value::Null);
    let art_candidates = RwSignal::new(Value::Null);
    let loading = RwSignal::new(false);
    let active_tab = RwSignal::new("overview".to_string());
    let mon_edit = RwSignal::new(true);
    let prof_edit = RwSignal::new("default".to_string());

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        if let Some(target) = app.detail_target.get() {
            active_tab.set(target.initial_tab.clone());
            loading.set(true);
            prov.set(Value::Null);
            rename_out.set(Value::Null);
            art_candidates.set(Value::Null);
            let id = target.item_id.clone();
            spawn_local(async move {
                let res = api_get(&format!("/api/v1/library/{}/provenance", url_encode(&id))).await;
                loading.set(false);
                match res {
                    Ok(v) => {
                        if let Some(item) = v.get("item") {
                            mon_edit.set(b_field(item, &["monitored"]));
                            let qp = s_field(item, &["quality_profile"]);
                            if !qp.is_empty() {
                                prof_edit.set(qp.to_string());
                            }
                        }
                        prov.set(v);
                    }
                    Err(e) => app.toast("danger", format!("Failed to load provenance: {e}")),
                }
            });
        }
    });

    view! {
        <Show when=move || app.detail_target.get().is_some()>
            {move || {
                let target = app.detail_target.get().unwrap();
                let item_id = target.item_id.clone();
                let data = prov.get();
                let item = data.get("item").cloned().unwrap_or(Value::Null);
                let title = s_field(&item, &["title"]).to_string();
                let display_title = if title.is_empty() { item_id.clone() } else { title.clone() };
                let kind = s_field(&item, &["kind"]).to_string();
                let year = i_field(&item, &["year"]);
                let poster = item_poster_url(&item);
                let fanart = item_fanart_url(&item);
                let path = {
                    let p = s_field(&item, &["root_path", "path"]);
                    if !p.is_empty() {
                        p.to_string()
                    } else {
                        item.get("metadata_json")
                            .map(|m| s_field(m, &["root_folder_path", "path"]))
                            .unwrap_or("")
                            .to_string()
                    }
                };
                let monitored = b_field(&item, &["monitored"]);

                let ext_ids = arr_field(&data, &["external_ids"]).to_vec();
                let nodes = arr_field(&data, &["nodes"]).to_vec();
                let bindings = arr_field(&data, &["transfer_bindings", "bindings", "transfers"]).to_vec();
                let grabs = arr_field(&data, &["grab_history"]).to_vec();
                let files = arr_field(&data, &["media_files", "files"]).to_vec();
                let hnr_locked = b_field(&data, &["hnr_protected"])
                    || bindings.iter().any(|b| b_field(b, &["hnr_protected"]));
                let max_nlink = files
                    .iter()
                    .map(|f| i_field(f, &["nlink"]))
                    .max()
                    .unwrap_or(0);

                let id_for_search = item_id.clone();
                let title_for_search = display_title.clone();
                let id_for_del = item_id.clone();
                let title_for_del = display_title.clone();
                let id_for_art = StoredValue::new(item_id.clone());
                let id_for_save = StoredValue::new(item_id.clone());
                let ext_ids_sv = StoredValue::new(ext_ids.clone());

                view! {
                    <div class="drawer-backdrop" on:click=move |_| app.detail_target.set(None)>
                        <aside class="drawer-panel wide" role="dialog" aria-modal="true" on:click=move |ev| ev.stop_propagation()>
                            <div class="drawer-head">
                                <div style="min-width:0;">
                                    <h2 style="font-size:17px;">
                                        <SensitiveText text=display_title.clone() />
                                    </h2>
                                    <div class="card-sub">
                                        {format!("{kind} · {year}")}
                                    </div>
                                </div>
                                <div class="flex wrap">
                                    <button
                                        class="btn sm primary"
                                        type="button"
                                        on:click=move |_| {
                                            app.isearch_target.set(Some(ISearchTarget {
                                                item_id: id_for_search.clone(),
                                                title: title_for_search.clone(),
                                                query: title_for_search.clone(),
                                                node_id: None,
                                            }));
                                        }
                                    >
                                        <Icon kind=IconKind::Search size=14 />
                                        <span>"Interactive Search"</span>
                                    </button>
                                    <button
                                        class="btn sm danger"
                                        type="button"
                                        on:click=move |_| {
                                            app.delete_target.set(Some(crate::state::DeleteTarget {
                                                ids: vec![id_for_del.clone()],
                                                label: title_for_del.clone(),
                                            }));
                                        }
                                    >
                                        <Icon kind=IconKind::Trash size=14 />
                                        <span>"Delete"</span>
                                    </button>
                                    <button class="btn sm" type="button" on:click=move |_| app.detail_target.set(None)>
                                        "Close"
                                    </button>
                                </div>
                            </div>

                            <div class="subnav-bar" style="padding:8px 20px;">
                                <div class="subnav-tabs">
                                    {["overview", "transfers", "files", "artwork", "edit"].into_iter().map(|t| {
                                        let t_s = t.to_string();
                                        let t_cmp = t_s.clone();
                                        let label = match t {
                                            "overview" => "Provenance & Nodes",
                                            "transfers" => "Transfers & History",
                                            "files" => "Files & Rename",
                                            "artwork" => "Artwork Picker",
                                            _ => "Edit & External IDs",
                                        };
                                        let id_art = id_for_art.get_value();
                                        let id_ren = id_for_art.get_value();
                                        view! {
                                            <button
                                                class=move || if active_tab.get() == t_cmp { "subnav-tab active" } else { "subnav-tab" }
                                                type="button"
                                                on:click=move |_| {
                                                    active_tab.set(t_s.clone());
                                                    if t_s == "artwork" && art_candidates.get_untracked().is_null() {
                                                        let id = id_art.clone();
                                                        spawn_local(async move {
                                                            if let Ok(v) = api_get(&format!("/api/v1/library/{}/artwork/candidates", url_encode(&id))).await {
                                                                art_candidates.set(v);
                                                            }
                                                        });
                                                    } else if t_s == "files" && rename_out.get_untracked().is_null() {
                                                        let id = id_ren.clone();
                                                        spawn_local(async move {
                                                            if let Ok(v) = api_get(&format!("/api/v1/library/{}/rename-preview", url_encode(&id))).await {
                                                                rename_out.set(v);
                                                            }
                                                        });
                                                    }
                                                }
                                            >
                                                {label}
                                            </button>
                                        }
                                    }).collect_view()}
                                    <Show when=move || app.is_module_compiled("media-subtitles")>
                                        <button
                                            class=move || if active_tab.get() == "subtitles" { "subnav-tab active" } else { "subnav-tab" }
                                            type="button"
                                            on:click=move |_| active_tab.set("subtitles".to_string())
                                        >
                                            "Subtitles"
                                        </button>
                                    </Show>
                                </div>
                            </div>

                            <div class="drawer-body">
                                <Show when=move || loading.get()>
                                    <div class="skeleton" style="height:120px;"></div>
                                </Show>

                                // Hero + End-to-End Provenance Stepper
                                <div class="detail-hero">
                                    {(!fanart.is_empty() || !poster.is_empty()).then(|| {
                                        let bg = if !fanart.is_empty() { fanart.clone() } else { poster.clone() };
                                        let style = format!("background-image:url('{bg}');");
                                        view! { <div class="detail-hero-bg" style=style></div> }
                                    })}
                                    {(!poster.is_empty()).then(|| view! {
                                        <img class="detail-hero-poster" src=poster.clone() alt=display_title.clone() />
                                    })}
                                    <div class="detail-hero-body">
                                        <div class="flex wrap">
                                            <StatusBadge
                                                tone={if monitored { "ok" } else { "info" }}
                                                label={if monitored { "Monitored".to_string() } else { "Unmonitored".to_string() }}
                                            />
                                            <StatusBadge
                                                tone={if hnr_locked { "warn" } else { "ok" }}
                                                label={if hnr_locked { "HnR Protected".to_string() } else { "No HnR Lock".to_string() }}
                                            />
                                            <StatusBadge
                                                tone={if max_nlink > 1 { "accent" } else { "info" }}
                                                label=format!("Max nlink: {max_nlink}")
                                            />
                                        </div>
                                        {(!path.is_empty()).then(|| view! {
                                            <div class="mono field-hint sensitive-text">{path.clone()}</div>
                                        })}
                                        <div class="prov-stepper">
                                            <div class="prov-step done">
                                                <span class="field-label">"1. Catalog"</span>
                                                <span class="field-hint">{format!("{} IDs", ext_ids.len())}</span>
                                            </div>
                                            <div class=if nodes.is_empty() { "prov-step" } else { "prov-step done" }>
                                                <span class="field-label">"2. Nodes"</span>
                                                <span class="field-hint">{format!("{} items", nodes.len())}</span>
                                            </div>
                                            <div class=if bindings.is_empty() { "prov-step" } else { "prov-step active" }>
                                                <span class="field-label">"3. Transfers"</span>
                                                <span class="field-hint">{format!("{} bound", bindings.len())}</span>
                                            </div>
                                            <div class=if files.is_empty() { "prov-step" } else { "prov-step done" }>
                                                <span class="field-label">"4. Hardlinks"</span>
                                                <span class="field-hint">{format!("{} files", files.len())}</span>
                                            </div>
                                            <div class=if grabs.is_empty() { "prov-step" } else { "prov-step done" }>
                                                <span class="field-label">"5. Grab Log"</span>
                                                <span class="field-hint">{format!("{} grabs", grabs.len())}</span>
                                            </div>
                                        </div>
                                    </div>
                                </div>

                                <Show when=move || active_tab.get() == "overview">
                                    <div class="stack">
                                        <div class="card">
                                            <div class="card-head">
                                                <div class="card-title">"Episodes / Nodes"</div>
                                                <span class="badge">{format!("{} total", nodes.len())}</span>
                                            </div>
                                            {if nodes.is_empty() {
                                                view! { <div class="field-hint">"No child nodes recorded for this item."</div> }.into_any()
                                            } else {
                                                view! {
                                                    <div class="table-wrap" style="max-height:320px;">
                                                        <table>
                                                            <thead><tr><th>"Node"</th><th>"Title"</th><th>"Air / Date"</th><th>"Status"</th><th>"Action"</th></tr></thead>
                                                            <tbody>
                                                                {nodes.iter().take(120).map(|n| {
                                                                    let nid = s_field(n, &["id"]).to_string();
                                                                    let ntitle = s_field(n, &["title"]).to_string();
                                                                    let label = s_field(n, &["code", "label"]).to_string();
                                                                    let label_disp = if label.is_empty() {
                                                                        format!("S{:02}E{:02}", i_field(n, &["season"]), i_field(n, &["episode", "number"]))
                                                                    } else { label };
                                                                    let date = s_field(n, &["air_date", "release_date"]).to_string();
                                                                    let avail = b_field(n, &["has_file", "available"]) || s_field(n, &["status"]).eq_ignore_ascii_case("available");
                                                                    let id_s = item_id.clone();
                                                                    let t_s = ntitle.clone();
                                                                    let nid_s = nid.clone();
                                                                    view! {
                                                                        <tr>
                                                                            <td class="mono">{label_disp}</td>
                                                                            <td><SensitiveText text=ntitle /></td>
                                                                            <td class="mono">{date}</td>
                                                                            <td>
                                                                                <StatusBadge
                                                                                    tone=if avail { "ok" } else { "warn" }
                                                                                    label=if avail { "Available".to_string() } else { "Missing".to_string() }
                                                                                />
                                                                            </td>
                                                                            <td>
                                                                                <button
                                                                                    class="btn xs"
                                                                                    type="button"
                                                                                    on:click=move |_| {
                                                                                        app.isearch_target.set(Some(ISearchTarget {
                                                                                            item_id: id_s.clone(),
                                                                                            title: t_s.clone(),
                                                                                            query: t_s.clone(),
                                                                                            node_id: Some(nid_s.clone()),
                                                                                        }));
                                                                                    }
                                                                                >
                                                                                    "Search"
                                                                                </button>
                                                                            </td>
                                                                        </tr>
                                                                    }
                                                                }).collect_view()}
                                                            </tbody>
                                                        </table>
                                                    </div>
                                                }.into_any()
                                            }}
                                        </div>
                                    </div>
                                </Show>

                                <Show when=move || active_tab.get() == "transfers">
                                    <div class="stack">
                                        <div class="card">
                                            <div class="card-title">"Bound Transfers"</div>
                                            {if bindings.is_empty() {
                                                view! { <div class="field-hint">"No active or historical transfer bindings."</div> }.into_any()
                                            } else {
                                                view! {
                                                    <div class="table-wrap">
                                                        <table>
                                                            <thead><tr><th>"Release / Hash"</th><th>"State"</th><th>"HnR Lock"</th></tr></thead>
                                                            <tbody>
                                                                {bindings.iter().map(|b| {
                                                                    let name = s_field(b, &["release_title", "name", "info_hash"]).to_string();
                                                                    let state = s_field(b, &["state"]).to_string();
                                                                    let hnr = b_field(b, &["hnr_protected"]);
                                                                    view! {
                                                                        <tr>
                                                                            <td><SensitiveText text=name /></td>
                                                                            <td><span class="badge info">{state}</span></td>
                                                                            <td>{if hnr { "Locked" } else { "Clear" }}</td>
                                                                        </tr>
                                                                    }
                                                                }).collect_view()}
                                                            </tbody>
                                                        </table>
                                                    </div>
                                                }.into_any()
                                            }}
                                        </div>
                                        <div class="card">
                                            <div class="card-title">"Grab History"</div>
                                            {if grabs.is_empty() {
                                                view! { <div class="field-hint">"No grabs logged."</div> }.into_any()
                                            } else {
                                                view! {
                                                    <div class="table-wrap">
                                                        <table>
                                                            <thead><tr><th>"Release"</th><th>"Indexer"</th><th>"Score"</th><th>"At"</th></tr></thead>
                                                            <tbody>
                                                                {grabs.iter().map(|g| {
                                                                    view! {
                                                                        <tr>
                                                                            <td><SensitiveText text=s_field(g, &["release_title", "title"]).to_string() /></td>
                                                                            <td>{s_field(g, &["indexer_name", "indexer_id"]).to_string()}</td>
                                                                            <td class="mono">{i_field(g, &["score"]).to_string()}</td>
                                                                            <td class="mono">{s_field(g, &["grabbed_at", "created_at"]).to_string()}</td>
                                                                        </tr>
                                                                    }
                                                                }).collect_view()}
                                                            </tbody>
                                                        </table>
                                                    </div>
                                                }.into_any()
                                            }}
                                        </div>
                                    </div>
                                </Show>

                                <Show when=move || active_tab.get() == "files">
                                    <div class="stack">
                                        <div class="card">
                                            <div class="card-title">"Media Files & Hardlink Inodes"</div>
                                            {if files.is_empty() {
                                                view! { <div class="field-hint">"No files linked on disk yet."</div> }.into_any()
                                            } else {
                                                view! {
                                                    <div class="table-wrap">
                                                        <table>
                                                            <thead><tr><th>"Path"</th><th>"Size"</th><th>"nlink"</th></tr></thead>
                                                            <tbody>
                                                                {files.iter().map(|f| {
                                                                    let p = s_field(f, &["path", "relative_path"]).to_string();
                                                                    let sz = fmt_bytes(i_field(f, &["size_bytes", "size"]).max(0) as u64);
                                                                    let nl = i_field(f, &["nlink"]);
                                                                    view! {
                                                                        <tr>
                                                                            <td class="mono sensitive-text">{p}</td>
                                                                            <td class="mono">{sz}</td>
                                                                            <td class="mono">{nl.to_string()}</td>
                                                                        </tr>
                                                                    }
                                                                }).collect_view()}
                                                            </tbody>
                                                        </table>
                                                    </div>
                                                }.into_any()
                                            }}
                                        </div>
                                        <div class="card">
                                            <div class="card-title">"Organizer Rename Preview"</div>
                                            {move || view! { <StructuredData value=rename_out.get() empty_hint="Click Preview Rename above to compute destination paths.".to_string() /> }}
                                        </div>
                                    </div>
                                </Show>

                                <Show when=move || active_tab.get() == "artwork">
                                    <div class="card">
                                        <div class="card-title">"Artwork Candidates (Pin Poster / Fanart)"</div>
                                        {move || {
                                            let cands = arr_field(&art_candidates.get(), &["posters", "candidates", "items"]).to_vec();
                                            if cands.is_empty() {
                                                return view! { <div class="field-hint">"No alternate artwork candidates returned."</div> }.into_any();
                                            }
                                            view! {
                                                <div class="poster-grid">
                                                    {cands.into_iter().map(|c| {
                                                        let u = s_field(&c, &["url", "thumbnail_url"]).to_string();
                                                        let u_pin = u.clone();
                                                        let id_pin = id_for_art.get_value();
                                                        view! {
                                                            <div class="poster-card">
                                                                <div class="poster-art"><img src=u.clone() alt="Artwork" /></div>
                                                                <div class="poster-meta">
                                                                    <button
                                                                        class="btn xs primary"
                                                                        type="button"
                                                                        on:click=move |_| {
                                                                            let id_p = id_pin.clone();
                                                                            let url_p = u_pin.clone();
                                                                            spawn_local(async move {
                                                                                match api_post(&format!("/api/v1/library/{}/artwork/pin", url_encode(&id_p)), json!({ "kind": "poster", "url": url_p })).await {
                                                                                    Ok(_) => { app.toast("ok", "Poster pinned"); app.trigger_refresh(); }
                                                                                    Err(e) => app.toast("danger", e.to_string()),
                                                                                }
                                                                            });
                                                                        }
                                                                    >"Pin Poster"</button>
                                                                </div>
                                                            </div>
                                                        }
                                                    }).collect_view()}
                                                </div>
                                            }.into_any()
                                        }}
                                    </div>
                                </Show>

                                <Show when=move || active_tab.get() == "edit">
                                    <div class="card">
                                        <div class="card-title">"Edit Monitoring & Quality Profile"</div>
                                        <label class="check-row">
                                            <input
                                                type="checkbox"
                                                prop:checked=move || mon_edit.get()
                                                on:change=move |ev| mon_edit.set(event_target_checked(&ev))
                                            />
                                            <span>"Monitored for automated acquisition & upgrades"</span>
                                        </label>
                                        <div class="field">
                                            <label class="field-label">"Quality Profile"</label>
                                            <input
                                                type="text"
                                                prop:value=move || prof_edit.get()
                                                on:input=move |ev| prof_edit.set(event_target_value(&ev))
                                            />
                                        </div>
                                        <div class="flex">
                                            <button
                                                class="btn primary"
                                                type="button"
                                                on:click=move |_| {
                                                    let id_s = id_for_save.get_value();
                                                    let mon = mon_edit.get_untracked();
                                                    let qp = prof_edit.get_untracked();
                                                    spawn_local(async move {
                                                        match api_patch(&format!("/api/v1/tv/{}", url_encode(&id_s)), json!({ "monitored": mon, "quality_profile": qp })).await {
                                                            Ok(_) => { app.toast("ok", "Item updated"); app.trigger_refresh(); }
                                                            Err(e) => app.toast("danger", e.to_string()),
                                                        }
                                                    });
                                                }
                                            >"Save Changes"</button>
                                        </div>
                                        <div class="subbox">
                                            <div class="field-label" style="margin-bottom:6px;">"External IDs"</div>
                                            <div class="flex wrap">
                                                {ext_ids_sv.get_value().iter().map(|e| {
                                                    let prov_name = s_field(e, &["provider", "source"]);
                                                    let val = s_field(e, &["external_id", "value", "id"]);
                                                    view! { <span class="badge mono">{format!("{prov_name}: {val}")}</span> }
                                                }).collect_view()}
                                            </div>
                                        </div>
                                    </div>
                                </Show>

                                {ui_kit::show_if(
                                    Box::new(move || active_tab.get() == "subtitles" && app.is_module_compiled("media-subtitles")),
                                    Box::new(move || render_subtitles_drawer_tab(app, id_for_art.get_value())),
                                )}
                            </div>
                        </aside>
                    </div>
                }
            }}
        </Show>
    }
}

pub(crate) mod ui_kit {
    use super::*;

    pub fn dyn_v(f: Box<dyn Fn() -> AnyView + Send + Sync>) -> AnyView {
        view! { {move || f()} }.into_any()
    }

    pub fn show_if(
        when: Box<dyn Fn() -> bool + Send + Sync>,
        body: Box<dyn Fn() -> AnyView + Send + Sync>,
    ) -> AnyView {
        let memo = Memo::new(move |_| when());
        view! { {move || if memo.get() { body() } else { ().into_any() }} }.into_any()
    }

    pub fn div(cls: &'static str, children: Vec<AnyView>) -> AnyView {
        view! { <div class=cls>{children}</div> }.into_any()
    }

    pub fn div_text(cls: &'static str, text: String) -> AnyView {
        view! { <div class=cls>{text}</div> }.into_any()
    }

    pub fn span(cls: &'static str, text: String) -> AnyView {
        view! { <span class=cls>{text}</span> }.into_any()
    }

    pub fn strong(text: String) -> AnyView {
        view! { <strong>{text}</strong> }.into_any()
    }

    pub fn card_head(title: String, right: AnyView) -> AnyView {
        div("card-head", vec![div_text("card-title", title), right])
    }

    pub fn btn(cls: &'static str, label: &'static str, cb: Box<dyn Fn()>) -> AnyView {
        view! { <button class=cls type="button" on:click=move |_| cb()>{label}</button> }.into_any()
    }

    pub fn btn_dis(
        cls: &'static str,
        label: &'static str,
        disabled: Box<dyn Fn() -> bool + Send + Sync>,
        title: &'static str,
        cb: Box<dyn Fn()>,
    ) -> AnyView {
        view! {
            <button class=cls type="button" disabled=disabled title=title on:click=move |_| cb()>
                {label}
            </button>
        }
        .into_any()
    }

    pub fn input(
        label: &'static str,
        ty: &'static str,
        ph: &'static str,
        sig: RwSignal<String>,
    ) -> AnyView {
        let mut children: Vec<AnyView> = Vec::with_capacity(2);
        if !label.is_empty() {
            children.push(view! { <label class="field-label">{label}</label> }.into_any());
        }
        children.push(
            view! {
                <input
                    type=ty
                    placeholder=ph
                    prop:value=move || sig.get()
                    on:input=move |ev| sig.set(event_target_value(&ev))
                />
            }
            .into_any(),
        );
        div("field", children)
    }

    pub fn check(label: &'static str, sig: RwSignal<bool>) -> AnyView {
        view! {
            <label class="check-row">
                <input
                    type="checkbox"
                    prop:checked=move || sig.get()
                    on:change=move |ev| sig.set(event_target_checked(&ev))
                />
                <span>{label}</span>
            </label>
        }
        .into_any()
    }

    pub fn select(
        label: &'static str,
        sig: RwSignal<String>,
        opts: &'static [(&'static str, &'static str)],
    ) -> AnyView {
        let mut children: Vec<AnyView> = Vec::with_capacity(2);
        if !label.is_empty() {
            children.push(view! { <label class="field-label">{label}</label> }.into_any());
        }
        let opt_views: Vec<AnyView> = opts
            .iter()
            .map(|&(v, l)| view! { <option value=v>{l}</option> }.into_any())
            .collect();
        children.push(
            view! {
                <select prop:value=move || sig.get() on:change=move |ev| sig.set(event_target_value(&ev))>
                    {opt_views}
                </select>
            }
            .into_any(),
        );
        div("field", children)
    }

    pub fn select_dyn(sig: RwSignal<String>, opts: Vec<(String, String)>) -> AnyView {
        let opt_views: Vec<AnyView> = opts
            .into_iter()
            .map(|(v, l)| view! { <option value=v>{l}</option> }.into_any())
            .collect();
        view! {
            <select style="flex:1;min-width:160px;" prop:value=move || sig.get() on:change=move |ev| sig.set(event_target_value(&ev))>
                {opt_views}
            </select>
        }
        .into_any()
    }

    pub fn table(
        headers: &'static [&'static str],
        rows: Vec<Vec<AnyView>>,
        max_h: &'static str,
    ) -> AnyView {
        let ths: Vec<AnyView> = headers
            .iter()
            .map(|&h| view! { <th>{h}</th> }.into_any())
            .collect();
        let trs: Vec<AnyView> = rows
            .into_iter()
            .map(|cells| {
                let tds: Vec<AnyView> = cells
                    .into_iter()
                    .map(|c| view! { <td>{c}</td> }.into_any())
                    .collect();
                view! { <tr>{tds}</tr> }.into_any()
            })
            .collect();
        view! {
            <div class="table-wrap" style=max_h>
                <table>
                    <thead><tr>{ths}</tr></thead>
                    <tbody>{trs}</tbody>
                </table>
            </div>
        }
        .into_any()
    }

    pub fn render_sub_candidates(
        app: AppState,
        heading: String,
        item_id: String,
        sr: &Value,
        tick: RwSignal<u64>,
        on_clear: Box<dyn Fn()>,
    ) -> AnyView {
        let fid = s_field(sr, &["media_file_id"]).to_string();
        let cands = arr_field(sr, &["candidates"]).to_vec();
        let errs: String = arr_field(sr, &["errors"])
            .iter()
            .filter_map(|e| {
                e.as_str()
                    .or_else(|| e.get("error").and_then(Value::as_str))
            })
            .collect::<Vec<_>>()
            .join(" · ");
        let body = if cands.is_empty() {
            div_text("field-hint", "No subtitle candidates returned.".to_string())
        } else {
            let rows: Vec<Vec<AnyView>> = cands
                .into_iter()
                .take(30)
                .map(|entry| {
                    let cand = entry.get("candidate").unwrap_or(&entry);
                    let score = entry
                        .get("breakdown")
                        .map(|b| i_field(b, &["score_pct"]))
                        .unwrap_or_else(|| i_field(cand, &["score"]));
                    let prov = s_field(cand, &["provider"]).to_string();
                    let lang = s_field(cand, &["language"]).to_string();
                    let rel = s_field(cand, &["release_name"]).to_string();
                    let forced = b_field(cand, &["forced"]);
                    let hi = b_field(cand, &["hearing_impaired"]);
                    let bl = b_field(&entry, &["blacklisted"]);
                    let flags = format!(
                        "{lang}{}{}",
                        if forced { " [F]" } else { "" },
                        if hi { " [HI]" } else { "" }
                    );
                    let mut payload = json!({
                        "catalog_item_id": item_id,
                        "media_file_id": fid,
                        "candidate": cand.clone(),
                    });
                    if let Some(obj) = payload.as_object_mut() {
                        if let Some(s) = sr.get("season").filter(|v| !v.is_null()) {
                            obj.insert("season".into(), s.clone());
                        }
                        if let Some(ep) = sr.get("episode").filter(|v| !v.is_null()) {
                            obj.insert("episode".into(), ep.clone());
                        }
                    }
                    let fid_req = fid.clone();
                    let dis = bl || fid_req.is_empty();
                    let dl_btn = btn_dis(
                        "btn xs primary",
                        if bl { "Blacklisted" } else { "Download" },
                        Box::new(move || dis),
                        "",
                        Box::new(move || {
                            spawn_mutation(
                                app,
                                "POST",
                                format!(
                                    "/api/v1/subtitles/files/{}/download",
                                    url_encode(&fid_req)
                                ),
                                Some(payload.clone()),
                                "Subtitle download queued",
                                Some(tick),
                            );
                        }),
                    );
                    vec![
                        span("mono", format!("{score}%")),
                        span("badge", flags),
                        span("", prov),
                        span("trunc sensitive-text", rel),
                        dl_btn,
                    ]
                })
                .collect();
            table(
                &["Score", "Lang", "Provider", "Release", "Action"],
                rows,
                "max-height:240px;",
            )
        };
        let mut children = vec![card_head(heading, btn("btn xs", "Clear", on_clear))];
        if !errs.is_empty() {
            children.push(div_text("field-hint", errs));
        }
        children.push(body);
        div("card", children)
    }
}

fn render_subtitles_drawer_tab(app: AppState, item_id: String) -> AnyView {
    use ui_kit as k;
    let id_sv = StoredValue::new(item_id);
    let data = RwSignal::new(Value::Null);
    let profiles = RwSignal::new(Vec::<Value>::new());
    let sel_prof = RwSignal::new(String::new());
    let search_res = RwSignal::new(Value::Null);
    let searching = RwSignal::new(false);
    let up_file_id = RwSignal::new(String::new());
    let up_lang = RwSignal::new("en".to_string());
    let up_forced = RwSignal::new(false);
    let up_hi = RwSignal::new(false);
    let file_input_ref = NodeRef::<leptos::html::Input>::new();
    let local_tick = RwSignal::new(0u64);

    Effect::new(move |_| {
        let _t = app.refresh_tick.get();
        let _lt = local_tick.get();
        let id = id_sv.get_value();
        if !app.is_module_running("media-subtitles") {
            data.set(Value::Null);
            profiles.set(Vec::new());
            return;
        }
        spawn_local(async move {
            match api_get(&format!(
                "/api/v1/subtitles/items/{}/tracks",
                url_encode(&id)
            ))
            .await
            {
                Ok(v) => {
                    sel_prof.set(if b_field(&v, &["disabled"]) {
                        "__disabled__".to_string()
                    } else {
                        s_field(&v, &["profile_id"]).to_string()
                    });
                    if up_file_id.get_untracked().is_empty() {
                        if let Some(first) = arr_field(&v, &["files"]).first() {
                            up_file_id.set(s_field(first, &["media_file_id"]).to_string());
                        }
                    }
                    data.set(v);
                }
                Err(e) => app.toast("danger", format!("Failed to load subtitles: {e}")),
            }
            if let Ok(v) = api_get("/api/v1/subtitles/profiles").await {
                profiles.set(arr_field(&v, &["profiles", "items"]).to_vec());
            }
        });
    });

    let run_search = move |fid_opt: Option<String>| {
        let id = id_sv.get_value();
        searching.set(true);
        spawn_local(async move {
            let body = fid_opt
                .map(|fid| json!({ "file_id": fid }))
                .unwrap_or_else(|| json!({}));
            let res = api_post(
                &format!("/api/v1/subtitles/items/{}/search", url_encode(&id)),
                body,
            )
            .await;
            searching.set(false);
            match res {
                Ok(v) => {
                    let cnt = arr_field(&v, &["candidates"]).len();
                    search_res.set(v);
                    app.toast("ok", format!("Found {cnt} subtitle candidate(s)"));
                }
                Err(e) => app.toast("danger", e.to_string()),
            }
        });
    };

    let prof_card = k::div(
        "card",
        vec![
            k::card_head(
                "Language Profile & Search".to_string(),
                k::btn_dis(
                    "btn sm primary",
                    "Search Subtitles",
                    Box::new(move || searching.get() || !app.is_module_running("media-subtitles")),
                    "",
                    Box::new(move || run_search(None)),
                ),
            ),
            k::div(
                "flex wrap",
                vec![
                    k::dyn_v(Box::new(move || {
                        let mut opts = vec![
                            (String::new(), "Inherit Default Profile".to_string()),
                            (
                                "__disabled__".to_string(),
                                "Disabled for this Item".to_string(),
                            ),
                        ];
                        for p in profiles.get() {
                            opts.push((
                                s_field(&p, &["id"]).to_string(),
                                s_field(&p, &["name"]).to_string(),
                            ));
                        }
                        k::select_dyn(sel_prof, opts)
                    })),
                    k::btn_dis(
                        "btn sm",
                        "Assign Profile",
                        Box::new(move || !app.is_module_running("media-subtitles")),
                        "",
                        Box::new(move || {
                            let id = id_sv.get_value();
                            let chosen = sel_prof.get_untracked();
                            let body = match chosen.as_str() {
                                "__disabled__" => {
                                    json!({ "profile_id": Value::Null, "disabled": true })
                                }
                                "" => json!({ "profile_id": Value::Null, "disabled": false }),
                                pid => json!({ "profile_id": pid, "disabled": false }),
                            };
                            spawn_mutation(
                                app,
                                "PUT",
                                format!("/api/v1/subtitles/items/{}/profile", url_encode(&id)),
                                Some(body),
                                "Subtitle profile updated",
                                Some(local_tick),
                            );
                        }),
                    ),
                ],
            ),
        ],
    );

    k::div(
        "stack",
        vec![
            k::show_if(
                Box::new(move || !app.is_module_running("media-subtitles")),
                Box::new(|| {
                    k::div(
                        "banner warn",
                        vec![k::span(
                            "",
                            "Subtitles module is disabled. Enable media-subtitles in Settings -> Setup.".to_string(),
                        )],
                    )
                }),
            ),
            prof_card,
            k::dyn_v(Box::new(move || {
                let sr = search_res.get();
                if sr.is_null() {
                    return ().into_any();
                }
                let heading = format!(
                    "Search Candidates ({})",
                    arr_field(&sr, &["candidates"]).len()
                );
                k::render_sub_candidates(
                    app,
                    heading,
                    id_sv.get_value(),
                    &sr,
                    local_tick,
                    Box::new(move || search_res.set(Value::Null)),
                )
            })),
            k::dyn_v(Box::new(move || {
                let d = data.get();
                let files = arr_field(&d, &["files"]).to_vec();
                if files.is_empty() {
                    return k::div(
                        "card",
                        vec![k::div_text(
                            "field-hint",
                            "No media files recorded for subtitle management.".to_string(),
                        )],
                    );
                }
                let mut cards: Vec<AnyView> = files
                    .iter()
                    .map(|f| {
                        let fid = s_field(f, &["media_file_id"]).to_string();
                        let fpath = s_field(f, &["path"]).to_string();
                        let tracks = arr_field(f, &["tracks", "sidecar_tracks"]).to_vec();
                        let embedded = arr_field(f, &["embedded_tracks"]).len();
                        let missing: String = arr_field(f, &["missing_slots"])
                            .iter()
                            .map(|ms| {
                                let ml = s_field(ms, &["lang"]);
                                if b_field(ms, &["is_upgrade"]) {
                                    format!("Upgrade:{ml}")
                                } else {
                                    format!("Missing:{ml}")
                                }
                            })
                            .collect::<Vec<_>>()
                            .join(" · ");
                        let summary = format!(
                            "{embedded} embedded · {} sidecar{}",
                            tracks.len(),
                            if missing.is_empty() {
                                String::new()
                            } else {
                                format!(" · {missing}")
                            }
                        );
                        let fid_s = fid.clone();
                        let tracks_view = if tracks.is_empty() {
                            k::div_text("field-hint", "No sidecar subtitle tracks stored.".to_string())
                        } else {
                            let rows: Vec<Vec<AnyView>> = tracks
                                .into_iter()
                                .map(|t| {
                                    let tid = s_field(&t, &["id"]).to_string();
                                    let tpath = s_field(&t, &["path"]).to_string();
                                    let lang = s_field(&t, &["language"]).to_string();
                                    let prov = s_field(&t, &["provider"]).to_string();
                                    let score = i_field(&t, &["score"]);
                                    let synced = b_field(&t, &["synced"]);
                                    let off_ms = i_field(&t, &["sync_offset_ms"]);
                                    let sync_lbl = if synced {
                                        if off_ms != 0 {
                                            format!("Synced ({off_ms}ms)")
                                        } else {
                                            "Synced".to_string()
                                        }
                                    } else {
                                        "Unsynced".to_string()
                                    };
                                    let tid_sy = tid.clone();
                                    let tid_bl = tid.clone();
                                    let tid_dl = tid;
                                    let vp = fpath.clone();
                                    let sp = tpath;
                                    let acts = k::div(
                                        "flex",
                                        vec![
                                            k::btn("btn xs", "Sync", Box::new(move || {
                                                let tid_c = tid_sy.clone();
                                                let body = json!({ "video_path": vp, "sidecar_path": sp });
                                                spawn_local(async move {
                                                    match api_post(&format!("/api/v1/subtitles/tracks/{}/sync", url_encode(&tid_c)), body).await {
                                                        Ok(v) if b_field(&v, &["synced"]) => {
                                                            let off = i_field(&v, &["offset_ms", "sync_offset_ms"]);
                                                            let msg = if off != 0 { format!("Subtitle synced ({off} ms)") } else { "Subtitle synced".to_string() };
                                                            app.toast("ok", msg);
                                                            local_tick.update(|n| *n += 1);
                                                        }
                                                        Ok(v) => {
                                                            let err = s_field(&v, &["error", "message"]);
                                                            app.toast("danger", if err.is_empty() { "Subtitle sync failed" } else { err });
                                                            local_tick.update(|n| *n += 1);
                                                        }
                                                        Err(e) => app.toast("danger", e.to_string()),
                                                    }
                                                });
                                            })),
                                            k::btn("btn xs warning", "Blacklist", Box::new(move || {
                                                spawn_mutation(app, "POST", format!("/api/v1/subtitles/tracks/{}/blacklist", url_encode(&tid_bl)), Some(json!({ "reason": "blacklisted via UI" })), "Subtitle blacklisted", Some(local_tick));
                                            })),
                                            k::btn("btn xs danger", "Delete", Box::new(move || {
                                                spawn_mutation(app, "DELETE", format!("/api/v1/subtitles/tracks/{}", url_encode(&tid_dl)), None, "Subtitle track deleted", Some(local_tick));
                                            })),
                                        ],
                                    );
                                    vec![
                                        k::span("badge", lang),
                                        k::span("", if prov.is_empty() { "sidecar".to_string() } else { prov }),
                                        k::span("mono", if score > 0 { format!("{score}%") } else { "—".to_string() }),
                                        k::span(if synced { "badge ok" } else { "badge info" }, sync_lbl),
                                        acts,
                                    ]
                                })
                                .collect();
                            k::table(&["Lang", "Provider", "Score", "Sync", "Actions"], rows, "")
                        };
                        let head = k::div(
                            "card-head",
                            vec![
                                k::div(
                                    "",
                                    vec![
                                        k::div_text("mono trunc sensitive-text", fpath),
                                        k::div_text("field-hint", summary),
                                    ],
                                ),
                                k::btn_dis(
                                    "btn xs",
                                    "Search File",
                                    Box::new(move || searching.get() || !app.is_module_running("media-subtitles")),
                                    "",
                                    Box::new(move || run_search(Some(fid_s.clone()))),
                                ),
                            ],
                        );
                        k::div("card", vec![head, tracks_view])
                    })
                    .collect();

                let file_opts: Vec<(String, String)> = files
                    .iter()
                    .map(|f| {
                        let fid = s_field(f, &["media_file_id"]).to_string();
                        let p = s_field(f, &["path"]);
                        (fid, p.rsplit('/').next().unwrap_or(p).to_string())
                    })
                    .collect();

                let upload_btn = k::btn_dis(
                    "btn sm primary",
                    "Upload Subtitle",
                    Box::new(move || !app.is_module_running("media-subtitles")),
                    "",
                    Box::new(move || {
                        let fid = up_file_id.get_untracked();
                        if fid.is_empty() {
                            app.toast("warn", "Select a target media file");
                            return;
                        }
                        let Some(inp) = file_input_ref.get() else {
                            app.toast("warn", "Select a subtitle file first");
                            return;
                        };
                        let Some(file) = inp.files().and_then(|fl| fl.get(0)) else {
                            app.toast("warn", "Select a subtitle file first");
                            return;
                        };
                        let Ok(form) = web_sys::FormData::new() else {
                            app.toast("danger", "Failed to build FormData");
                            return;
                        };
                        let lang = up_lang.get_untracked();
                        let lang = if lang.trim().is_empty() {
                            "en"
                        } else {
                            lang.trim()
                        };
                        let _ = form.append_with_blob_and_filename("file", &file, &file.name());
                        let _ = form.append_with_str("lang", lang);
                        let _ = form.append_with_str(
                            "forced",
                            if up_forced.get_untracked() {
                                "true"
                            } else {
                                "false"
                            },
                        );
                        let _ = form.append_with_str(
                            "hi",
                            if up_hi.get_untracked() {
                                "true"
                            } else {
                                "false"
                            },
                        );
                        spawn_local(async move {
                            match api_post_form(
                                &format!("/api/v1/subtitles/files/{}/upload", url_encode(&fid)),
                                &form,
                            )
                            .await
                            {
                                Ok(_) => {
                                    inp.set_value("");
                                    app.toast("ok", "Subtitle uploaded");
                                    local_tick.update(|n| *n += 1);
                                }
                                Err(e) => app.toast("danger", e.to_string()),
                            }
                        });
                    }),
                );

                cards.push(k::div(
                    "card",
                    vec![
                        k::div_text("card-title", "Upload Sidecar Subtitle (.srt / .ass / .vtt)".to_string()),
                        k::div(
                            "flex wrap",
                            vec![
                                k::select_dyn(up_file_id, file_opts),
                                k::input("", "text", "en", up_lang),
                                k::check("Forced", up_forced),
                                k::check("HI", up_hi),
                            ],
                        ),
                        k::div(
                            "flex wrap",
                            vec![
                                view! { <input type="file" accept=".srt,.ass,.ssa,.vtt,.sub" node_ref=file_input_ref /> }.into_any(),
                                upload_btn,
                            ],
                        ),
                    ],
                ));
                k::div("stack", cards)
            })),
        ],
    )
}

#[component]
fn InteractiveSearchModal() -> impl IntoView {
    let app = expect_context::<AppState>();
    let results = RwSignal::new(Vec::<Value>::new());
    let loading = RwSignal::new(false);
    let filter_mode = RwSignal::new("all".to_string());

    Effect::new(move |_| {
        if let Some(t) = app.isearch_target.get() {
            loading.set(true);
            results.set(Vec::new());
            let id = t.item_id.clone();
            let query = t.query.clone();
            let node_id = t.node_id.clone();
            spawn_local(async move {
                let payload = json!({ "query": query, "node_id": node_id });
                let res = api_post(
                    &format!("/api/v1/library/{}/search", url_encode(&id)),
                    payload,
                )
                .await;
                loading.set(false);
                match res {
                    Ok(v) => {
                        let list = if let Some(arr) = v.as_array() {
                            arr.clone()
                        } else {
                            arr_field(&v, &["results", "candidates", "releases"]).to_vec()
                        };
                        results.set(list);
                    }
                    Err(e) => app.toast("danger", format!("Search failed: {e}")),
                }
            });
        }
    });

    view! {
        <Show when=move || app.isearch_target.get().is_some()>
            {move || {
                let target = app.isearch_target.get().unwrap();
                let item_id = StoredValue::new(target.item_id.clone());
                view! {
                    <div class="backdrop" on:click=move |_| app.isearch_target.set(None)>
                        <div class="modal-card wide" role="dialog" aria-modal="true" on:click=move |ev| ev.stop_propagation()>
                            <div class="modal-head">
                                <div>
                                    <h3>{format!("Interactive Search — {}", target.title)}</h3>
                                    <div class="card-sub">"Exact quality parsing, custom-format scoring & rejection reasons"</div>
                                </div>
                                <button class="btn sm" type="button" on:click=move |_| app.isearch_target.set(None)>"Close"</button>
                            </div>
                            <div class="modal-body">
                                <div class="chip-bar">
                                    {["all", "approved", "rejected"].into_iter().map(|m| {
                                        let m_s = m.to_string();
                                        let m_cmp = m_s.clone();
                                        let lbl = match m { "approved" => "Approved Only", "rejected" => "Rejected Only", _ => "All Releases" };
                                        view! {
                                            <button
                                                class=move || if filter_mode.get() == m_cmp { "chip active" } else { "chip" }
                                                type="button"
                                                on:click=move |_| filter_mode.set(m_s.clone())
                                            >{lbl}</button>
                                        }
                                    }).collect_view()}
                                </div>

                                <Show when=move || loading.get()>
                                    <div class="skeleton" style="height:140px;"></div>
                                </Show>

                                <Show when=move || !loading.get()>
                                    {move || {
                                        let fm = filter_mode.get();
                                        let rows: Vec<Value> = results.get().into_iter().filter(|r| {
                                            let rejected = !arr_field(r, &["rejections"]).is_empty() || b_field(r, &["rejected"]);
                                            match fm.as_str() {
                                                "approved" => !rejected,
                                                "rejected" => rejected,
                                                _ => true,
                                            }
                                        }).collect();
                                        if rows.is_empty() {
                                            return view! { <div class="empty-state">"No releases matched."</div> }.into_any();
                                        }
                                        view! {
                                            <div class="table-wrap" style="max-height:480px;">
                                                <table>
                                                    <thead><tr><th>"Decision"</th><th>"Release"</th><th>"Quality"</th><th>"Score"</th><th>"Indexer / Size"</th><th>"Action"</th></tr></thead>
                                                    <tbody>
                                                        {rows.into_iter().map(|r| {
                                                            let r_title = s_field(&r, &["title", "release_title"]).to_string();
                                                            let rejs = arr_field(&r, &["rejections"]).iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(", ");
                                                            let approved = rejs.is_empty() && !b_field(&r, &["rejected"]);
                                                            let qual = s_field(&r, &["quality_name", "quality"]).to_string();
                                                            let score = i_field(&r, &["custom_format_score", "score"]);
                                                            let idx = s_field(&r, &["indexer", "indexer_name"]).to_string();
                                                            let sz = fmt_bytes(i_field(&r, &["size_bytes", "size"]).max(0) as u64);
                                                            let id_g = item_id.get_value();
                                                            let cand = r.clone();
                                                            view! {
                                                                <tr>
                                                                    <td>
                                                                        <StatusBadge
                                                                            tone=if approved { "ok" } else { "danger" }
                                                                            label=if approved { "Approved".to_string() } else { "Rejected".to_string() }
                                                                        />
                                                                    </td>
                                                                    <td>
                                                                        <div class="sensitive-text" style="font-weight:600;">{r_title}</div>
                                                                        {(!rejs.is_empty()).then(|| view! { <div class="field-hint" style="color:var(--danger-fg);">{rejs}</div> })}
                                                                    </td>
                                                                    <td><span class="badge">{qual}</span></td>
                                                                    <td class="mono">{score.to_string()}</td>
                                                                    <td class="mono">{format!("{idx} · {sz}")}</td>
                                                                    <td>
                                                                        <button
                                                                            class=if approved { "btn xs primary" } else { "btn xs warning" }
                                                                            type="button"
                                                                            on:click=move |_| {
                                                                                let id_p = id_g.clone();
                                                                                let c = cand.clone();
                                                                                spawn_local(async move {
                                                                                    match api_post(&format!("/api/v1/library/{}/grab", url_encode(&id_p)), json!({ "candidate": c, "force": !approved })).await {
                                                                                        Ok(_) => app.toast("ok", "Release grabbed & queued"),
                                                                                        Err(e) => app.toast("danger", format!("Grab failed: {e}")),
                                                                                    }
                                                                                });
                                                                            }
                                                                        >
                                                                            {if approved { "Grab" } else { "Force Grab" }}
                                                                        </button>
                                                                    </td>
                                                                </tr>
                                                            }
                                                        }).collect_view()}
                                                    </tbody>
                                                </table>
                                            </div>
                                        }.into_any()
                                    }}
                                </Show>
                            </div>
                        </div>
                    </div>
                }
            }}
        </Show>
    }
}

#[component]
fn HelpAssistantModal() -> impl IntoView {
    let app = expect_context::<AppState>();
    let status = RwSignal::new(Value::Null);
    let note = RwSignal::new(String::new());
    let output = RwSignal::new(String::new());
    let busy = RwSignal::new(false);

    Effect::new(move |_| {
        if app.help_ctx.get().is_some() {
            output.set(String::new());
            spawn_local(async move {
                if let Ok(v) = api_get("/api/v1/assistant/status").await {
                    status.set(v);
                }
            });
        }
    });

    view! {
        <Show when=move || app.help_ctx.get().is_some()>
            {move || {
                let ctx = app.help_ctx.get().unwrap();
                let topic = ctx.topic.clone();
                let summary = ctx.summary.clone();
                let topic_d = topic.clone();
                let topic_r = topic.clone();
                let topic_tv = topic.clone();

                view! {
                    <div class="backdrop" on:click=move |_| app.help_ctx.set(None)>
                        <div class="modal-card narrow" role="dialog" aria-modal="true" on:click=move |ev| ev.stop_propagation()>
                            <div class="modal-head">
                                <div>
                                    <h3>{format!("Help & AI Assistant — {topic}")}</h3>
                                    <div class="card-sub">"Contextual diagnostics & remediation"</div>
                                </div>
                                <button class="btn sm" type="button" on:click=move |_| app.help_ctx.set(None)>"Close"</button>
                            </div>
                            <div class="modal-body">
                                <div class="subbox">{summary}</div>
                                <div class="field-hint">
                                    {move || {
                                        let st = status.get();
                                        let ready = b_field(&st, &["ready", "active_ready"]);
                                        let backend = s_field(&st, &["active_backend", "backend"]);
                                        if st.is_null() { "Checking assistant status...".to_string() }
                                        else { format!("Sidecar: {backend} · ready={ready}") }
                                    }}
                                </div>
                                <input
                                    type="text"
                                    placeholder="Optional question or diagnostic note..."
                                    prop:value=move || note.get()
                                    on:input=move |ev| note.set(event_target_value(&ev))
                                />
                                <div class="flex wrap">
                                    <button
                                        class="btn primary"
                                        type="button"
                                        disabled=move || busy.get()
                                        on:click=move |_| {
                                            busy.set(true);
                                            let t = topic_d.clone();
                                            let n = note.get_untracked();
                                            spawn_local(async move {
                                                let res = api_post("/api/v1/assistant/diagnose", json!({ "topic": t, "note": n })).await;
                                                busy.set(false);
                                                match res {
                                                    Ok(v) => output.set(serde_json::to_string_pretty(&v).unwrap_or_default()),
                                                    Err(e) => output.set(format!("Error: {e}")),
                                                }
                                            });
                                        }
                                    >"Diagnose with AI"</button>
                                    <button
                                        class="btn"
                                        type="button"
                                        disabled=move || busy.get()
                                        on:click=move |_| {
                                            busy.set(true);
                                            let t = topic_r.clone();
                                            let n = note.get_untracked();
                                            spawn_local(async move {
                                                let res = api_post("/api/v1/assistant/repair", json!({ "topic": t, "note": n })).await;
                                                busy.set(false);
                                                match res {
                                                    Ok(v) => output.set(serde_json::to_string_pretty(&v).unwrap_or_default()),
                                                    Err(e) => output.set(format!("Error: {e}")),
                                                }
                                            });
                                        }
                                    >"Propose Fix + TV Alert"</button>
                                    <button
                                        class="btn"
                                        type="button"
                                        on:click=move |_| {
                                            let t = topic_tv.clone();
                                            let n = note.get_untracked();
                                            spawn_local(async move {
                                                let _ = api_post("/api/v1/tv-alerts", json!({ "title": t, "message": n })).await;
                                                app.toast("ok", "TV Alert sent");
                                            });
                                        }
                                    >"Send TV Alert"</button>
                                </div>
                                {move || (!output.get().is_empty()).then(|| view! {
                                    <pre class="code-block">{output.get()}</pre>
                                })}
                            </div>
                        </div>
                    </div>
                }
            }}
        </Show>
    }
}

pub(crate) fn incident_str<'a>(inc: &'a Value, key: &str) -> &'a str {
    let top = s_field(inc, &[key]);
    if !top.is_empty() {
        return top;
    }
    inc.get("repair").map(|r| s_field(r, &[key])).unwrap_or("")
}

pub(crate) fn incident_pr_number(inc: &Value, pr_url: &str) -> i64 {
    let top = i_field(inc, &["pr_number"]);
    if top > 0 {
        return top;
    }
    let rep = inc
        .get("repair")
        .map(|r| i_field(r, &["pr_number"]))
        .unwrap_or(0);
    if rep > 0 {
        return rep;
    }
    if let Some((_, tail)) = pr_url.rsplit_once("/pull/") {
        let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(n) = digits.parse::<i64>() {
            if n > 0 {
                return n;
            }
        }
    }
    0
}

pub(crate) fn incident_has_pr(inc: &Value) -> (String, i64, bool) {
    let pr_url = incident_str(inc, "pr_url").to_string();
    let pr_number = incident_pr_number(inc, &pr_url);
    let has_pr = !pr_url.is_empty() || pr_number > 0;
    (pr_url, pr_number, has_pr)
}

pub(crate) fn is_reviewable_pr(status: &str, has_pr: bool) -> bool {
    has_pr
        && matches!(
            status,
            "pr_open" | "verifying" | "verified_pass" | "verified_fail" | "remediated"
        )
}

#[component]
fn PrMergeModal() -> impl IntoView {
    let app = expect_context::<AppState>();
    let busy = RwSignal::new(false);
    let ack = RwSignal::new(false);
    let phrase = RwSignal::new(String::new());

    Effect::new(move |_| {
        if app.pr_merge_target.get().is_some() {
            ack.set(false);
            phrase.set(String::new());
            busy.set(false);
        }
    });

    view! {
        {move || app.pr_merge_target.get().map(|inc| {
            let id = s_field(&inc, &["id"]).to_string();
            let title = s_field(&inc, &["title", "summary", "error"]).to_string();
            let status = s_field(&inc, &["status"]).to_string();
            let branch = {
                let b = incident_str(&inc, "pr_branch");
                if b.is_empty() { incident_str(&inc, "branch").to_string() } else { b.to_string() }
            };
            let (pr_url, pr_number, has_pr) = incident_has_pr(&inc);
            let safe_pr_url = safe_http_url(&pr_url);
            let head_sha = incident_str(&inc, "head_sha").to_string();
            let blast_radius = incident_str(&inc, "blast_radius").to_string();
            let ver = inc.get("verification");
            let ver_status = ver.map(|v| s_field(v, &["status"])).unwrap_or("").to_string();
            let ver_summary = ver.map(|v| s_field(v, &["summary"])).unwrap_or("").to_string();
            let root_cause = inc
                .get("verdict")
                .map(|v| s_field(v, &["root_cause"]))
                .unwrap_or("")
                .to_string();

            let reviewable = is_reviewable_pr(&status, has_pr);
            let modal_title = if reviewable {
                "Review & Merge Remediation PR"
            } else {
                "Incident Diagnosis & Details"
            };
            let status_badge_cls = match status.as_str() {
                "verified_pass" | "pr_merged" | "deployed" | "resolved" => "badge ok",
                "pr_open" | "verifying" | "queued" | "researching" | "remediating" => "badge info",
                "failed" | "verified_fail" => "badge danger",
                _ => "badge warn",
            };
            let status_lbl = if status == "pr_merged" {
                "Merged · awaiting deploy".to_string()
            } else {
                format!("Status: {status}")
            };
            let blast_cls = match blast_radius.as_str() {
                "high" => "badge danger",
                "medium" => "badge warn",
                _ => "badge info",
            };

            let can_retry = matches!(
                status.as_str(),
                "diagnosed" | "failed" | "verified_fail" | "needs_repo_auth"
            );
            let can_merge = has_pr && status == "verified_pass" && !head_sha.is_empty();
            let high_blast = can_merge && blast_radius == "high" && pr_number > 0;
            let expected_phrase = format!("merge #{pr_number}");
            let expected_for_btn = expected_phrase.clone();
            let wait_hint = if status == "pr_merged" {
                Some("PR merged; awaiting NAS build & deploy.")
            } else if has_pr && !can_merge {
                Some("Awaiting Mac PR verifier pass attestation before merge.")
            } else {
                None
            };

            let id_retry = id.clone();
            let id_merge = id;
            let sha_merge = head_sha;

            view! {
                <div
                    class="backdrop confirm-layer"
                    on:click=move |_| {
                        if !busy.get_untracked() {
                            app.pr_merge_target.set(None);
                        }
                    }
                >
                    <div class="modal-card narrow" role="dialog" aria-modal="true" on:click=move |ev| ev.stop_propagation()>
                        <div class="modal-head">
                            <div>
                                <h3>{modal_title}</h3>
                                {(!branch.is_empty()).then(|| view! { <div class="card-sub">{branch}</div> })}
                            </div>
                            <button class="btn sm" type="button" on:click=move |_| app.pr_merge_target.set(None)>"Close"</button>
                        </div>
                        <div class="modal-body">
                            <div class="subbox stack">
                                {(!title.is_empty()).then(|| view! { <strong>{title}</strong> })}
                                <div class="flex wrap">
                                    <span class=status_badge_cls>{status_lbl}</span>
                                    {(!blast_radius.is_empty()).then(|| view! {
                                        <span class=blast_cls>{format!("Blast: {blast_radius}")}</span>
                                    })}
                                    {(!ver_status.is_empty()).then(|| view! {
                                        <span class="badge mono">{format!("Verifier: {ver_status}")}</span>
                                    })}
                                    {safe_pr_url.map(|url| view! {
                                        <a class="btn xs" href=url target="_blank" rel="noopener noreferrer">"Open PR"</a>
                                    })}
                                </div>
                                {(!root_cause.is_empty()).then(|| view! {
                                    <div class="field-hint">{format!("Root cause: {root_cause}")}</div>
                                })}
                                {(!ver_summary.is_empty()).then(|| view! {
                                    <div class="field-hint">{format!("Verification: {ver_summary}")}</div>
                                })}
                            </div>
                            <StructuredData value=inc />
                            {wait_hint.map(|hint| view! {
                                <div class="banner info"><span>{hint}</span></div>
                            })}
                            {can_merge.then(|| view! {
                                <div class="stack">
                                    <label class="check-row">
                                        <input
                                            type="checkbox"
                                            prop:checked=move || ack.get()
                                            on:change=move |ev| ack.set(event_target_checked(&ev))
                                        />
                                        <span>"Confirm verification & blast-radius review before merging"</span>
                                    </label>
                                    {high_blast.then(|| view! {
                                        <div class="field">
                                            <label class="field-label">{format!("High blast-radius guard — type \"{expected_phrase}\" to confirm")}</label>
                                            <input
                                                type="text"
                                                placeholder=expected_phrase
                                                prop:value=move || phrase.get()
                                                on:input=move |ev| phrase.set(event_target_value(&ev))
                                            />
                                        </div>
                                    })}
                                </div>
                            })}
                        </div>
                        {(can_retry || can_merge).then(|| view! {
                            <div class="modal-foot">
                                {can_retry.then(|| {
                                    let id_r = id_retry.clone();
                                    view! {
                                        <button
                                            class="btn"
                                            type="button"
                                            disabled=move || busy.get()
                                            on:click=move |_| {
                                                busy.set(true);
                                                let id_p = id_r.clone();
                                                spawn_local(async move {
                                                    let res = api_post("/api/v1/assistant/incidents/retry", json!({ "id": id_p })).await;
                                                    busy.set(false);
                                                    match res {
                                                        Ok(_) => {
                                                            app.pr_merge_target.set(None);
                                                            app.toast("ok", "Auto-repair queued");
                                                            app.trigger_refresh();
                                                        }
                                                        Err(e) => app.toast("danger", e.to_string()),
                                                    }
                                                });
                                            }
                                        >"Retry Auto-Repair"</button>
                                    }
                                })}
                                {can_merge.then(|| {
                                    let id_m = id_merge.clone();
                                    let sha_m = sha_merge.clone();
                                    let exp = expected_for_btn.clone();
                                    view! {
                                        <button
                                            class="btn primary"
                                            type="button"
                                            disabled=move || !ack.get() || busy.get() || (high_blast && phrase.get().trim() != exp)
                                            on:click=move |_| {
                                                busy.set(true);
                                                let id_p = id_m.clone();
                                                let sha_p = sha_m.clone();
                                                let phrase_val = phrase.get_untracked().trim().to_string();
                                                spawn_local(async move {
                                                    let mut body = json!({ "head_sha": sha_p });
                                                    if !phrase_val.is_empty() {
                                                        body["confirm_phrase"] = json!(phrase_val);
                                                    }
                                                    let res = api_post(&format!("/api/v1/assistant/incidents/{}/merge", url_encode(&id_p)), body).await;
                                                    busy.set(false);
                                                    match res {
                                                        Ok(_) => {
                                                            app.pr_merge_target.set(None);
                                                            app.toast("ok", "PR merged");
                                                            app.trigger_refresh();
                                                        }
                                                        Err(e) => app.toast("danger", e.to_string()),
                                                    }
                                                });
                                            }
                                        >"Approve & Merge"</button>
                                    }
                                })}
                            </div>
                        })}
                    </div>
                </div>
            }
        })}
    }
}

#[component]
fn UnifiedDeleteModal() -> impl IntoView {
    let app = expect_context::<AppState>();
    let preview = RwSignal::new(Value::Null);
    let delete_files = RwSignal::new(false);
    let add_exclusion = RwSignal::new(false);
    let ack = RwSignal::new(false);
    let busy = RwSignal::new(false);

    Effect::new(move |_| {
        if let Some(target) = app.delete_target.get() {
            delete_files.set(false);
            add_exclusion.set(false);
            ack.set(false);
            preview.set(Value::Null);
            if target.ids.len() == 1 {
                let id = target.ids[0].clone();
                spawn_local(async move {
                    if let Ok(v) = api_get(&format!(
                        "/api/v1/library/{}/delete-preview",
                        url_encode(&id)
                    ))
                    .await
                    {
                        preview.set(v);
                    }
                });
            }
        }
    });

    view! {
        <Show when=move || app.delete_target.get().is_some()>
            {move || {
                let target = app.delete_target.get().unwrap();
                let ids = target.ids.clone();
                let label = target.label.clone();

                view! {
                    <div class="backdrop confirm-layer" on:click=move |_| app.delete_target.set(None)>
                        <div class="modal-card narrow" role="dialog" aria-modal="true" on:click=move |ev| ev.stop_propagation()>
                            <div class="modal-head">
                                <div>
                                    <h3>{format!("Delete — {label}")}</h3>
                                    <div class="card-sub">{format!("{} catalog item(s) selected", ids.len())}</div>
                                </div>
                                <button class="btn sm" type="button" on:click=move |_| app.delete_target.set(None)>"Close"</button>
                            </div>
                            <div class="modal-body">
                                {move || {
                                    let p = preview.get();
                                    if p.is_null() {
                                        view! { <div class="subbox field-hint">"Catalog removal preserves disk files unless checked below. Hardlinked seeding files are always checked for HnR/nlink safety."</div> }.into_any()
                                    } else {
                                        view! { <StructuredData value=p /> }.into_any()
                                    }
                                }}
                                <label class="check-row">
                                    <input
                                        type="checkbox"
                                        prop:checked=move || delete_files.get()
                                        on:change=move |ev| delete_files.set(event_target_checked(&ev))
                                    />
                                    <span>"Also delete linked media files on disk (respects HnR/hardlink safety)"</span>
                                </label>
                                <label class="check-row">
                                    <input
                                        type="checkbox"
                                        prop:checked=move || add_exclusion.get()
                                        on:change=move |ev| add_exclusion.set(event_target_checked(&ev))
                                    />
                                    <span>"Add to import exclusion list"</span>
                                </label>
                                <label class="check-row">
                                    <input
                                        type="checkbox"
                                        prop:checked=move || ack.get()
                                        on:change=move |ev| ack.set(event_target_checked(&ev))
                                    />
                                    <span>"Confirm permanent removal from Monarr library"</span>
                                </label>
                            </div>
                            <div class="modal-foot">
                                <button class="btn" type="button" on:click=move |_| app.delete_target.set(None)>"Cancel"</button>
                                <button
                                    class="btn danger"
                                    type="button"
                                    disabled=move || !ack.get() || busy.get()
                                    on:click=move |_| {
                                        busy.set(true);
                                        let ids_c = ids.clone();
                                        let df = delete_files.get_untracked();
                                        let ex = add_exclusion.get_untracked();
                                        spawn_local(async move {
                                            let res = if ids_c.len() == 1 {
                                                api_delete(&format!("/api/v1/library/{}?delete_files={df}&add_exclusion={ex}", url_encode(&ids_c[0]))).await
                                            } else {
                                                api_post("/api/v1/library/bulk-delete", json!({ "ids": ids_c, "delete_files": df, "add_exclusion": ex })).await
                                            };
                                            busy.set(false);
                                            match res {
                                                Ok(_) => {
                                                    app.delete_target.set(None);
                                                    app.detail_target.set(None);
                                                    app.toast("ok", "Deleted from library");
                                                    app.trigger_refresh();
                                                }
                                                Err(e) => app.toast("danger", format!("Delete failed: {e}")),
                                            }
                                        });
                                    }
                                >"Delete Permanently"</button>
                            </div>
                        </div>
                    </div>
                }
            }}
        </Show>
    }
}

#[component]
fn TransferRemoveModal() -> impl IntoView {
    let app = expect_context::<AppState>();
    let delete_policy = RwSignal::new("torrent_only".to_string());
    let ack = RwSignal::new(false);
    let busy = RwSignal::new(false);
    let audit_loading = RwSignal::new(false);
    let audit_matches = RwSignal::new(Vec::<Value>::new());

    Effect::new(move |_| {
        if let Some(target) = app.transfer_remove_target.get() {
            delete_policy.set("torrent_only".to_string());
            ack.set(false);
            audit_matches.set(Vec::new());
            audit_loading.set(true);
            let hashes = target.hashes.clone();
            spawn_local(async move {
                if let Ok(v) = api_get("/api/v1/guardian/audit").await {
                    let entries = arr_field(&v, &["entries", "items", "transfers"]);
                    let matched: Vec<Value> = entries
                        .iter()
                        .filter(|e| {
                            let h = s_field(e, &["info_hash", "hash"]);
                            hashes.iter().any(|t| t.eq_ignore_ascii_case(h))
                        })
                        .cloned()
                        .collect();
                    audit_matches.set(matched);
                }
                audit_loading.set(false);
            });
        }
    });

    view! {
        <Show when=move || app.transfer_remove_target.get().is_some()>
            {move || {
                let target = app.transfer_remove_target.get().unwrap();
                let hashes = target.hashes.clone();
                let label = target.label.clone();
                let tracker = target.tracker.clone();
                let is_private = target.is_private;
                let count = hashes.len();

                view! {
                    <div class="backdrop confirm-layer" on:click=move |_| app.transfer_remove_target.set(None)>
                        <div class="modal-card narrow" role="dialog" aria-modal="true" aria-label="Remove Transfer Confirmation" on:click=move |ev| ev.stop_propagation()>
                            <div class="modal-head">
                                <div style="min-width:0;">
                                    <h3 class="sensitive-text trunc">{format!("Remove Transfer — {label}")}</h3>
                                    <div class="card-sub sensitive-text">
                                        {format!("{count} transfer(s) · {tracker}{}", if is_private { " · Private Tracker" } else { "" })}
                                    </div>
                                </div>
                                <button class="btn sm" type="button" on:click=move |_| app.transfer_remove_target.set(None)>"Close"</button>
                            </div>
                            <div class="modal-body">
                                // Phase 1: Dry-run Hardlink (nlink > 1) & HnR Safety Context
                                {move || {
                                    if audit_loading.get() {
                                        return view! { <div class="subbox field-hint">"Checking HnR obligations & hardlink (nlink > 1) safety..."</div> }.into_any();
                                    }
                                    let rows = audit_matches.get();
                                    let hnr_count = rows
                                        .iter()
                                        .filter(|r| s_field(r, &["classification"]).contains("hn_r"))
                                        .count();
                                    let hardlink_files: i64 = rows
                                        .iter()
                                        .map(|r| i_field(r, &["shared_hardlinks"]).max(0))
                                        .sum();
                                    let hl_torrents = rows
                                        .iter()
                                        .filter(|r| {
                                            i_field(r, &["shared_hardlinks"]) > 0
                                                || s_field(r, &["classification"]).contains("hardlink")
                                        })
                                        .count();
                                    view! {
                                        <div class="stack" style="gap:8px;">
                                            {(hnr_count > 0).then(|| view! {
                                                <div class="banner danger" role="alert">
                                                    <StatusBadge tone="danger" label=format!("HnR Risk ({hnr_count})") />
                                                    <span>"Active Hit-and-Run obligation detected! Removing before meeting seed time/ratio may incur tracker penalties."</span>
                                                </div>
                                            })}
                                            {(hardlink_files > 0 || hl_torrents > 0).then(|| view! {
                                                <div class="banner warn" role="status">
                                                    <StatusBadge tone="warn" label=format!("Hardlinks nlink > 1 ({hardlink_files} files)") />
                                                    <span>"Shared library / cross-seed hardlinks detected. safe_hardlink preserves shared inodes (nlink > 1); torrent_only leaves all disk files untouched."</span>
                                                </div>
                                            })}
                                            {(!rows.is_empty()).then(|| view! {
                                                <div class="subbox stack" style="gap:4px;">
                                                    <div class="field-label">"Guardian Safety Verdict"</div>
                                                    {rows.into_iter().take(6).map(|r| {
                                                        let nm = s_field(&r, &["name"]).to_string();
                                                        let cls = s_field(&r, &["classification"]).to_string();
                                                        let reason = s_field(&r, &["reason"]).to_string();
                                                        let hl = i_field(&r, &["shared_hardlinks"]).max(0);
                                                        let tone = if cls.contains("hn_r") { "danger" } else if cls.contains("hardlink") || hl > 0 { "warn" } else if cls.contains("eligible") { "ok" } else { "info" };
                                                        view! {
                                                            <div class="row" style="font-size:12px;">
                                                                <span class="sensitive-text trunc" style="flex:1;">{nm}</span>
                                                                <StatusBadge tone=tone label=format!("{cls} · nlink>1: {hl}") />
                                                            </div>
                                                            {(!reason.is_empty()).then(|| view! { <div class="field-hint sensitive-text">{reason}</div> })}
                                                        }
                                                    }).collect_view()}
                                                </div>
                                            })}
                                            {(hnr_count == 0 && hardlink_files == 0 && hl_torrents == 0).then(|| view! {
                                                <div class="subbox field-hint">"No active HnR lock or shared hardlink (nlink > 1) conflicts reported. Default policy keeps all files on disk."</div>
                                            })}
                                        </div>
                                    }.into_any()
                                }}

                                // Explicit Policy Radio Choice
                                <div class="subbox stack" style="gap:8px;">
                                    <div class="field-label">"Delete Policy"</div>
                                    <label class="check-row">
                                        <input
                                            type="radio"
                                            name="transfer_remove_policy"
                                            value="torrent_only"
                                            prop:checked=move || delete_policy.get() == "torrent_only"
                                            on:change=move |_| delete_policy.set("torrent_only".to_string())
                                        />
                                        <span><strong>"Remove torrent only — keep disk files"</strong>" (torrent_only · default)"</span>
                                    </label>
                                    <label class="check-row">
                                        <input
                                            type="radio"
                                            name="transfer_remove_policy"
                                            value="safe_hardlink"
                                            prop:checked=move || delete_policy.get() == "safe_hardlink"
                                            on:change=move |_| delete_policy.set("safe_hardlink".to_string())
                                        />
                                        <span><strong>"Remove torrent + unshared files"</strong>" (safe_hardlink — preserves nlink > 1 inodes)"</span>
                                    </label>
                                </div>

                                // Phase 2 Confirm Gate
                                <label class="check-row">
                                    <input
                                        type="checkbox"
                                        prop:checked=move || ack.get()
                                        on:change=move |ev| ack.set(event_target_checked(&ev))
                                    />
                                    <span>
                                        {move || format!(
                                            "Phase-2 Confirm: remove {count} transfer(s) using policy '{}'",
                                            delete_policy.get()
                                        )}
                                    </span>
                                </label>
                            </div>
                            <div class="modal-foot">
                                <button class="btn" type="button" on:click=move |_| app.transfer_remove_target.set(None)>"Cancel"</button>
                                <button
                                    class="btn danger"
                                    type="button"
                                    disabled=move || !ack.get() || busy.get() || audit_loading.get()
                                    on:click=move |_| {
                                        busy.set(true);
                                        let list = hashes.clone();
                                        let pol = delete_policy.get_untracked();
                                        spawn_local(async move {
                                            let mut ok = 0usize;
                                            let mut first_err: Option<String> = None;
                                            for h in &list {
                                                match api_post(
                                                    &format!("/api/v1/transfers/{}/control", url_encode(h)),
                                                    json!({ "action": "remove", "delete_policy": pol }),
                                                ).await {
                                                    Ok(_) => ok += 1,
                                                    Err(e) => {
                                                        if first_err.is_none() {
                                                            first_err = Some(e.to_string());
                                                        }
                                                    }
                                                }
                                            }
                                            busy.set(false);
                                            if let Some(err) = first_err {
                                                app.toast("danger", format!("Removed {ok}/{}; error: {err}", list.len()));
                                            } else {
                                                app.transfer_remove_target.set(None);
                                                app.escape_tick.update(|n| *n += 1);
                                                app.toast("ok", format!("Removed {ok} transfer(s) ({pol})"));
                                            }
                                            app.trigger_refresh();
                                        });
                                    }
                                >"Remove Transfer"</button>
                            </div>
                        </div>
                    </div>
                }
            }}
        </Show>
    }
}
