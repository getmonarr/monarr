use crate::api::{
    api_delete, api_get, api_patch, api_post, arr_field, b_field, fmt_bytes, i_field,
    item_fanart_url, item_poster_url, s_field, url_encode,
};
use crate::components::icons::{Icon, IconKind};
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
                            </div>
                        </aside>
                    </div>
                }
            }}
        </Show>
    }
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

#[component]
fn PrMergeModal() -> impl IntoView {
    let app = expect_context::<AppState>();
    let busy = RwSignal::new(false);
    let ack = RwSignal::new(false);

    view! {
        <Show when=move || app.pr_merge_target.get().is_some()>
            {move || {
                let inc = app.pr_merge_target.get().unwrap();
                ack.set(false);
                let id = s_field(&inc, &["id"]).to_string();
                let title = s_field(&inc, &["title", "summary"]).to_string();
                let branch = s_field(&inc, &["pr_branch", "branch"]).to_string();
                let id_v = id.clone();
                let id_m = id.clone();

                view! {
                    <div class="backdrop confirm-layer" on:click=move |_| app.pr_merge_target.set(None)>
                        <div class="modal-card narrow" role="dialog" aria-modal="true" on:click=move |ev| ev.stop_propagation()>
                            <div class="modal-head">
                                <div>
                                    <h3>"Review & Merge Remediation PR"</h3>
                                    <div class="card-sub">{branch}</div>
                                </div>
                                <button class="btn sm" type="button" on:click=move |_| app.pr_merge_target.set(None)>"Close"</button>
                            </div>
                            <div class="modal-body">
                                <div class="subbox">{title}</div>
                                <StructuredData value=inc />
                                <label class="check-row">
                                    <input
                                        type="checkbox"
                                        prop:checked=move || ack.get()
                                        on:change=move |ev| ack.set(event_target_checked(&ev))
                                    />
                                    <span>"Confirm verification & blast-radius review before merging"</span>
                                </label>
                            </div>
                            <div class="modal-foot">
                                <button
                                    class="btn"
                                    type="button"
                                    disabled=move || busy.get()
                                    on:click=move |_| {
                                        busy.set(true);
                                        let id_p = id_v.clone();
                                        spawn_local(async move {
                                            let res = api_post(&format!("/api/v1/assistant/incidents/{}/verification", url_encode(&id_p)), json!({})).await;
                                            busy.set(false);
                                            match res {
                                                Ok(_) => app.toast("ok", "Verification checked"),
                                                Err(e) => app.toast("danger", e.to_string()),
                                            }
                                        });
                                    }
                                >"Run Verification"</button>
                                <button
                                    class="btn primary"
                                    type="button"
                                    disabled=move || !ack.get() || busy.get()
                                    on:click=move |_| {
                                        busy.set(true);
                                        let id_p = id_m.clone();
                                        spawn_local(async move {
                                            let res = api_post(&format!("/api/v1/assistant/incidents/{}/merge", url_encode(&id_p)), json!({ "confirm": true })).await;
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
                            </div>
                        </div>
                    </div>
                }
            }}
        </Show>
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
