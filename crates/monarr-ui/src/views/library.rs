use crate::api::{
    api_get, api_post, arr_field, b_field, i_field, item_completion_pct, item_poster_url, s_field,
    url_encode,
};
use crate::components::icons::{Icon, IconKind};
use crate::state::{AppState, DeleteTarget, DetailTarget, LibraryTab, OpsTab, Route};
use crate::views::schedule::kit::*;
use leptos::prelude::*;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use wasm_bindgen_futures::spawn_local;

fn subnav_tab_btn(
    app: AppState,
    tab: Signal<LibraryTab>,
    target: LibraryTab,
    lbl: &'static str,
    ico: IconKind,
) -> AnyView {
    view! {
        <button
            class=move || if tab.get() == target { "subnav-tab active" } else { "subnav-tab" }
            type="button"
            on:click=move |_| app.navigate(Route::Library(target))
        >
            <Icon kind=ico size=15 />
            <span>{lbl}</span>
        </button>
    }
    .into_any()
}

fn poster_card_view(
    it: Value,
    app: AppState,
    mass_edit: RwSignal<bool>,
    selected: RwSignal<BTreeSet<String>>,
) -> AnyView {
    let id = s_field(&it, &["id"]).to_string();
    let title = s_field(&it, &["title"]).to_string();
    let yr = i_field(&it, &["year"]);
    let poster = item_poster_url(&it);
    let mon = b_field(&it, &["monitored"]);
    let pct = item_completion_pct(&it);
    let is_sel = selected.get().contains(&id);
    let id_open = id.clone();
    let id_chk = id.clone();
    let card_cls = if is_sel {
        "poster-card selected"
    } else {
        "poster-card"
    };
    let art = if poster.is_empty() {
        div_t("poster-fallback sensitive-text", title.clone())
    } else {
        let alt = title.clone();
        view! { <img src=poster alt=alt loading="lazy" /> }.into_any()
    };
    let mut corner = vec![span_t(
        if mon { "badge ok" } else { "badge" },
        if mon { "Mon" } else { "Off" }.to_string(),
    )];
    if mass_edit.get() {
        corner.push(
            view! { <input type="checkbox" prop:checked=is_sel on:click=move |ev| ev.stop_propagation() /> }
                .into_any(),
        );
    }
    let bar_style = format!("width:{pct:.0}%;");
    view! {
        <div
            class=card_cls
            on:click=move |_| {
                if mass_edit.get_untracked() {
                    selected.update(|s| {
                        if s.contains(&id_chk) {
                            s.remove(&id_chk);
                        } else {
                            s.insert(id_chk.clone());
                        }
                    });
                } else {
                    app.detail_target.set(Some(DetailTarget {
                        item_id: id_open.clone(),
                        initial_tab: "overview".to_string(),
                    }));
                }
            }
        >
            <div class="poster-art">
                {art}
                <div class="poster-corner">{corner}</div>
                <div class="poster-progress">
                    <div class="poster-progress-bar" style=bar_style></div>
                </div>
            </div>
            <div class="poster-meta">
                <div class="poster-title sensitive-text">{title}</div>
                <div class="poster-sub">{format!("{yr} · {pct:.0}%")}</div>
            </div>
        </div>
    }
    .into_any()
}

fn overlay_thumb(label: &'static str, url: String, alt: &'static str) -> AnyView {
    view! {
        <div>
            <div class="field-label">{label}</div>
            <img class="overlay-thumb" src=url alt=alt />
        </div>
    }
    .into_any()
}

#[component]
pub fn LibraryView(tab: Signal<LibraryTab>) -> impl IntoView {
    let app = expect_context::<AppState>();
    let tabs: Vec<AnyView> = [
        (LibraryTab::Tv, "Series", IconKind::Tv),
        (LibraryTab::Movies, "Movies", IconKind::Movie),
        (LibraryTab::Youtube, "YouTube & Feeds", IconKind::Youtube),
        (LibraryTab::All, "All Media", IconKind::Library),
        (
            LibraryTab::Collections,
            "Collections & Overlays",
            IconKind::Sliders,
        ),
    ]
    .into_iter()
    .map(|(t, lbl, ico)| subnav_tab_btn(app, tab, t, lbl, ico))
    .collect();

    el(
        "",
        vec![
            el("subnav-bar", vec![el("subnav-tabs", tabs)]),
            dyn_v(move || match tab.get() {
                LibraryTab::Tv => catalog_workspace("tv", app),
                LibraryTab::Movies => catalog_workspace("movie", app),
                LibraryTab::All => catalog_workspace("all", app),
                LibraryTab::Youtube => youtube_workspace(app),
                LibraryTab::Collections => collections_workspace(app),
            }),
        ],
    )
}

