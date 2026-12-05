use crate::api::{
    api_get, api_post, api_put, arr_field, b_field, i_field, item_completion_pct, item_poster_url,
    s_field, url_encode,
};
use crate::components::icons::{Icon, IconKind};
use crate::components::primitives::{
    EmptyState, KpiCard, SensitiveText, StatusBadge, StructuredData,
};
use crate::state::{AppState, DeleteTarget, DetailTarget, LibraryTab, Route};
use leptos::prelude::*;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use wasm_bindgen_futures::spawn_local;

#[component]
pub fn LibraryView(tab: Signal<LibraryTab>) -> impl IntoView {
    let app = expect_context::<AppState>();

    view! {
        <div>
            <div class="subnav-bar">
                <div class="subnav-tabs">
                    {[(LibraryTab::Tv, "Series", IconKind::Tv),
                      (LibraryTab::Movies, "Movies", IconKind::Movie),
                      (LibraryTab::Youtube, "YouTube & Feeds", IconKind::Youtube),
                      (LibraryTab::All, "All Media", IconKind::Library),
                      (LibraryTab::Collections, "Collections & Overlays", IconKind::Sliders)]
                        .into_iter()
                        .map(|(t, lbl, ico)| {
                            view! {
                                <button
                                    class=move || if tab.get() == t { "subnav-tab active" } else { "subnav-tab" }
                                    type="button"
                                    on:click=move |_| app.navigate(Route::Library(t))
                                >
                                    <Icon kind=ico size=15 />
                                    <span>{lbl}</span>
                                </button>
                            }
                        })
                        .collect_view()}
                </div>
            </div>

            {move || match tab.get() {
                LibraryTab::Tv => view! { <CatalogWorkspace kind="tv" /> }.into_any(),
                LibraryTab::Movies => view! { <CatalogWorkspace kind="movie" /> }.into_any(),
                LibraryTab::All => view! { <CatalogWorkspace kind="all" /> }.into_any(),
                LibraryTab::Youtube => view! { <YoutubeWorkspace /> }.into_any(),
                LibraryTab::Collections => view! { <CollectionsWorkspace /> }.into_any(),
            }}
        </div>
    }
}