fn catalog_workspace(kind: &'static str, app: AppState) -> AnyView {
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

    let add_lbl = if kind == "tv" {
        "Add Series"
    } else if kind == "movie" {
        "Add Movie"
    } else {
        "Add Media"
    };
    let rss_ep = if kind == "movie" {
        "/api/v1/movies/rss-sync"
    } else {
        "/api/v1/tv/rss-sync"
    };
    let meta_ep = if kind == "movie" {
        "/api/v1/movies/refresh-metadata"
    } else {
        "/api/v1/tv/refresh-metadata"
    };

    let toolbar = el(
        "toolbar",
        vec![
            el(
                "toolbar-group",
                vec![
                    btn_icon("btn primary sm", IconKind::Plus, 14, add_lbl, move || {
                        add_open.set(true)
                    }),
                    btn("btn sm", "RSS Sync", move || {
                        fire_post(app, rss_ep.to_string(), json!({}), "RSS sync triggered", false);
                    }),
                    btn("btn sm", "Discover Disk", move || {
                        fire_post(
                            app,
                            "/api/v1/library/discover".to_string(),
                            json!({}),
                            "Filesystem discovery complete",
                            true,
                        );
                    }),
                    btn("btn sm", "Refresh Artwork", move || {
                        fire_post(
                            app,
                            meta_ep.to_string(),
                            json!({}),
                            "Artwork & metadata refreshed",
                            true,
                        );
                    }),
                    btn_dyn(
                        move || if mass_edit.get() { "btn sm primary" } else { "btn sm" },
                        || false,
                        || "Mass Edit".to_string(),
                        move || {
                            mass_edit.update(|m| *m = !*m);
                            if !mass_edit.get_untracked() {
                                selected.set(BTreeSet::new());
                            }
                        },
                    ),
                ],
            ),
            el(
                "toolbar-group",
                vec![
                    input_sig("search", "input-sm", "width:200px;", "Filter title...", search),
                    select_sig(
                        "input-sm",
                        "",
                        vec![
                            ("all".to_string(), "All Monitoring".to_string()),
                            ("monitored".to_string(), "Monitored".to_string()),
                            ("unmonitored".to_string(), "Unmonitored".to_string()),
                        ],
                        mon_filter,
                    ),
                    segmented(vec![("posters", "Posters"), ("table", "Table")], view_mode),
                ],
            ),
        ],
    );

    let mut page_kids = vec![toolbar];
    if kind == "movie" {
        page_kids.push(segmented_cb(
            vec![
                ("movies", "movies"),
                ("collections", "collections"),
                ("discover", "discover"),
                ("exclusions", "exclusions"),
            ],
            movie_sub,
            load_movie_sub,
        ));
    }
    if kind == "all" {
        page_kids.push(el(
            "chip-bar",
            vec![dyn_v(move || {
                let chips: Vec<AnyView> = available_kinds()
                    .into_iter()
                    .map(|k| {
                        let ks = k.clone();
                        let kcmp = k.clone();
                        let klbl = k.clone();
                        btn_dyn(
                            move || if kind_filter.get() == kcmp { "chip active" } else { "chip" },
                            || false,
                            move || klbl.clone(),
                            move || kind_filter.set(ks.clone()),
                        )
                    })
                    .collect();
                chips.into_any()
            })],
        ));
    }

    let main_section = dyn_v(move || {
        if kind == "movie" && movie_sub.get() != "movies" {
            let sub_name = movie_sub.get();
            return el(
                "card",
                vec![
                    div_t("card-title", format!("Movies — {sub_name}")),
                    el(
                        "auto-grid",
                        vec![dyn_v(move || {
                            let cards: Vec<AnyView> = movie_extra
                                .get()
                                .into_iter()
                                .map(|x| {
                                    let t = s_field(&x, &["title", "name"]).to_string();
                                    let sub = s_field(&x, &["overview", "reason", "status"]).to_string();
                                    el(
                                        "subbox",
                                        vec![
                                            div_ts("", "font-weight:600;", t),
                                            div_t("field-hint", sub),
                                        ],
                                    )
                                })
                                .collect();
                            cards.into_any()
                        })],
                    ),
                ],
            );
        }

        let catalog_body = dyn_v(move || {
            if loading.get() {
                return el_s("skeleton", "height:220px;", vec![]);
            }
            let list = filtered();
            if list.is_empty() {
                return empty_state(
                    "No matching media items",
                    "Try clearing filters or click Add to add new titles.",
                );
            }
            let letters = available_letters();
            let main_view = if view_mode.get() == "table" {
                let rows: Vec<AnyView> = list
                    .into_iter()
                    .map(|it| {
                        let id = s_field(&it, &["id"]).to_string();
                        let title = s_field(&it, &["title"]).to_string();
                        let k = s_field(&it, &["kind", "media_kind"]).to_string();
                        let yr = i_field(&it, &["year"]);
                        let mon = b_field(&it, &["monitored"]);
                        let qp = s_field(&it, &["quality_profile"]).to_string();
                        let pct = item_completion_pct(&it);
                        tr_clickable(
                            vec![
                                td_v("", sensitive(title)),
                                td_v("", span_t("badge", k)),
                                td_t("mono", yr.to_string()),
                                td_v(
                                    "",
                                    status_badge(
                                        if mon { "ok" } else { "info" },
                                        if mon { "Yes" } else { "No" }.to_string(),
                                    ),
                                ),
                                td_t("mono", format!("{pct:.0}%")),
                                td_t("", qp),
                            ],
                            move || {
                                app.detail_target.set(Some(DetailTarget {
                                    item_id: id.clone(),
                                    initial_tab: "overview".to_string(),
                                }))
                            },
                        )
                    })
                    .collect();
                table_view(
                    &["Title", "Kind", "Year", "Monitored", "Progress", "Profile"],
                    rows,
                )
            } else {
                let cards: Vec<AnyView> = list
                    .into_iter()
                    .map(|it| poster_card_view(it, app, mass_edit, selected))
                    .collect();
                el("poster-grid", cards)
            };

            let mut alpha_btns = vec![btn_dyn(
                move || {
                    if active_letter.get().is_empty() {
                        "alpha-btn active"
                    } else {
                        "alpha-btn"
                    }
                },
                || false,
                || "*".to_string(),
                move || active_letter.set(String::new()),
            )];
            for ch in "#ABCDEFGHIJKLMNOPQRSTUVWXYZ".chars() {
                let has = letters.contains(&ch);
                let ch_s = ch.to_string();
                let ch_cmp = ch_s.clone();
                let ch_lbl = ch_s.clone();
                alpha_btns.push(btn_dyn(
                    move || {
                        if active_letter.get() == ch_cmp {
                            "alpha-btn active"
                        } else {
                            "alpha-btn"
                        }
                    },
                    move || !has,
                    move || ch_lbl.clone(),
                    move || active_letter.set(ch_s.clone()),
                ));
            }

            el(
                "alpha-wall",
                vec![
                    el("", vec![main_view]),
                    view! { <div class="alpha-rail" aria-label="A to Z index">{alpha_btns}</div> }
                        .into_any(),
                ],
            )
        });

        let mass_bar = show_if(
            move || mass_edit.get() && !selected.get().is_empty(),
            move || {
                el(
                    "mass-bar",
                    vec![
                        span_kids(
                            "",
                            vec![dyn_v(move || {
                                strong_t(format!("{} item(s) selected", selected.get().len()))
                            })],
                        ),
                        el(
                            "flex wrap",
                            vec![
                                btn("btn sm", "Monitor Selected", move || {
                                    let ids: Vec<String> =
                                        selected.get_untracked().into_iter().collect();
                                    fire_post_silent(
                                        app,
                                        "/api/v1/tv/bulk-edit".to_string(),
                                        json!({ "ids": ids, "monitored": true }),
                                        "Set monitored = true",
                                        true,
                                    );
                                }),
                                btn("btn sm danger", "Delete Selected", move || {
                                    let ids: Vec<String> =
                                        selected.get_untracked().into_iter().collect();
                                    let cnt = ids.len();
                                    app.delete_target.set(Some(DeleteTarget {
                                        ids,
                                        label: format!("{cnt} selected items"),
                                    }));
                                }),
                            ],
                        ),
                    ],
                )
            },
        );

        vec![catalog_body, mass_bar].into_any()
    });
    page_kids.push(main_section);

    let add_modal = modal_narrow(add_open, "Add to Library", move || {
        let mut manual_kids = vec![
            div_t("field-label", "Or Add Manually".to_string()),
            input_sig("text", "", "", "Title", manual_title),
        ];
        if kind == "all" {
            manual_kids.push(select_sig(
                "input-sm",
                "",
                vec![
                    ("movie".to_string(), "Movie".to_string()),
                    ("tv".to_string(), "TV Series".to_string()),
                    ("youtube".to_string(), "YouTube".to_string()),
                ],
                manual_kind,
            ));
        }
        manual_kids.push(input_sig(
            "text",
            "",
            "",
            "Root path (optional)",
            manual_root,
        ));
        manual_kids.push(btn("btn primary", "Create Catalog Item", move || {
            let t = manual_title.get_untracked();
            let p = manual_root.get_untracked();
            let k = if kind == "all" {
                manual_kind.get_untracked()
            } else {
                kind.to_string()
            };
            if t.trim().is_empty() {
                return;
            }
            spawn_local(async move {
                match api_post(
                    "/api/v1/library",
                    json!({ "title": t, "kind": k, "root_path": p, "monitored": true }),
                )
                .await
                {
                    Ok(_) => {
                        add_open.set(false);
                        app.toast("ok", "Added");
                        app.trigger_refresh();
                    }
                    Err(e) => app.toast("danger", e.to_string()),
                }
            });
        }));

        vec![
            el(
                "flex",
                vec![
                    input_sig(
                        "text",
                        "",
                        "flex:1;",
                        "Search TMDB / TVDB metadata...",
                        lookup_q,
                    ),
                    btn("btn primary", "Search", move || {
                        let q = lookup_q.get_untracked();
                        let k = if kind == "all" { "tv" } else { kind };
                        spawn_local(async move {
                            if let Ok(v) = api_get(&format!(
                                "/api/v1/metadata/lookup?q={}&kind={k}",
                                url_encode(&q)
                            ))
                            .await
                            {
                                let arr = if let Some(a) = v.as_array() {
                                    a.clone()
                                } else {
                                    arr_field(&v, &["results", "items"]).to_vec()
                                };
                                lookup_results.set(arr);
                            }
                        });
                    }),
                ],
            ),
            el_s(
                "stack",
                "max-height:240px;overflow-y:auto;",
                vec![dyn_v(move || {
                    let rows: Vec<AnyView> = lookup_results
                        .get()
                        .into_iter()
                        .map(|r| {
                            let t = s_field(&r, &["title", "name"]).to_string();
                            let yr = i_field(&r, &["year"]);
                            let rc = r.clone();
                            el(
                                "subbox row",
                                vec![
                                    el(
                                        "",
                                        vec![
                                            strong_t(t),
                                            span_t("field-hint", format!(" ({yr})")),
                                        ],
                                    ),
                                    btn("btn xs primary", "Add", move || {
                                        let mut payload = rc.clone();
                                        if payload.get("kind").is_none() {
                                            payload["kind"] =
                                                json!(if kind == "all" { "movie" } else { kind });
                                        }
                                        spawn_local(async move {
                                            match api_post("/api/v1/library", payload).await {
                                                Ok(_) => {
                                                    add_open.set(false);
                                                    app.toast("ok", "Added to library");
                                                    app.trigger_refresh();
                                                }
                                                Err(e) => app.toast("danger", e.to_string()),
                                            }
                                        });
                                    }),
                                ],
                            )
                        })
                        .collect();
                    rows.into_any()
                })],
            ),
            el("subbox stack", manual_kids),
        ]
        .into_any()
    });
    page_kids.push(add_modal);

    el("page-wrap", page_kids)
}

fn youtube_workspace(app: AppState) -> AnyView {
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

    let toolbar = el(
        "toolbar",
        vec![
            el(
                "toolbar-group",
                vec![
                    input_sig(
                        "text",
                        "input-sm",
                        "width:270px;",
                        "Quick Grab URL (YouTube / feed)...",
                        grab_url,
                    ),
                    select_sig(
                        "input-sm",
                        "",
                        vec![
                            (String::new(), "Default Quality".to_string()),
                            ("2160p".to_string(), "2160p (4K)".to_string()),
                            ("1080p".to_string(), "1080p".to_string()),
                            ("best".to_string(), "Best Available".to_string()),
                            ("audio".to_string(), "Audio Only (M4A/MP3)".to_string()),
                        ],
                        grab_quality,
                    ),
                    btn("btn sm primary", "Quick Grab", move || {
                        let u = grab_url.get_untracked().trim().to_string();
                        let q = grab_quality.get_untracked();
                        if u.is_empty() {
                            return;
                        }
                        spawn_local(async move {
                            match api_post(
                                "/api/v1/youtube/grab",
                                json!({ "url": u, "quality": q }),
                            )
                            .await
                            {
                                Ok(_) => {
                                    grab_url.set(String::new());
                                    app.toast("ok", "Queued Quick Grab");
                                    app.trigger_refresh();
                                }
                                Err(e) => app.toast("danger", e.to_string()),
                            }
                        });
                    }),
                    btn("btn sm", "Poll Enabled", move || {
                        fire_post_silent(
                            app,
                            "/api/v1/youtube/poll".to_string(),
                            json!({}),
                            "Channels polled",
                            true,
                        );
                    }),
                    btn("btn sm", "Run Queue", move || {
                        fire_post_silent(
                            app,
                            "/api/v1/youtube/queue/run".to_string(),
                            json!({}),
                            "Download queue started",
                            true,
                        );
                    }),
                    btn("btn sm", "Connect & OAuth", move || {
                        show_connect.update(|v| *v = !*v)
                    }),
                    btn("btn sm", "Import ytdl-sub YAML", move || {
                        ytdl_yaml_open.set(true)
                    }),
                ],
            ),
            el(
                "toolbar-group",
                vec![dyn_v(move || {
                    let st = yt_status.get();
                    let eng = st.get("engine").cloned().unwrap_or(Value::Null);
                    let dl_ready = b_field(
                        &eng.get("downloader").cloned().unwrap_or(Value::Null),
                        &["ready"],
                    ) || b_field(&st, &["ready"]);
                    let mx_ready = b_field(
                        &eng.get("muxer").cloned().unwrap_or(Value::Null),
                        &["ready"],
                    ) || b_field(&st, &["ready"]);
                    vec![
                        status_badge(
                            if dl_ready { "ok" } else { "warn" },
                            "Stream Engine: Built-in".to_string(),
                        ),
                        status_badge(
                            if mx_ready { "ok" } else { "warn" },
                            "MP4 Remuxer: Built-in".to_string(),
                        ),
                    ]
                    .into_any()
                })],
            ),
        ],
    );

    let kpis = dyn_v(move || {
        let st = yt_status.get();
        let summary = st
            .get("engine")
            .and_then(|e| e.get("summary"))
            .and_then(|x| x.as_str())
            .unwrap_or("Built-in stream downloader & MP4/M4A remuxer ready.")
            .to_string();
        let ch_len = channels.get().len();
        let stats_obj = st.get("stats");
        let vid_total = stats_obj
            .map(|s| i_field(s, &["videos_total"]))
            .unwrap_or(0)
            .max(videos.get().len() as i64);
        let queued = stats_obj
            .map(|s| i_field(s, &["videos_queued"]) + i_field(s, &["videos_downloading"]))
            .unwrap_or(0)
            .max(
                videos
                    .get()
                    .iter()
                    .filter(|v| s_field(v, &["status"]) == "queued")
                    .count() as i64,
            );
        let failed = stats_obj
            .map(|s| i_field(s, &["videos_failed"]))
            .unwrap_or(0)
            .max(
                videos
                    .get()
                    .iter()
                    .filter(|v| s_field(v, &["status"]) == "failed")
                    .count() as i64,
            );
        el(
            "kpi-grid",
            vec![
                kpi_card("Download & Remux Engine", "Built-in".to_string(), summary),
                kpi_card(
                    "Subscribed Channels",
                    ch_len.to_string(),
                    "Auto-mirror selected sources".to_string(),
                ),
                kpi_card(
                    "Queued & Active Downloads",
                    queued.to_string(),
                    format!("{vid_total} total tracked videos"),
                ),
                kpi_card(
                    "Failed Downloads",
                    failed.to_string(),
                    "Retry or inspect cookies".to_string(),
                ),
            ],
        )
    });

    let connect_panel = show_if(
        move || show_connect.get(),
        move || {
            el(
                "card",
                vec![
                    card_head(
                        "YouTube Setup Checklist — Connect & Sync",
                        "Import via Takeout CSV, Browser cookies.txt Sync, or Google OAuth (Device QR / Web)",
                        vec![btn("btn sm", "Hide", move || show_connect.set(false))],
                    ),
                    segmented(
                        vec![
                            ("takeout", "1. Takeout CSV"),
                            ("cookies", "2. Cookies.txt Sync"),
                            ("oauth", "3. Google OAuth"),
                        ],
                        connect_tab,
                    ),
                    dyn_v(move || match connect_tab.get().as_str() {
                        "takeout" => el(
                            "stack",
                            vec![
                                textarea_sig(
                                    "4",
                                    "mono",
                                    "Paste Google Takeout subscriptions.csv or OPML...",
                                    takeout_text,
                                ),
                                el(
                                    "flex",
                                    vec![btn(
                                        "btn primary sm",
                                        "Import Subscriptions",
                                        move || {
                                            let csv = takeout_text.get_untracked();
                                            fire_post(
                                                app,
                                                "/api/v1/youtube/subscriptions/import-takeout"
                                                    .to_string(),
                                                json!({ "content": csv }),
                                                "Imported Takeout subscriptions",
                                                true,
                                            );
                                        },
                                    )],
                                ),
                            ],
                        ),
                        "cookies" => el(
                            "stack",
                            vec![
                                textarea_sig(
                                    "4",
                                    "mono",
                                    "# Netscape HTTP Cookie File...",
                                    cookies_text,
                                ),
                                el(
                                    "flex wrap",
                                    vec![
                                        btn("btn sm", "Seal Cookies in Vault", move || {
                                            let c = cookies_text.get_untracked();
                                            fire_post(
                                                app,
                                                "/api/v1/youtube/cookies".to_string(),
                                                json!({ "cookies_txt": c }),
                                                "Sealed cookies.txt in AES-256-GCM Vault",
                                                false,
                                            );
                                        }),
                                        btn(
                                            "btn primary sm",
                                            "Sync Subscriptions from Cookies",
                                            move || {
                                                let c = cookies_text.get_untracked();
                                                fire_post(
                                                    app,
                                                    "/api/v1/youtube/subscriptions/sync-cookies"
                                                        .to_string(),
                                                    json!({ "cookies_txt": c }),
                                                    "Synced subscriptions via cookies",
                                                    true,
                                                );
                                            },
                                        ),
                                    ],
                                ),
                            ],
                        ),
                        _ => el(
                            "stack",
                            vec![
                                el(
                                    "two-col",
                                    vec![
                                        input_sig(
                                            "text",
                                            "",
                                            "",
                                            "Google OAuth Client ID",
                                            oauth_cid,
                                        ),
                                        input_sig(
                                            "password",
                                            "",
                                            "",
                                            "Client Secret",
                                            oauth_sec,
                                        ),
                                    ],
                                ),
                                el(
                                    "flex wrap",
                                    vec![
                                        btn("btn sm", "Save Credentials", move || {
                                            let cid = oauth_cid.get_untracked();
                                            let sec = oauth_sec.get_untracked();
                                            fire_post(
                                                app,
                                                "/api/v1/youtube/oauth/config".to_string(),
                                                json!({ "client_id": cid, "client_secret": sec }),
                                                "OAuth credentials sealed",
                                                false,
                                            );
                                        }),
                                        btn(
                                            "btn sm primary",
                                            "Device Sign-In (NAS / LAN)",
                                            move || {
                                                spawn_local(async move {
                                                    match api_post(
                                                        "/api/v1/youtube/oauth/device/start",
                                                        json!({}),
                                                    )
                                                    .await
                                                    {
                                                        Ok(v) => device_box.set(v),
                                                        Err(e) => app.toast("danger", e.to_string()),
                                                    }
                                                });
                                            },
                                        ),
                                        btn("btn sm", "Sync Subs Now", move || {
                                            fire_post(
                                                app,
                                                "/api/v1/youtube/subscriptions/sync".to_string(),
                                                json!({}),
                                                "OAuth subscriptions synced",
                                                true,
                                            );
                                        }),
                                    ],
                                ),
                                dyn_v(move || {
                                    let d = device_box.get();
                                    if d.is_null() {
                                        return empty();
                                    }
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
                                    .into_any()
                                }),
                            ],
                        ),
                    }),
                ],
            )
        },
    );

    let subtab_bar = el(
        "row",
        vec![
            segmented(
                vec![
                    ("channels", "Channels"),
                    ("playlists", "Playlists"),
                    ("videos", "Download Queue"),
                    ("presets", "Presets"),
                    ("rss", "Podcasts / RSS"),
                ],
                subtab,
            ),
            el(
                "flex",
                vec![
                    input_sig(
                        "text",
                        "input-sm",
                        "",
                        "Add @handle, URL, or UC...",
                        add_ch_in,
                    ),
                    btn("btn sm primary", "Add Channel", move || {
                        let c = add_ch_in.get_untracked().trim().to_string();
                        if c.is_empty() {
                            return;
                        }
                        spawn_local(async move {
                            match api_post(
                                "/api/v1/youtube/channels",
                                json!({ "input": c, "enabled": true }),
                            )
                            .await
                            {
                                Ok(_) => {
                                    add_ch_in.set(String::new());
                                    app.toast("ok", "Channel added");
                                    app.trigger_refresh();
                                }
                                Err(e) => app.toast("danger", e.to_string()),
                            }
                        });
                    }),
                ],
            ),
        ],
    );

    let tab_body = dyn_v(move || match subtab.get().as_str() {
        "videos" => {
            let rows: Vec<AnyView> = videos
                .get()
                .into_iter()
                .map(|v| {
                    let id = s_field(&v, &["id", "video_id"]).to_string();
                    let title = s_field(&v, &["title"]).to_string();
                    let ch = s_field(&v, &["channel_title", "channel_id"]).to_string();
                    let st = s_field(&v, &["status"]).to_string();
                    tr_cells(vec![
                        td_t("", title),
                        td_t("", ch),
                        td_v("", span_t("badge info", st)),
                        td_v(
                            "",
                            btn("btn xs primary", "Download", move || {
                                fire_post_silent(
                                    app,
                                    format!("/api/v1/youtube/videos/{}/action", url_encode(&id)),
                                    json!({ "action": "download" }),
                                    "",
                                    true,
                                );
                            }),
                        ),
                    ])
                })
                .collect();
            table_view(&["Title", "Channel", "Status", "Action"], rows)
        }
        "playlists" => {
            let cards: Vec<AnyView> = playlists
                .get()
                .into_iter()
                .map(|p| {
                    el(
                        "card",
                        vec![
                            strong_t(s_field(&p, &["title", "name"]).to_string()),
                            div_t("field-hint", s_field(&p, &["url", "id"]).to_string()),
                        ],
                    )
                })
                .collect();
            el("auto-grid", cards)
        }
        "presets" => {
            let cards: Vec<AnyView> = presets
                .get()
                .into_iter()
                .map(|p| {
                    let title = s_field(&p, &["name", "id"]).to_string();
                    el("card", vec![strong_t(title), structured(p, "", false)])
                })
                .collect();
            el("auto-grid", cards)
        }
        "rss" => {
            let cards: Vec<AnyView> = rss_feeds
                .get()
                .into_iter()
                .map(|f| {
                    el(
                        "card",
                        vec![
                            strong_t(s_field(&f, &["title", "name"]).to_string()),
                            div_t("field-hint", s_field(&f, &["url"]).to_string()),
                        ],
                    )
                })
                .collect();
            el("auto-grid", cards)
        }
        _ => {
            let cards: Vec<AnyView> = channels
                .get()
                .into_iter()
                .map(|ch| {
                    let id = s_field(&ch, &["id", "channel_id"]).to_string();
                    let title = s_field(&ch, &["title", "name"]).to_string();
                    let handle = s_field(&ch, &["handle", "url"]).to_string();
                    let enabled = b_field(&ch, &["enabled", "auto_download"]);
                    let id_p = id.clone();
                    el(
                        "card",
                        vec![
                            el(
                                "row",
                                vec![
                                    el_s(
                                        "",
                                        "min-width:0;",
                                        vec![
                                            div_ts("trunc", "font-weight:600;", title),
                                            div_t("field-hint trunc", handle),
                                        ],
                                    ),
                                    status_badge(
                                        if enabled { "ok" } else { "info" },
                                        if enabled { "Active" } else { "Paused" }.to_string(),
                                    ),
                                ],
                            ),
                            el(
                                "flex",
                                vec![
                                    btn(
                                        "btn xs",
                                        if enabled { "Disable" } else { "Enable" },
                                        move || {
                                            fire_post_silent(
                                                app,
                                                "/api/v1/youtube/channels/bulk-select".to_string(),
                                                json!({ "ids": [id], "enabled": !enabled }),
                                                "",
                                                true,
                                            );
                                        },
                                    ),
                                    btn("btn xs primary", "Poll Now", move || {
                                        fire_post_silent(
                                            app,
                                            format!(
                                                "/api/v1/youtube/channels/{}/poll",
                                                url_encode(&id_p)
                                            ),
                                            json!({}),
                                            "Channel polled",
                                            true,
                                        );
                                    }),
                                ],
                            ),
                        ],
                    )
                })
                .collect();
            el("auto-grid", cards)
        }
    });

    let yaml_modal = modal_narrow(ytdl_yaml_open, "Import ytdl-sub YAML", move || {
        vec![
            textarea_sig(
                "8",
                "mono",
                "Paste ytdl-sub subscriptions.yaml...",
                ytdl_yaml_txt,
            ),
            btn("btn primary", "Import YAML", move || {
                let yaml = ytdl_yaml_txt.get_untracked();
                spawn_local(async move {
                    match api_post("/api/v1/youtube/import-ytdl-sub", json!({ "yaml": yaml }))
                        .await
                    {
                        Ok(_) => {
                            ytdl_yaml_open.set(false);
                            app.toast("ok", "ytdl-sub YAML imported");
                            app.trigger_refresh();
                        }
                        Err(e) => app.toast("danger", e.to_string()),
                    }
                });
            }),
        ]
        .into_any()
    });

    el(
        "page-wrap",
        vec![toolbar, kpis, connect_panel, subtab_bar, tab_body, yaml_modal],
    )
}