#[component]
fn CatalogWorkspace(kind: &'static str) -> impl IntoView {
    let app = expect_context::<AppState>();
    let items = RwSignal::new(Vec::<Value>::new());
    let loading = RwSignal::new(true);
    let search = RwSignal::new(String::new());
    let mon_filter = RwSignal::new("all".to_string());
    let kind_filter = RwSignal::new("all".to_string());
    let view_mode = RwSignal::new("posters".to_string());
    let active_letter = RwSignal::new(String::new());
    let mass_edit = RwSignal::new(false);
    let selected = RwSignal::new(BTreeSet::<String>::new());
    let movie_sub = RwSignal::new("movies".to_string()); // movies | collections | discover | exclusions
    let movie_extra = RwSignal::new(Vec::<Value>::new());

    // Add Media Modal
    let add_open = RwSignal::new(false);
    let lookup_q = RwSignal::new(String::new());
    let lookup_results = RwSignal::new(Vec::<Value>::new());
    let manual_title = RwSignal::new(String::new());
    let manual_root = RwSignal::new(String::new());
    let manual_kind = RwSignal::new(if kind == "all" {
        "movie".to_string()
    } else {
        kind.to_string()
    });

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        loading.set(true);
        spawn_local(async move {
            let res = api_get("/api/v1/library").await;
            loading.set(false);
            if let Ok(v) = res {
                let list = if let Some(a) = v.as_array() {
                    a.clone()
                } else {
                    arr_field(&v, &["items", "series", "movies"]).to_vec()
                };
                items.set(list);
            }
        });
    });

    let load_movie_sub = move |sub: &str| {
        movie_sub.set(sub.to_string());
        if sub == "movies" {
            return;
        }
        let ep = match sub {
            "collections" => "/api/v1/movies/collections",
            "discover" => "/api/v1/movies/discover",
            _ => "/api/v1/import-exclusions",
        };
        spawn_local(async move {
            if let Ok(v) = api_get(ep).await {
                let list = if let Some(a) = v.as_array() {
                    a.clone()
                } else {
                    arr_field(&v, &["collections", "items", "results", "exclusions"]).to_vec()
                };
                movie_extra.set(list);
            }
        });
    };

    let filtered = move || -> Vec<Value> {
        let q = search.get().trim().to_lowercase();
        let mf = mon_filter.get();
        let kf = kind_filter.get();
        let let_f = active_letter.get();
        items
            .get()
            .into_iter()
            .filter(|it| {
                let title = s_field(it, &["title"]);
                let it_kind = s_field(it, &["kind", "media_kind"]);
                if kind == "tv" && !it_kind.is_empty() && it_kind != "tv" && it_kind != "series" {
                    return false;
                }
                if kind == "movie"
                    && !it_kind.is_empty()
                    && it_kind != "movie"
                    && it_kind != "movies"
                {
                    return false;
                }
                if kind == "all" && kf != "all" && !it_kind.eq_ignore_ascii_case(&kf) {
                    return false;
                }
                if !q.is_empty() && !title.to_lowercase().contains(&q) {
                    return false;
                }
                let mon = b_field(it, &["monitored"]);
                if mf == "monitored" && !mon {
                    return false;
                }
                if mf == "unmonitored" && mon {
                    return false;
                }
                if !let_f.is_empty() {
                    let first = title.chars().next().unwrap_or('#').to_ascii_uppercase();
                    if let_f == "#" {
                        if first.is_ascii_alphabetic() {
                            return false;
                        }
                    } else if !let_f.starts_with(first) {
                        return false;
                    }
                }
                true
            })
            .collect()
    };

    let available_kinds = move || -> Vec<String> {
        let mut kinds = vec!["all".to_string()];
        if app.is_module_compiled("media-tv") {
            kinds.push("tv".to_string());
        }
        if app.is_module_compiled("media-movies") {
            kinds.push("movie".to_string());
        }
        if app.is_module_compiled("media-feeds") {
            kinds.push("youtube".to_string());
            kinds.push("podcast".to_string());
        }
        if kinds.len() == 1 {
            for k in ["tv", "movie", "youtube", "podcast"] {
                kinds.push(k.to_string());
            }
        }
        let mut extra = BTreeSet::new();
        for it in items.get() {
            let k = s_field(&it, &["kind", "media_kind"])
                .trim()
                .to_ascii_lowercase();
            if !k.is_empty() && !kinds.iter().any(|existing| existing == &k) {
                extra.insert(k);
            }
        }
        kinds.extend(extra);
        kinds
    };

    let available_letters = move || -> BTreeSet<char> {
        let mut set = BTreeSet::new();
        for it in items.get() {
            if let Some(ch) = s_field(&it, &["title"]).chars().next() {
                let up = ch.to_ascii_uppercase();
                set.insert(if up.is_ascii_alphabetic() { up } else { '#' });
            }
        }
        set
    };

    view! {
        <div class="page-wrap">
            <div class="toolbar">
                <div class="toolbar-group">
                    <button class="btn primary sm" type="button" on:click=move |_| add_open.set(true)>
                        <Icon kind=IconKind::Plus size=14 />
                        <span>{if kind == "tv" { "Add Series" } else if kind == "movie" { "Add Movie" } else { "Add Media" }}</span>
                    </button>
                    <button
                        class="btn sm"
                        type="button"
                        on:click=move |_| {
                            let ep = if kind == "movie" { "/api/v1/movies/rss-sync" } else { "/api/v1/tv/rss-sync" };
                            spawn_local(async move {
                                match api_post(ep, json!({})).await {
                                    Ok(_) => app.toast("ok", "RSS sync triggered"),
                                    Err(e) => app.toast("danger", e.to_string()),
                                }
                            });
                        }
                    >"RSS Sync"</button>
                    <button
                        class="btn sm"
                        type="button"
                        on:click=move |_| {
                            spawn_local(async move {
                                match api_post("/api/v1/library/discover", json!({})).await {
                                    Ok(_) => { app.toast("ok", "Filesystem discovery complete"); app.trigger_refresh(); }
                                    Err(e) => app.toast("danger", e.to_string()),
                                }
                            });
                        }
                    >"Discover Disk"</button>
                    <button
                        class="btn sm"
                        type="button"
                        on:click=move |_| {
                            let ep = if kind == "movie" { "/api/v1/movies/refresh-metadata" } else { "/api/v1/tv/refresh-metadata" };
                            spawn_local(async move {
                                match api_post(ep, json!({})).await {
                                    Ok(_) => { app.toast("ok", "Artwork & metadata refreshed"); app.trigger_refresh(); }
                                    Err(e) => app.toast("danger", e.to_string()),
                                }
                            });
                        }
                    >"Refresh Artwork"</button>
                    <button
                        class=move || if mass_edit.get() { "btn sm primary" } else { "btn sm" }
                        type="button"
                        on:click=move |_| {
                            mass_edit.update(|m| *m = !*m);
                            if !mass_edit.get_untracked() {
                                selected.set(BTreeSet::new());
                            }
                        }
                    >"Mass Edit"</button>
                </div>

                <div class="toolbar-group">
                    <input
                        type="search"
                        class="input-sm"
                        placeholder="Filter title..."
                        style="width:200px;"
                        prop:value=move || search.get()
                        on:input=move |ev| search.set(event_target_value(&ev))
                    />
                    <select
                        class="input-sm"
                        on:change=move |ev| mon_filter.set(event_target_value(&ev))
                    >
                        <option value="all">"All Monitoring"</option>
                        <option value="monitored">"Monitored"</option>
                        <option value="unmonitored">"Unmonitored"</option>
                    </select>
                    <div class="segmented">
                        <button class=move || if view_mode.get() == "posters" { "seg-btn active" } else { "seg-btn" } type="button" on:click=move |_| view_mode.set("posters".to_string())>"Posters"</button>
                        <button class=move || if view_mode.get() == "table" { "seg-btn active" } else { "seg-btn" } type="button" on:click=move |_| view_mode.set("table".to_string())>"Table"</button>
                    </div>
                </div>
            </div>

            {(kind == "movie").then(|| view! {
                <div class="segmented">
                    {["movies", "collections", "discover", "exclusions"].into_iter().map(|s| {
                        let ss = s.to_string();
                        let scmp = ss.clone();
                        view! {
                            <button
                                class=move || if movie_sub.get() == scmp { "seg-btn active" } else { "seg-btn" }
                                type="button"
                                on:click=move |_| load_movie_sub(&ss)
                            >{s}</button>
                        }
                    }).collect_view()}
                </div>
            })}

            {(kind == "all").then(|| view! {
                <div class="chip-bar">
                    {move || available_kinds().into_iter().map(|k| {
                        let ks = k.clone();
                        let kcmp = k.clone();
                        view! {
                            <button
                                class=move || if kind_filter.get() == kcmp { "chip active" } else { "chip" }
                                type="button"
                                on:click=move |_| kind_filter.set(ks.clone())
                            >{k}</button>
                        }
                    }).collect_view()}
                </div>
            })}

            <Show when=move || kind == "movie" && movie_sub.get() != "movies">
                <div class="card">
                    <div class="card-title">{move || format!("Movies — {}", movie_sub.get())}</div>
                    <div class="auto-grid">
                        {move || movie_extra.get().into_iter().map(|x| {
                            let t = s_field(&x, &["title", "name"]).to_string();
                            let sub = s_field(&x, &["overview", "reason", "status"]).to_string();
                            view! {
                                <div class="subbox">
                                    <div style="font-weight:600;">{t}</div>
                                    <div class="field-hint">{sub}</div>
                                </div>
                            }
                        }).collect_view()}
                    </div>
                </div>
            </Show>

            <Show when=move || kind != "movie" || movie_sub.get() == "movies">
                <Show when=move || loading.get()>
                    <div class="skeleton" style="height:220px;"></div>
                </Show>

                <Show when=move || !loading.get()>
                    {move || {
                        let list = filtered();
                        if list.is_empty() {
                            return view! { <EmptyState title="No matching media items".to_string() detail="Try clearing filters or click Add to add new titles.".to_string() /> }.into_any();
                        }

                        let letters = available_letters();
                        let main_view = if view_mode.get() == "table" {
                            view! {
                                <div class="table-wrap">
                                    <table>
                                        <thead><tr><th>"Title"</th><th>"Kind"</th><th>"Year"</th><th>"Monitored"</th><th>"Progress"</th><th>"Profile"</th></tr></thead>
                                        <tbody>
                                            {list.into_iter().map(|it| {
                                                let id = s_field(&it, &["id"]).to_string();
                                                let title = s_field(&it, &["title"]).to_string();
                                                let k = s_field(&it, &["kind", "media_kind"]).to_string();
                                                let yr = i_field(&it, &["year"]);
                                                let mon = b_field(&it, &["monitored"]);
                                                let qp = s_field(&it, &["quality_profile"]).to_string();
                                                let pct = item_completion_pct(&it);
                                                let id_c = id.clone();
                                                view! {
                                                    <tr class="clickable" on:click=move |_| app.detail_target.set(Some(DetailTarget { item_id: id_c.clone(), initial_tab: "overview".to_string() }))>
                                                        <td><SensitiveText text=title /></td>
                                                        <td><span class="badge">{k}</span></td>
                                                        <td class="mono">{yr.to_string()}</td>
                                                        <td><StatusBadge tone=if mon { "ok" } else { "info" } label=if mon { "Yes".to_string() } else { "No".to_string() } /></td>
                                                        <td class="mono">{format!("{pct:.0}%")}</td>
                                                        <td>{qp}</td>
                                                    </tr>
                                                }
                                            }).collect_view()}
                                        </tbody>
                                    </table>
                                </div>
                            }.into_any()
                        } else {
                            view! {
                                <div class="poster-grid">
                                    {list.into_iter().map(|it| {
                                        let id = s_field(&it, &["id"]).to_string();
                                        let title = s_field(&it, &["title"]).to_string();
                                        let yr = i_field(&it, &["year"]);
                                        let poster = item_poster_url(&it);
                                        let mon = b_field(&it, &["monitored"]);
                                        let pct = item_completion_pct(&it);
                                        let is_sel = selected.get().contains(&id);
                                        let id_open = id.clone();
                                        let id_chk = id.clone();
                                        let card_cls = if is_sel { "poster-card selected" } else { "poster-card" };
                                        view! {
                                            <div class=card_cls on:click=move |_| {
                                                if mass_edit.get_untracked() {
                                                    selected.update(|s| {
                                                        if s.contains(&id_chk) { s.remove(&id_chk); } else { s.insert(id_chk.clone()); }
                                                    });
                                                } else {
                                                    app.detail_target.set(Some(DetailTarget { item_id: id_open.clone(), initial_tab: "overview".to_string() }));
                                                }
                                            }>
                                                <div class="poster-art">
                                                    {if poster.is_empty() {
                                                        view! { <div class="poster-fallback sensitive-text">{title.clone()}</div> }.into_any()
                                                    } else {
                                                        view! { <img src=poster alt=title.clone() loading="lazy" /> }.into_any()
                                                    }}
                                                    <div class="poster-corner">
                                                        <span class=if mon { "badge ok" } else { "badge" }>{if mon { "Mon" } else { "Off" }}</span>
                                                        {mass_edit.get().then(|| view! {
                                                            <input type="checkbox" prop:checked=is_sel on:click=move |ev| ev.stop_propagation() />
                                                        })}
                                                    </div>
                                                    <div class="poster-progress">
                                                        <div class="poster-progress-bar" style=format!("width:{pct:.0}%;")></div>
                                                    </div>
                                                </div>
                                                <div class="poster-meta">
                                                    <div class="poster-title sensitive-text">{title}</div>
                                                    <div class="poster-sub">{format!("{yr} · {pct:.0}%")}</div>
                                                </div>
                                            </div>
                                        }
                                    }).collect_view()}
                                </div>
                            }.into_any()
                        };

                        view! {
                            <div class="alpha-wall">
                                <div>{main_view}</div>
                                <div class="alpha-rail" aria-label="A to Z index">
                                    <button
                                        class=move || if active_letter.get().is_empty() { "alpha-btn active" } else { "alpha-btn" }
                                        type="button"
                                        on:click=move |_| active_letter.set(String::new())
                                    >"*"</button>
                                    {"#ABCDEFGHIJKLMNOPQRSTUVWXYZ".chars().map(|ch| {
                                        let has = letters.contains(&ch);
                                        let ch_s = ch.to_string();
                                        let ch_cmp = ch_s.clone();
                                        view! {
                                            <button
                                                class=move || if active_letter.get() == ch_cmp { "alpha-btn active" } else { "alpha-btn" }
                                                type="button"
                                                disabled=!has
                                                on:click=move |_| active_letter.set(ch_s.clone())
                                            >{ch.to_string()}</button>
                                        }
                                    }).collect_view()}
                                </div>
                            </div>
                        }.into_any()
                    }}
                </Show>

                <Show when=move || mass_edit.get() && !selected.get().is_empty()>
                    <div class="mass-bar">
                        <span><strong>{move || format!("{} item(s) selected", selected.get().len())}</strong></span>
                        <div class="flex wrap">
                            <button
                                class="btn sm"
                                type="button"
                                on:click=move |_| {
                                    let ids: Vec<String> = selected.get_untracked().into_iter().collect();
                                    spawn_local(async move {
                                        let _ = api_post("/api/v1/tv/bulk-edit", json!({ "ids": ids, "monitored": true })).await;
                                        app.toast("ok", "Set monitored = true");
                                        app.trigger_refresh();
                                    });
                                }
                            >"Monitor Selected"</button>
                            <button
                                class="btn sm danger"
                                type="button"
                                on:click=move |_| {
                                    let ids: Vec<String> = selected.get_untracked().into_iter().collect();
                                    let cnt = ids.len();
                                    app.delete_target.set(Some(DeleteTarget { ids, label: format!("{cnt} selected items") }));
                                }
                            >"Delete Selected"</button>
                        </div>
                    </div>
                </Show>
            </Show>

            // Add Media Modal
            <Show when=move || add_open.get()>
                <div class="backdrop" on:click=move |_| add_open.set(false)>
                    <div class="modal-card narrow" role="dialog" aria-modal="true" on:click=move |ev| ev.stop_propagation()>
                        <div class="modal-head">
                            <h3>"Add to Library"</h3>
                            <button class="btn sm" type="button" on:click=move |_| add_open.set(false)>"Close"</button>
                        </div>
                        <div class="modal-body">
                            <div class="flex">
                                <input
                                    type="text"
                                    style="flex:1;"
                                    placeholder="Search TMDB / TVDB metadata..."
                                    prop:value=move || lookup_q.get()
                                    on:input=move |ev| lookup_q.set(event_target_value(&ev))
                                />
                                <button
                                    class="btn primary"
                                    type="button"
                                    on:click=move |_| {
                                        let q = lookup_q.get_untracked();
                                        let k = if kind == "all" { "tv" } else { kind };
                                        spawn_local(async move {
                                            if let Ok(v) = api_get(&format!("/api/v1/metadata/lookup?q={}&kind={k}", url_encode(&q))).await {
                                                let arr = if let Some(a) = v.as_array() { a.clone() } else { arr_field(&v, &["results", "items"]).to_vec() };
                                                lookup_results.set(arr);
                                            }
                                        });
                                    }
                                >"Search"</button>
                            </div>
                            <div class="stack" style="max-height:240px;overflow-y:auto;">
                                {move || lookup_results.get().into_iter().map(|r| {
                                    let t = s_field(&r, &["title", "name"]).to_string();
                                    let yr = i_field(&r, &["year"]);
                                    let rc = r.clone();
                                    view! {
                                        <div class="subbox row">
                                            <div><strong>{t.clone()}</strong><span class="field-hint">{format!(" ({yr})")}</span></div>
                                            <button
                                                class="btn xs primary"
                                                type="button"
                                                on:click=move |_| {
                                                    let mut payload = rc.clone();
                                                    if payload.get("kind").is_none() {
                                                        payload["kind"] = json!(if kind == "all" { "movie" } else { kind });
                                                    }
                                                    spawn_local(async move {
                                                        match api_post("/api/v1/library", payload).await {
                                                            Ok(_) => { add_open.set(false); app.toast("ok", "Added to library"); app.trigger_refresh(); }
                                                            Err(e) => app.toast("danger", e.to_string()),
                                                        }
                                                    });
                                                }
                                            >"Add"</button>
                                        </div>
                                    }
                                }).collect_view()}
                            </div>
                            <div class="subbox stack">
                                <div class="field-label">"Or Add Manually"</div>
                                <input type="text" placeholder="Title" prop:value=move || manual_title.get() on:input=move |ev| manual_title.set(event_target_value(&ev)) />
                                {(kind == "all").then(|| view! {
                                    <select
                                        class="input-sm"
                                        prop:value=move || manual_kind.get()
                                        on:change=move |ev| manual_kind.set(event_target_value(&ev))
                                    >
                                        <option value="movie">"Movie"</option>
                                        <option value="tv">"TV Series"</option>
                                        <option value="youtube">"YouTube"</option>
                                    </select>
                                })}
                                <input type="text" placeholder="Root path (optional)" prop:value=move || manual_root.get() on:input=move |ev| manual_root.set(event_target_value(&ev)) />
                                <button
                                    class="btn primary"
                                    type="button"
                                    on:click=move |_| {
                                        let t = manual_title.get_untracked();
                                        let p = manual_root.get_untracked();
                                        let k = if kind == "all" { manual_kind.get_untracked() } else { kind.to_string() };
                                        if t.trim().is_empty() { return; }
                                        spawn_local(async move {
                                            match api_post("/api/v1/library", json!({ "title": t, "kind": k, "root_path": p, "monitored": true })).await {
                                                Ok(_) => { add_open.set(false); app.toast("ok", "Added"); app.trigger_refresh(); }
                                                Err(e) => app.toast("danger", e.to_string()),
                                            }
                                        });
                                    }
                                >"Create Catalog Item"</button>
                            </div>
                        </div>
                    </div>
                </div>
            </Show>
        </div>
    }
}