fn collections_workspace(app: AppState) -> AnyView {
    let rules = RwSignal::new(Vec::<Value>::new());
    let overlays = RwSignal::new(Value::Null);
    let diff_out = RwSignal::new(Value::Null);
    let plex_configured = RwSignal::new(Option::<bool>::None);
    let yaml_open = RwSignal::new(false);
    let yaml_txt = RwSignal::new(String::new());
    let preview_id = RwSignal::new(String::new());
    let preview_out = RwSignal::new(Value::Null);

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let mods = app.modules.get();
        let plex_running = !mods.is_empty() && app.is_module_running("plex");
        if !mods.is_empty() && !plex_running {
            plex_configured.set(Some(false));
        }
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/collections/rules").await {
                rules.set(arr_field(&v, &["rules", "collections", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/collections/overlays").await {
                overlays.set(v);
            }
            if plex_running {
                if let Ok(v) = api_get("/api/v1/plex/status").await {
                    plex_configured.set(Some(b_field(&v, &["configured"])));
                }
            }
        });
    });

    let toolbar = el(
        "toolbar",
        vec![el(
            "toolbar-group",
            vec![
                btn("btn sm", "Dry-Run Diff", move || {
                    spawn_local(async move {
                        match api_post("/api/v1/collections/dry-run", json!({})).await {
                            Ok(v) => {
                                let local_only =
                                    v.get("plex_configured").and_then(Value::as_bool) == Some(false);
                                if local_only {
                                    plex_configured.set(Some(false));
                                }
                                preview_out.set(Value::Null);
                                diff_out.set(v);
                                if local_only {
                                    app.toast(
                                        "info",
                                        "Local collection rule preview ready (Plex not configured)",
                                    );
                                } else {
                                    app.toast("ok", "Dry-run diff ready");
                                }
                            }
                            Err(e) => {
                                if e.status == 400 && plex_configured.get_untracked() != Some(true)
                                {
                                    app.toast(
                                        "warn",
                                        "Configure Plex server URL & token before syncing with Plex",
                                    );
                                } else {
                                    app.toast("danger", e.to_string());
                                }
                            }
                        }
                    });
                }),
                btn("btn sm primary", "Sync to Plex", move || {
                    if plex_configured.get_untracked() == Some(false) {
                        app.toast(
                            "warn",
                            "Configure Plex URL & token in Operations → Plex Server before syncing to Plex",
                        );
                        return;
                    }
                    fire_post(
                        app,
                        "/api/v1/collections/sync".to_string(),
                        json!({}),
                        "Collections synced to Plex",
                        false,
                    );
                }),
                btn("btn sm", "Import Collections YAML", move || {
                    yaml_open.set(true)
                }),
                btn("btn sm", "Apply Overlays", move || {
                    fire_post(
                        app,
                        "/api/v1/collections/overlays/apply".to_string(),
                        json!({}),
                        "Overlays applied",
                        true,
                    );
                }),
                btn("btn sm danger", "Revert Overlays", move || {
                    app.danger_confirm.set(Some(crate::state::DangerConfirmReq {
                        title: "Revert All Poster Overlays".to_string(),
                        subtitle: "Restores clean original posters across the catalog".to_string(),
                        blast_summary:
                            "Reverts rendered overlay badges back to clean original poster artwork."
                                .to_string(),
                        confirm_label: "Revert Overlays".to_string(),
                        endpoint: "/api/v1/collections/overlays/reset".to_string(),
                        method: "POST".to_string(),
                        payload: json!({}),
                        on_done_msg: "Overlays reverted to clean originals".to_string(),
                    }));
                }),
            ],
        )],
    );

    let rules_card = el(
        "card",
        vec![
            div_t("card-title", "Collection & Overlay Rules".to_string()),
            dyn_v(move || {
                let list = rules.get();
                if list.is_empty() {
                    return empty_state(
                        "No collection rules configured",
                        "Import YAML or add declarative rules.",
                    );
                }
                let rows: Vec<AnyView> = list
                    .into_iter()
                    .map(|r| {
                        let id = s_field(&r, &["id", "name"]).to_string();
                        let name = s_field(&r, &["name", "title"]).to_string();
                        let enabled = b_field(&r, &["enabled"]);
                        el(
                            "subbox row",
                            vec![
                                el("", vec![strong_t(name)]),
                                btn(
                                    if enabled { "btn xs primary" } else { "btn xs" },
                                    if enabled { "Enabled" } else { "Disabled" },
                                    move || {
                                        fire_put_silent(
                                            app,
                                            format!(
                                                "/api/v1/collections/rules/{}",
                                                url_encode(&id)
                                            ),
                                            json!({ "enabled": !enabled }),
                                            true,
                                        );
                                    },
                                ),
                            ],
                        )
                    })
                    .collect();
                el("stack", rows)
            }),
        ],
    );

    let overlay_card = el(
        "card",
        vec![
            div_t("card-title", "Dry-Run Diff & Overlay Studio".to_string()),
            el(
                "flex",
                vec![
                    input_sig(
                        "text",
                        "",
                        "flex:1;",
                        "Catalog Item ID for clean-vs-overlay preview...",
                        preview_id,
                    ),
                    btn("btn sm primary", "Preview Overlay", move || {
                        let id = preview_id.get_untracked();
                        if id.trim().is_empty() {
                            return;
                        }
                        spawn_local(async move {
                            if let Ok(v) = api_post(
                                &format!(
                                    "/api/v1/collections/overlays/preview/{}",
                                    url_encode(&id)
                                ),
                                json!({}),
                            )
                            .await
                            {
                                preview_out.set(v);
                            }
                        });
                    }),
                ],
            ),
            dyn_v(move || {
                let prev = preview_out.get();
                let diff = diff_out.get();
                let ov = overlays.get();
                if !prev.is_null() {
                    let clean_url =
                        s_field(&prev, &["clean_url", "original_url", "poster_url"]).to_string();
                    let overlaid_url =
                        s_field(&prev, &["overlaid_url", "preview_url", "rendered_url"])
                            .to_string();
                    let mut kids = Vec::new();
                    if !clean_url.is_empty() || !overlaid_url.is_empty() {
                        let mut thumbs = Vec::new();
                        if !clean_url.is_empty() {
                            thumbs.push(overlay_thumb("Clean Original", clean_url, "Clean poster"));
                        }
                        if !overlaid_url.is_empty() {
                            thumbs.push(overlay_thumb(
                                "Rendered Overlay",
                                overlaid_url,
                                "Overlaid poster",
                            ));
                        }
                        kids.push(el("overlay-compare", thumbs));
                    }
                    kids.push(structured(prev, "", true));
                    el("stack", kids)
                } else if !diff.is_null() {
                    let local_only =
                        diff.get("plex_configured").and_then(Value::as_bool) == Some(false);
                    let note = s_field(&diff, &["note"]).to_string();
                    let mut kids = Vec::new();
                    if local_only {
                        let msg = if note.is_empty() {
                            "Plex is not configured — showing local catalog rule preview."
                                .to_string()
                        } else {
                            note
                        };
                        kids.push(
                            view! {
                                <div class="banner info" role="status">
                                    <span>{msg}</span>
                                </div>
                            }
                            .into_any(),
                        );
                    }
                    kids.push(structured(diff, "No dry-run differences.", true));
                    el("stack", kids)
                } else {
                    structured(
                        ov,
                        "Configure overlay templates or enter a catalog ID above to preview.",
                        true,
                    )
                }
            }),
        ],
    );

    let yaml_modal = modal_narrow(yaml_open, "Import Collections YAML", move || {
        vec![
            textarea_sig("8", "mono", "Paste collections YAML...", yaml_txt),
            btn("btn primary", "Import", move || {
                let y = yaml_txt.get_untracked();
                spawn_local(async move {
                    match api_post("/api/v1/collections/import-yaml", json!({ "yaml": y })).await {
                        Ok(_) => {
                            yaml_open.set(false);
                            app.toast("ok", "YAML imported");
                            app.trigger_refresh();
                        }
                        Err(e) => app.toast("danger", e.to_string()),
                    }
                });
            }),
        ]
        .into_any()
    });

    let plex_banner = dyn_v(move || {
        if plex_configured.get() != Some(false) {
            return empty();
        }
        view! {
            <div class="banner info" role="status">
                <span>
                    "Plex server is not configured — Dry-Run Diff runs a local catalog rule preview; configure Plex to diff and sync live Plex collections."
                </span>
                <button
                    class="btn xs primary"
                    type="button"
                    on:click=move |_| app.navigate(Route::Ops(OpsTab::Plex))
                >
                    "Configure Plex"
                </button>
            </div>
        }
        .into_any()
    });

    el(
        "page-wrap",
        vec![
            toolbar,
            plex_banner,
            el("two-col", vec![rules_card, overlay_card]),
            yaml_modal,
        ],
    )
}