#[component]
fn YoutubeWorkspace() -> impl IntoView {
    let app = expect_context::<AppState>();
    let yt_status = RwSignal::new(Value::Null);
    let channels = RwSignal::new(Vec::<Value>::new());
    let videos = RwSignal::new(Vec::<Value>::new());
    let playlists = RwSignal::new(Vec::<Value>::new());
    let presets = RwSignal::new(Vec::<Value>::new());
    let rss_feeds = RwSignal::new(Vec::<Value>::new());
    let subtab = RwSignal::new("channels".to_string());
    let show_connect = RwSignal::new(false);
    let connect_tab = RwSignal::new("takeout".to_string());
    let grab_url = RwSignal::new(String::new());
    let grab_quality = RwSignal::new(String::new());
    let add_ch_in = RwSignal::new(String::new());
    let takeout_text = RwSignal::new(String::new());
    let cookies_text = RwSignal::new(String::new());
    let ytdl_yaml_open = RwSignal::new(false);
    let ytdl_yaml_txt = RwSignal::new(String::new());
    let oauth_cid = RwSignal::new(String::new());
    let oauth_sec = RwSignal::new(String::new());
    let device_box = RwSignal::new(Value::Null);

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/youtube/status").await {
                yt_status.set(v);
            }
            if let Ok(v) = api_get("/api/v1/youtube/channels").await {
                channels.set(arr_field(&v, &["channels", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/youtube/videos").await {
                videos.set(arr_field(&v, &["videos", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/youtube/playlists").await {
                playlists.set(arr_field(&v, &["playlists", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/youtube/presets").await {
                presets.set(arr_field(&v, &["presets", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/feeds/rss").await {
                rss_feeds.set(arr_field(&v, &["feeds", "items"]).to_vec());
            }
        });
    });

    view! {
        <div class="page-wrap">
            <div class="toolbar">
                <div class="toolbar-group">
                    <input
                        type="text"
                        class="input-sm"
                        style="width:270px;"
                        placeholder="Quick Grab URL (YouTube / feed)..."
                        prop:value=move || grab_url.get()
                        on:input=move |ev| grab_url.set(event_target_value(&ev))
                    />
                    <select class="input-sm" on:change=move |ev| grab_quality.set(event_target_value(&ev))>
                        <option value="">"Default Quality"</option>
                        <option value="2160p">"2160p (4K)"</option>
                        <option value="1080p">"1080p"</option>
                        <option value="best">"Best Available"</option>
                        <option value="audio">"Audio Only (M4A/MP3)"</option>
                    </select>
                    <button
                        class="btn sm primary"
                        type="button"
                        on:click=move |_| {
                            let u = grab_url.get_untracked().trim().to_string();
                            let q = grab_quality.get_untracked();
                            if u.is_empty() { return; }
                            spawn_local(async move {
                                match api_post("/api/v1/youtube/grab", json!({ "url": u, "quality": q })).await {
                                    Ok(_) => { grab_url.set(String::new()); app.toast("ok", "Queued Quick Grab"); app.trigger_refresh(); }
                                    Err(e) => app.toast("danger", e.to_string()),
                                }
                            });
                        }
                    >"Quick Grab"</button>
                    <button class="btn sm" type="button" on:click=move |_| { spawn_local(async move { let _ = api_post("/api/v1/youtube/poll", json!({})).await; app.toast("ok", "Channels polled"); app.trigger_refresh(); }); }>"Poll Enabled"</button>
                    <button class="btn sm" type="button" on:click=move |_| { spawn_local(async move { let _ = api_post("/api/v1/youtube/queue/run", json!({})).await; app.toast("ok", "Download queue started"); app.trigger_refresh(); }); }>"Run Queue"</button>
                    <button class="btn sm" type="button" on:click=move |_| show_connect.update(|v| *v = !*v)>"Connect & OAuth"</button>
                    <button class="btn sm" type="button" on:click=move |_| ytdl_yaml_open.set(true)>"Import ytdl-sub YAML"</button>
                </div>

                // Native Built-In Engine Status Pills (per functionality-over-third-party directive)
                <div class="toolbar-group">
                    {move || {
                        let st = yt_status.get();
                        let eng = st.get("engine").cloned().unwrap_or(Value::Null);
                        let dl_ready = b_field(&eng.get("downloader").cloned().unwrap_or(Value::Null), &["ready"]) || b_field(&st, &["ready"]);
                        let mx_ready = b_field(&eng.get("muxer").cloned().unwrap_or(Value::Null), &["ready"]) || b_field(&st, &["ready"]);
                        view! {
                            <StatusBadge tone=if dl_ready { "ok" } else { "warn" } label="Stream Engine: Built-in".to_string() />
                            <StatusBadge tone=if mx_ready { "ok" } else { "warn" } label="MP4 Remuxer: Built-in".to_string() />
                        }
                    }}
                </div>
            </div>

            // Checklist + KPIs
            {move || {
                let st = yt_status.get();
                let summary = st.get("engine").and_then(|e| e.get("summary")).and_then(|x| x.as_str()).unwrap_or("Built-in stream downloader & MP4/M4A remuxer ready.").to_string();
                let ch_len = channels.get().len();
                let stats_obj = st.get("stats");
                let vid_total = stats_obj
                    .map(|s| i_field(s, &["videos_total"]))
                    .unwrap_or(0)
                    .max(videos.get().len() as i64);
                let queued = stats_obj
                    .map(|s| i_field(s, &["videos_queued"]) + i_field(s, &["videos_downloading"]))
                    .unwrap_or(0)
                    .max(videos.get().iter().filter(|v| s_field(v, &["status"]) == "queued").count() as i64);
                let failed = stats_obj
                    .map(|s| i_field(s, &["videos_failed"]))
                    .unwrap_or(0)
                    .max(videos.get().iter().filter(|v| s_field(v, &["status"]) == "failed").count() as i64);
                view! {
                    <div class="kpi-grid">
                        <KpiCard label="Download & Remux Engine".to_string() value="Built-in".to_string() detail=summary />
                        <KpiCard label="Subscribed Channels".to_string() value=ch_len.to_string() detail="Auto-mirror selected sources".to_string() />
                        <KpiCard label="Queued & Active Downloads".to_string() value=queued.to_string() detail=format!("{vid_total} total tracked videos") />
                        <KpiCard label="Failed Downloads".to_string() value=failed.to_string() detail="Retry or inspect cookies".to_string() />
                    </div>
                }
            }}

            // Collapsible YouTube Setup Checklist & Connect Panel
            <Show when=move || show_connect.get()>
                <div class="card">
                    <div class="card-head">
                        <div>
                            <div class="card-title">"YouTube Setup Checklist — Connect & Sync"</div>
                            <div class="card-sub">"Import via Takeout CSV, Browser cookies.txt Sync, or Google OAuth (Device QR / Web)"</div>
                        </div>
                        <button class="btn sm" type="button" on:click=move |_| show_connect.set(false)>"Hide"</button>
                    </div>
                    <div class="segmented">
                        <button class=move || if connect_tab.get() == "takeout" { "seg-btn active" } else { "seg-btn" } type="button" on:click=move |_| connect_tab.set("takeout".to_string())>"1. Takeout CSV"</button>
                        <button class=move || if connect_tab.get() == "cookies" { "seg-btn active" } else { "seg-btn" } type="button" on:click=move |_| connect_tab.set("cookies".to_string())>"2. Cookies.txt Sync"</button>
                        <button class=move || if connect_tab.get() == "oauth" { "seg-btn active" } else { "seg-btn" } type="button" on:click=move |_| connect_tab.set("oauth".to_string())>"3. Google OAuth"</button>
                    </div>

                    <Show when=move || connect_tab.get() == "takeout">
                        <div class="stack">
                            <textarea rows="4" class="mono" placeholder="Paste Google Takeout subscriptions.csv or OPML..." prop:value=move || takeout_text.get() on:input=move |ev| takeout_text.set(event_target_value(&ev))></textarea>
                            <div class="flex">
                                <button
                                    class="btn primary sm"
                                    type="button"
                                    on:click=move |_| {
                                        let csv = takeout_text.get_untracked();
                                        spawn_local(async move {
                                            match api_post("/api/v1/youtube/subscriptions/import-takeout", json!({ "content": csv })).await {
                                                Ok(_) => { app.toast("ok", "Imported Takeout subscriptions"); app.trigger_refresh(); }
                                                Err(e) => app.toast("danger", e.to_string()),
                                            }
                                        });
                                    }
                                >"Import Subscriptions"</button>
                            </div>
                        </div>
                    </Show>

                    <Show when=move || connect_tab.get() == "cookies">
                        <div class="stack">
                            <textarea rows="4" class="mono" placeholder="# Netscape HTTP Cookie File..." prop:value=move || cookies_text.get() on:input=move |ev| cookies_text.set(event_target_value(&ev))></textarea>
                            <div class="flex wrap">
                                <button
                                    class="btn sm"
                                    type="button"
                                    on:click=move |_| {
                                        let c = cookies_text.get_untracked();
                                        spawn_local(async move {
                                            match api_post("/api/v1/youtube/cookies", json!({ "cookies_txt": c })).await {
                                                Ok(_) => app.toast("ok", "Sealed cookies.txt in AES-256-GCM Vault"),
                                                Err(e) => app.toast("danger", e.to_string()),
                                            }
                                        });
                                    }
                                >"Seal Cookies in Vault"</button>
                                <button
                                    class="btn primary sm"
                                    type="button"
                                    on:click=move |_| {
                                        let c = cookies_text.get_untracked();
                                        spawn_local(async move {
                                            match api_post("/api/v1/youtube/subscriptions/sync-cookies", json!({ "cookies_txt": c })).await {
                                                Ok(_) => { app.toast("ok", "Synced subscriptions via cookies"); app.trigger_refresh(); }
                                                Err(e) => app.toast("danger", e.to_string()),
                                            }
                                        });
                                    }
                                >"Sync Subscriptions from Cookies"</button>
                            </div>
                        </div>
                    </Show>

                    <Show when=move || connect_tab.get() == "oauth">
                        <div class="stack">
                            <div class="two-col">
                                <input type="text" placeholder="Google OAuth Client ID" prop:value=move || oauth_cid.get() on:input=move |ev| oauth_cid.set(event_target_value(&ev)) />
                                <input type="password" placeholder="Client Secret" prop:value=move || oauth_sec.get() on:input=move |ev| oauth_sec.set(event_target_value(&ev)) />
                            </div>
                            <div class="flex wrap">
                                <button
                                    class="btn sm"
                                    type="button"
                                    on:click=move |_| {
                                        let cid = oauth_cid.get_untracked();
                                        let sec = oauth_sec.get_untracked();
                                        spawn_local(async move {
                                            match api_post("/api/v1/youtube/oauth/config", json!({ "client_id": cid, "client_secret": sec })).await {
                                                Ok(_) => app.toast("ok", "OAuth credentials sealed"),
                                                Err(e) => app.toast("danger", e.to_string()),
                                            }
                                        });
                                    }
                                >"Save Credentials"</button>
                                <button
                                    class="btn sm primary"
                                    type="button"
                                    on:click=move |_| {
                                        spawn_local(async move {
                                            match api_post("/api/v1/youtube/oauth/device/start", json!({})).await {
                                                Ok(v) => device_box.set(v),
                                                Err(e) => app.toast("danger", e.to_string()),
                                            }
                                        });
                                    }
                                >"Device Sign-In (NAS / LAN)"</button>
                                <button
                                    class="btn sm"
                                    type="button"
                                    on:click=move |_| {
                                        spawn_local(async move {
                                            match api_post("/api/v1/youtube/subscriptions/sync", json!({})).await {
                                                Ok(_) => { app.toast("ok", "OAuth subscriptions synced"); app.trigger_refresh(); }
                                                Err(e) => app.toast("danger", e.to_string()),
                                            }
                                        });
                                    }
                                >"Sync Subs Now"</button>
                            </div>
                            <Show when=move || !device_box.get().is_null()>
                                {move || {
                                    let d = device_box.get();
                                    let code = s_field(&d, &["user_code"]).to_string();
                                    let url = s_field(&d, &["verification_url"]).to_string();
                                    view! {
                                        <div class="subbox row">
                                            <div>
                                                <div class="field-label">"Google Device Code"</div>
                                                <div class="mono" style="font-size:20px;font-weight:700;">{code}</div>
                                            </div>
                                            <a class="btn sm primary" href=url target="_blank" rel="noopener noreferrer">"Open Google Activation"</a>
                                        </div>
                                    }
                                }}
                            </Show>
                        </div>
                    </Show>
                </div>
            </Show>

            <div class="row">
                <div class="segmented">
                    {["channels", "playlists", "videos", "presets", "rss"].into_iter().map(|s| {
                        let ss = s.to_string();
                        let scmp = ss.clone();
                        let lbl = match s {
                            "channels" => "Channels",
                            "playlists" => "Playlists",
                            "videos" => "Download Queue",
                            "presets" => "Presets",
                            _ => "Podcasts / RSS",
                        };
                        view! {
                            <button
                                class=move || if subtab.get() == scmp { "seg-btn active" } else { "seg-btn" }
                                type="button"
                                on:click=move |_| subtab.set(ss.clone())
                            >{lbl}</button>
                        }
                    }).collect_view()}
                </div>
                <div class="flex">
                    <input type="text" class="input-sm" placeholder="Add @handle, URL, or UC..." prop:value=move || add_ch_in.get() on:input=move |ev| add_ch_in.set(event_target_value(&ev)) />
                    <button
                        class="btn sm primary"
                        type="button"
                        on:click=move |_| {
                            let c = add_ch_in.get_untracked().trim().to_string();
                            if c.is_empty() { return; }
                            spawn_local(async move {
                                match api_post("/api/v1/youtube/channels", json!({ "input": c, "enabled": true })).await {
                                    Ok(_) => { add_ch_in.set(String::new()); app.toast("ok", "Channel added"); app.trigger_refresh(); }
                                    Err(e) => app.toast("danger", e.to_string()),
                                }
                            });
                        }
                    >"Add Channel"</button>
                </div>
            </div>

            {move || match subtab.get().as_str() {
                "videos" => view! {
                    <div class="table-wrap">
                        <table>
                            <thead><tr><th>"Title"</th><th>"Channel"</th><th>"Status"</th><th>"Action"</th></tr></thead>
                            <tbody>
                                {videos.get().into_iter().map(|v| {
                                    let id = s_field(&v, &["id", "video_id"]).to_string();
                                    let title = s_field(&v, &["title"]).to_string();
                                    let ch = s_field(&v, &["channel_title", "channel_id"]).to_string();
                                    let st = s_field(&v, &["status"]).to_string();
                                    let id_dl = id.clone();
                                    view! {
                                        <tr>
                                            <td>{title}</td>
                                            <td>{ch}</td>
                                            <td><span class="badge info">{st}</span></td>
                                            <td>
                                                <button
                                                    class="btn xs primary"
                                                    type="button"
                                                    on:click=move |_| {
                                                        let i = id_dl.clone();
                                                        spawn_local(async move {
                                                            let _ = api_post(&format!("/api/v1/youtube/videos/{}/action", url_encode(&i)), json!({ "action": "download" })).await;
                                                            app.trigger_refresh();
                                                        });
                                                    }
                                                >"Download"</button>
                                            </td>
                                        </tr>
                                    }
                                }).collect_view()}
                            </tbody>
                        </table>
                    </div>
                }.into_any(),
                "playlists" => view! {
                    <div class="auto-grid">
                        {playlists.get().into_iter().map(|p| {
                            view! { <div class="card"><strong>{s_field(&p, &["title", "name"]).to_string()}</strong><div class="field-hint">{s_field(&p, &["url", "id"]).to_string()}</div></div> }
                        }).collect_view()}
                    </div>
                }.into_any(),
                "presets" => view! {
                    <div class="auto-grid">
                        {presets.get().into_iter().map(|p| {
                            let title = s_field(&p, &["name", "id"]).to_string();
                            view! {
                                <div class="card">
                                    <strong>{title}</strong>
                                    <StructuredData value=p show_raw=false />
                                </div>
                            }
                        }).collect_view()}
                    </div>
                }.into_any(),
                "rss" => view! {
                    <div class="auto-grid">
                        {rss_feeds.get().into_iter().map(|f| {
                            view! { <div class="card"><strong>{s_field(&f, &["title", "name"]).to_string()}</strong><div class="field-hint">{s_field(&f, &["url"]).to_string()}</div></div> }
                        }).collect_view()}
                    </div>
                }.into_any(),
                _ => view! {
                    <div class="auto-grid">
                        {channels.get().into_iter().map(|ch| {
                            let id = s_field(&ch, &["id", "channel_id"]).to_string();
                            let title = s_field(&ch, &["title", "name"]).to_string();
                            let handle = s_field(&ch, &["handle", "url"]).to_string();
                            let enabled = b_field(&ch, &["enabled", "auto_download"]);
                            let id_p = id.clone();
                            let id_t = id.clone();
                            view! {
                                <div class="card">
                                    <div class="row">
                                        <div style="min-width:0;">
                                            <div class="trunc" style="font-weight:600;">{title}</div>
                                            <div class="field-hint trunc">{handle}</div>
                                        </div>
                                        <StatusBadge tone=if enabled { "ok" } else { "info" } label=if enabled { "Active".to_string() } else { "Paused".to_string() } />
                                    </div>
                                    <div class="flex">
                                        <button
                                            class="btn xs"
                                            type="button"
                                            on:click=move |_| {
                                                let i = id_t.clone();
                                                spawn_local(async move {
                                                    let _ = api_post("/api/v1/youtube/channels/bulk-select", json!({ "ids": [i], "enabled": !enabled })).await;
                                                    app.trigger_refresh();
                                                });
                                            }
                                        >{if enabled { "Disable" } else { "Enable" }}</button>
                                        <button
                                            class="btn xs primary"
                                            type="button"
                                            on:click=move |_| {
                                                let i = id_p.clone();
                                                spawn_local(async move {
                                                    let _ = api_post(&format!("/api/v1/youtube/channels/{}/poll", url_encode(&i)), json!({})).await;
                                                    app.toast("ok", "Channel polled");
                                                    app.trigger_refresh();
                                                });
                                            }
                                        >"Poll Now"</button>
                                    </div>
                                </div>
                            }
                        }).collect_view()}
                    </div>
                }.into_any(),
            }}

            <Show when=move || ytdl_yaml_open.get()>
                <div class="backdrop" on:click=move |_| ytdl_yaml_open.set(false)>
                    <div class="modal-card narrow" role="dialog" aria-modal="true" on:click=move |ev| ev.stop_propagation()>
                        <div class="modal-head">
                            <h3>"Import ytdl-sub YAML"</h3>
                            <button class="btn sm" type="button" on:click=move |_| ytdl_yaml_open.set(false)>"Close"</button>
                        </div>
                        <div class="modal-body">
                            <textarea rows="8" class="mono" placeholder="Paste ytdl-sub subscriptions.yaml..." prop:value=move || ytdl_yaml_txt.get() on:input=move |ev| ytdl_yaml_txt.set(event_target_value(&ev))></textarea>
                            <button
                                class="btn primary"
                                type="button"
                                on:click=move |_| {
                                    let yaml = ytdl_yaml_txt.get_untracked();
                                    spawn_local(async move {
                                        match api_post("/api/v1/youtube/import-ytdl-sub", json!({ "yaml": yaml })).await {
                                            Ok(_) => { ytdl_yaml_open.set(false); app.toast("ok", "ytdl-sub YAML imported"); app.trigger_refresh(); }
                                            Err(e) => app.toast("danger", e.to_string()),
                                        }
                                    });
                                }
                            >"Import YAML"</button>
                        </div>
                    </div>
                </div>
            </Show>
        </div>
    }
}

#[component]
fn CollectionsWorkspace() -> impl IntoView {
    let app = expect_context::<AppState>();
    let rules = RwSignal::new(Vec::<Value>::new());
    let overlays = RwSignal::new(Value::Null);
    let diff_out = RwSignal::new(Value::Null);
    let yaml_open = RwSignal::new(false);
    let yaml_txt = RwSignal::new(String::new());
    let preview_id = RwSignal::new(String::new());
    let preview_out = RwSignal::new(Value::Null);

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/collections/rules").await {
                rules.set(arr_field(&v, &["rules", "collections", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/collections/overlays").await {
                overlays.set(v);
            }
        });
    });

    view! {
        <div class="page-wrap">
            <div class="toolbar">
                <div class="toolbar-group">
                    <button
                        class="btn sm"
                        type="button"
                        on:click=move |_| {
                            spawn_local(async move {
                                match api_post("/api/v1/collections/dry-run", json!({})).await {
                                    Ok(v) => { diff_out.set(v); app.toast("ok", "Dry-run diff ready"); }
                                    Err(e) => app.toast("danger", e.to_string()),
                                }
                            });
                        }
                    >"Dry-Run Diff"</button>
                    <button
                        class="btn sm primary"
                        type="button"
                        on:click=move |_| {
                            spawn_local(async move {
                                match api_post("/api/v1/collections/sync", json!({})).await {
                                    Ok(_) => app.toast("ok", "Collections synced to Plex"),
                                    Err(e) => app.toast("danger", e.to_string()),
                                }
                            });
                        }
                    >"Sync to Plex"</button>
                    <button class="btn sm" type="button" on:click=move |_| yaml_open.set(true)>"Import Collections YAML"</button>
                    <button
                        class="btn sm"
                        type="button"
                        on:click=move |_| {
                            spawn_local(async move {
                                match api_post("/api/v1/collections/overlays/apply", json!({})).await {
                                    Ok(_) => { app.toast("ok", "Overlays applied"); app.trigger_refresh(); }
                                    Err(e) => app.toast("danger", e.to_string()),
                                }
                            });
                        }
                    >"Apply Overlays"</button>
                    <button
                        class="btn sm danger"
                        type="button"
                        on:click=move |_| {
                            app.danger_confirm.set(Some(crate::state::DangerConfirmReq {
                                title: "Revert All Poster Overlays".to_string(),
                                subtitle: "Restores clean original posters across the catalog".to_string(),
                                blast_summary: "Reverts rendered overlay badges back to clean original poster artwork.".to_string(),
                                confirm_label: "Revert Overlays".to_string(),
                                endpoint: "/api/v1/collections/overlays/reset".to_string(),
                                method: "POST".to_string(),
                                payload: json!({}),
                                on_done_msg: "Overlays reverted to clean originals".to_string(),
                            }));
                        }
                    >"Revert Overlays"</button>
                </div>
            </div>

            <div class="two-col">
                <div class="card">
                    <div class="card-title">"Collection & Overlay Rules"</div>
                    {move || {
                        let list = rules.get();
                        if list.is_empty() {
                            return view! { <EmptyState title="No collection rules configured".to_string() detail="Import YAML or add declarative rules.".to_string() /> }.into_any();
                        }
                        view! {
                            <div class="stack">
                                {list.into_iter().map(|r| {
                                    let id = s_field(&r, &["id", "name"]).to_string();
                                    let name = s_field(&r, &["name", "title"]).to_string();
                                    let enabled = b_field(&r, &["enabled"]);
                                    let id_t = id.clone();
                                    view! {
                                        <div class="subbox row">
                                            <div><strong>{name}</strong></div>
                                            <button
                                                class=if enabled { "btn xs primary" } else { "btn xs" }
                                                type="button"
                                                on:click=move |_| {
                                                    let i = id_t.clone();
                                                    spawn_local(async move {
                                                        let _ = api_put(&format!("/api/v1/collections/rules/{}", url_encode(&i)), json!({ "enabled": !enabled })).await;
                                                        app.trigger_refresh();
                                                    });
                                                }
                                            >{if enabled { "Enabled" } else { "Disabled" }}</button>
                                        </div>
                                    }
                                }).collect_view()}
                            </div>
                        }.into_any()
                    }}
                </div>

                <div class="card">
                    <div class="card-title">"Dry-Run Diff & Overlay Studio"</div>
                    <div class="flex">
                        <input type="text" style="flex:1;" placeholder="Catalog Item ID for clean-vs-overlay preview..." prop:value=move || preview_id.get() on:input=move |ev| preview_id.set(event_target_value(&ev)) />
                        <button
                            class="btn sm primary"
                            type="button"
                            on:click=move |_| {
                                let id = preview_id.get_untracked();
                                if id.trim().is_empty() { return; }
                                spawn_local(async move {
                                    if let Ok(v) = api_post(&format!("/api/v1/collections/overlays/preview/{}", url_encode(&id)), json!({})).await {
                                        preview_out.set(v);
                                    }
                                });
                            }
                        >"Preview Overlay"</button>
                    </div>
                    {move || {
                        let prev = preview_out.get();
                        let diff = diff_out.get();
                        let ov = overlays.get();
                        if !prev.is_null() {
                            let clean_url = s_field(&prev, &["clean_url", "original_url", "poster_url"]).to_string();
                            let overlaid_url = s_field(&prev, &["overlaid_url", "preview_url", "rendered_url"]).to_string();
                            view! {
                                <div class="stack">
                                    {(!clean_url.is_empty() || !overlaid_url.is_empty()).then(|| view! {
                                        <div class="overlay-compare">
                                            {(!clean_url.is_empty()).then(|| view! {
                                                <div>
                                                    <div class="field-label">"Clean Original"</div>
                                                    <img class="overlay-thumb" src=clean_url alt="Clean poster" />
                                                </div>
                                            })}
                                            {(!overlaid_url.is_empty()).then(|| view! {
                                                <div>
                                                    <div class="field-label">"Rendered Overlay"</div>
                                                    <img class="overlay-thumb" src=overlaid_url alt="Overlaid poster" />
                                                </div>
                                            })}
                                        </div>
                                    })}
                                    <StructuredData value=prev />
                                </div>
                            }.into_any()
                        } else if !diff.is_null() {
                            view! { <StructuredData value=diff empty_hint="No dry-run differences.".to_string() /> }.into_any()
                        } else {
                            view! { <StructuredData value=ov empty_hint="Configure overlay templates or enter a catalog ID above to preview.".to_string() /> }.into_any()
                        }
                    }}
                </div>
            </div>

            <Show when=move || yaml_open.get()>
                <div class="backdrop" on:click=move |_| yaml_open.set(false)>
                    <div class="modal-card narrow" role="dialog" aria-modal="true" on:click=move |ev| ev.stop_propagation()>
                        <div class="modal-head"><h3>"Import Collections YAML"</h3><button class="btn sm" type="button" on:click=move |_| yaml_open.set(false)>"Close"</button></div>
                        <div class="modal-body">
                            <textarea rows="8" class="mono" placeholder="Paste collections YAML..." prop:value=move || yaml_txt.get() on:input=move |ev| yaml_txt.set(event_target_value(&ev))></textarea>
                            <button
                                class="btn primary"
                                type="button"
                                on:click=move |_| {
                                    let y = yaml_txt.get_untracked();
                                    spawn_local(async move {
                                        match api_post("/api/v1/collections/import-yaml", json!({ "yaml": y })).await {
                                            Ok(_) => { yaml_open.set(false); app.toast("ok", "YAML imported"); app.trigger_refresh(); }
                                            Err(e) => app.toast("danger", e.to_string()),
                                        }
                                    });
                                }
                            >"Import"</button>
                        </div>
                    </div>
                </div>
            </Show>
        </div>
    }
}
