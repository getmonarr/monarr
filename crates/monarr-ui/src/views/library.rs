use crate::api::{
    api_delete, api_get, api_post, api_put, arr_field, b_field, copy_to_clipboard, fmt_bytes,
    fmt_duration, fmt_fixed0, fmt_fixed2, format_local_time_parts, i_field, item_completion_pct,
    item_poster_url, s_field, url_encode, window,
};
use crate::components::dom::*;
use crate::json_lite::{json, Value};
use crate::state::{
    AppState, DangerConfirmReq, DeleteTarget, DetailTarget, LibraryTab, OpsTab, Route,
};
use leptos::prelude::*;
use std::cell::Cell;
use std::collections::BTreeSet;
use std::rc::Rc;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::{spawn_local, JsFuture};

const MAX_UPLOAD_BYTES: f64 = 2.0 * 1024.0 * 1024.0;

fn read_text_file_bounded(
    app: AppState,
    file: web_sys::File,
    target_text: RwSignal<String>,
    target_label: RwSignal<String>,
) {
    let name = file.name();
    let size = file.size();
    if size > MAX_UPLOAD_BYTES {
        let mib = size / (1024.0 * 1024.0);
        app.toast(
            "danger",
            crate::api::sbuf!(
                "File '",
                name,
                "' (",
                fmt_fixed2(mib),
                " MiB) exceeds the 2 MiB upload limit."
            ),
        );
        return;
    }
    let blob: &web_sys::Blob = file.as_ref();
    let promise = blob.text();
    spawn_local(async move {
        match JsFuture::from(promise).await {
            Ok(val) => {
                let text = val.as_string().unwrap_or_default();
                if text.trim().is_empty() {
                    app.toast(
                        "warn",
                        crate::api::fmt_wrap("Selected file '", &(name), "' is empty."),
                    );
                } else {
                    let _ = target_text.try_set(text);
                    let _ = target_label.try_set(crate::api::sbuf!(
                        name,
                        " (",
                        fmt_bytes(size.max(0.0) as u64),
                        ")"
                    ));
                    app.toast("info", crate::api::fmt_wrap("Loaded '", &(name), "'"));
                }
            }
            Err(e) => app.toast(
                "danger",
                crate::api::sbuf!("Failed reading '", name, "': ", crate::api::js_err_msg(&e)),
            ),
        }
    });
}

fn file_upload_row(
    app: AppState,
    accept: &'static str,
    hint: &'static str,
    target_text: RwSignal<String>,
    loaded_label: RwSignal<String>,
) -> AnyView {
    view! {
        <div class="file-drop-row subbox">
            <div class="row g-8">
                <input
                    type="file"
                    accept=accept
                    on:change=move |ev| {
                        if let Some(input) = ev
                            .target()
                            .and_then(|t| t.dyn_into::<web_sys::HtmlInputElement>().ok())
                        {
                            if let Some(file) = input.files().and_then(|fl| fl.get(0)) {
                                read_text_file_bounded(app, file, target_text, loaded_label);
                            }
                            input.set_value("");
                        }
                    }
                />
                <span class="field-hint">
                    {move || {
                        let lbl = loaded_label.get();
                        if lbl.is_empty() {
                            hint.to_string()
                        } else {
                            crate::api::fmt_pre("Loaded: ", &(lbl))
                        }
                    }}
                </span>
            </div>
        </div>
    }
    .into_any()
}

async fn sleep_ms(ms: i32) {
    let promise = js_sys::Promise::new(&mut |resolve, _reject| {
        let _ = window().set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms);
    });
    let _ = JsFuture::from(promise).await;
}

fn parse_js_json(val: &wasm_bindgen::JsValue) -> Option<Value> {
    if let Some(s) = val.as_string() {
        return crate::json_lite::from_str(&s).ok();
    }
    let s = js_sys::JSON::stringify(val).ok()?.as_string()?;
    crate::json_lite::from_str(&s).ok()
}

fn is_safe_http_url(u: &str) -> bool {
    u.starts_with("https://") || u.starts_with("http://")
}

fn time_cell_view(raw: &str) -> AnyView {
    let (rel, disp, tip) = format_local_time_parts(raw);
    if rel == "—" && disp.is_empty() {
        return span_t("field-hint", "—".to_string());
    }
    let primary = if rel.is_empty() { disp.clone() } else { rel };
    view! {
        <div class="time-cell" title=tip>
            <span>{primary}</span>
            {(!disp.is_empty()).then(|| view! { <span class="field-hint">{disp}</span> })}
        </div>
    }
    .into_any()
}

fn redact_preview_json(mut v: Value) -> Value {
    if let Some(obj) = v.as_object_mut() {
        for key in ["jpeg_base64", "image_base64", "bytes_base64"] {
            if obj.get(key).is_some_and(Value::is_string) {
                obj.insert(key.to_string(), json!("[base64 image omitted]"));
            }
        }
    }
    v
}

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
            {icon(ico, 15)}
            <span>{lbl}</span>
        </button>
    }
    .into_any()
}

fn path_has_yt(p: &str) -> bool {
    p.contains("/youtube/")
        || p.contains("\\youtube\\")
        || p.split(['/', '\\'])
            .any(|seg| seg.eq_ignore_ascii_case("youtube") || seg.eq_ignore_ascii_case("yt"))
}

fn item_is_podcast(it: &Value) -> bool {
    let k = s_field(it, &["kind", "media_kind"]);
    let ft = it
        .get("metadata_json")
        .and_then(|m| m.get("feed_type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    k.eq_ignore_ascii_case("podcast") || ft.eq_ignore_ascii_case("podcast")
}

fn item_is_youtube(it: &Value) -> bool {
    let k = s_field(it, &["kind", "media_kind"]);
    let meta = it.get("metadata_json");
    let explicit = k.eq_ignore_ascii_case("youtube")
        || b_field(it, &["is_youtube"])
        || meta.is_some_and(|m| b_field(m, &["is_youtube"]))
        || s_field(it, &["network"]).eq_ignore_ascii_case("youtube")
        || meta.is_some_and(|m| s_field(m, &["network"]).eq_ignore_ascii_case("youtube"))
        || path_has_yt(s_field(it, &["root_path"]))
        || meta.is_some_and(|m| path_has_yt(s_field(m, &["root_folder_path"])));
    explicit || (k.eq_ignore_ascii_case("channel_feed") && !item_is_podcast(it))
}

fn kind_badge_spec(it: &Value) -> (&'static str, &'static str) {
    if item_is_youtube(it) {
        ("badge danger", "YouTube")
    } else if item_is_podcast(it) {
        ("badge violet", "Podcast")
    } else {
        match s_field(it, &["kind", "media_kind"])
            .to_ascii_lowercase()
            .as_str()
        {
            "tv" | "series" => ("badge info", "TV"),
            "movie" | "movies" => ("badge ok", "Movie"),
            "channel_feed" | "feed" => ("badge accent", "Feed"),
            "music" => ("badge", "Music"),
            "book" | "audiobook" => ("badge", "Book"),
            _ => ("badge", "Media"),
        }
    }
}

fn modal_box(
    open: RwSignal<bool>,
    title: &'static str,
    body: impl Fn() -> AnyView + Send + Sync + 'static,
) -> AnyView {
    let body = std::sync::Arc::new(body);
    show_if(
        move || open.get(),
        move || {
            let inner = body();
            view! {
                <div class="backdrop" on:click=move |_| open.set(false)>
                    <div class="modal-card" role="dialog" aria-modal="true" on:click=move |ev| ev.stop_propagation()>
                        <div class="modal-head">
                            <h3>{title}</h3>
                            {btn("btn sm", "Close", move || open.set(false))}
                        </div>
                        <div class="modal-body">{inner}</div>
                    </div>
                </div>
            }
            .into_any()
        },
    )
}

fn push_unique(vec: &mut Vec<String>, s: &str) {
    let t = s.trim();
    if !t.is_empty() && !vec.iter().any(|x| x == t) {
        vec.push(t.to_string());
    }
}

fn collect_roots_from_config(cfg: &Value, out: &mut Vec<String>) {
    if let Some(m) = cfg.get("media") {
        for k in ["tv_root", "movie_root", "music_root", "book_root"] {
            push_unique(out, s_field(m, &[k]));
        }
        for r in arr_field(m, &["discovery_roots"]) {
            if let Some(s) = r.as_str() {
                push_unique(out, s);
            }
        }
    }
    if let Some(st) = cfg.get("storage") {
        for r in arr_field(st, &["media_roots"]) {
            if let Some(s) = r.as_str() {
                push_unique(out, s);
            }
        }
    }
    if let Some(feeds) = cfg.get("arr").and_then(|a| a.get("feeds")) {
        push_unique(out, s_field(feeds, &["root_path"]));
    }
}

fn poster_card_view(
    it: Value,
    app: AppState,
    mass_edit: RwSignal<bool>,
    selected: RwSignal<BTreeSet<String>>,
    show_kind_badge: bool,
) -> AnyView {
    let id = s_field(&it, &["id"]).to_string();
    let title = s_field(&it, &["title"]).to_string();
    let yr = i_field(&it, &["year"]);
    let poster = item_poster_url(&it);
    let mon = b_field(&it, &["monitored"]);
    let pct = item_completion_pct(&it);
    let (k_cls, k_lbl) = kind_badge_spec(&it);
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
    let mut right_corner: Vec<AnyView> = Vec::new();
    if show_kind_badge {
        right_corner.push(span_t(k_cls, k_lbl.to_string()));
    }
    if mass_edit.get() {
        right_corner.push(
            view! { <input type="checkbox" prop:checked=is_sel on:click=move |ev| ev.stop_propagation() /> }
                .into_any(),
        );
    }
    if !right_corner.is_empty() {
        corner.push(el("flex g-4 ai-c", right_corner));
    }
    let pct_str = fmt_fixed0(pct);
    let sub_txt = if yr > 0 {
        crate::api::sbuf!(yr, " · ", pct_str, "%")
    } else {
        crate::api::fmt_suf(&(pct_str), "%")
    };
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
                    <div class="poster-progress-bar" style:width=cat2(&pct_str, "%")></div>
                </div>
            </div>
            <div class="poster-meta">
                <div class="poster-title sensitive-text">{title}</div>
                <div class="poster-sub">{sub_txt}</div>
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

pub fn library_view(tab: Signal<LibraryTab>) -> AnyView {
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
        (LibraryTab::Schedule, "Schedule", IconKind::Schedule),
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
                LibraryTab::Schedule => crate::views::schedule::schedule_view(),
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
    let lookup_kind = RwSignal::new(if kind == "movie" {
        "movie".to_string()
    } else {
        "tv".to_string()
    });
    let lookup_results = RwSignal::new(Vec::<Value>::new());
    let lookup_busy = RwSignal::new(false);
    let lookup_err = RwSignal::new(Option::<String>::None);
    let lookup_note = RwSignal::new(Option::<String>::None);
    let lookup_ran = RwSignal::new(false);
    let root_choices = RwSignal::new(Vec::<String>::new());
    let selected_root = RwSignal::new(String::new());
    let profile_choices = RwSignal::new(vec!["default".to_string()]);
    let selected_profile = RwSignal::new("default".to_string());
    let add_monitored = RwSignal::new(true);
    let search_after_add = RwSignal::new(false);
    let add_busy = RwSignal::new(false);
    let options_loaded = RwSignal::new(false);
    let manual_open = RwSignal::new(false);
    let manual_title = RwSignal::new(String::new());
    let manual_root = RwSignal::new(String::new());
    let manual_year = RwSignal::new(String::new());
    let manual_ext_id = RwSignal::new(String::new());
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
        let q = search.get().trim().to_ascii_lowercase();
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
                if kind == "all" && kf != "all" {
                    let ok = match kf.as_str() {
                        "youtube" => item_is_youtube(it),
                        "podcast" => item_is_podcast(it),
                        _ => it_kind.eq_ignore_ascii_case(&kf),
                    };
                    if !ok {
                        return false;
                    }
                }
                if !q.is_empty() && !title.to_ascii_lowercase().contains(&q) {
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
            if k == "channel_feed" && (item_is_youtube(&it) || item_is_podcast(&it)) {
                continue;
            }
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
                        add_open.set(true);
                        if !options_loaded.get_untracked() {
                            options_loaded.set(true);
                            spawn_local(async move {
                                let mut roots = Vec::new();
                                if let Ok(cfg) = api_get("/api/v1/config").await {
                                    collect_roots_from_config(&cfg, &mut roots);
                                }
                                if let Ok(st) = api_get("/api/v1/storage/stats").await {
                                    for key in ["media_roots", "effective_roots"] {
                                        for r in arr_field(&st, &[key]) {
                                            if let Some(s) = r.as_str() {
                                                push_unique(&mut roots, s);
                                            }
                                        }
                                    }
                                }
                                root_choices.set(roots);

                                let mut profs = vec!["default".to_string()];
                                for k in ["tv", "movie"] {
                                    if let Ok(v) = api_get(&crate::api::fmt_pre(
                                        "/api/v1/profiles/quality?kind=",
                                        &(k),
                                    ))
                                    .await
                                    {
                                        for p in arr_field(&v, &["profiles", "items"]) {
                                            push_unique(&mut profs, s_field(p, &["name"]));
                                        }
                                    }
                                }
                                if let Ok(v) = api_get("/api/v1/policy/bundles").await {
                                    for b in arr_field(&v, &["bundles", "items"]) {
                                        if let Some(pn) = b
                                            .pointer("/profile/name")
                                            .or_else(|| b.pointer("/spec/profile_name"))
                                            .and_then(Value::as_str)
                                        {
                                            push_unique(&mut profs, pn);
                                        }
                                    }
                                }
                                profile_choices.set(profs);
                            });
                        }
                    }),
                    btn("btn sm", "RSS Sync", move || {
                        fire_post(
                            app,
                            rss_ep.to_string(),
                            json!({}),
                            "RSS sync triggered",
                            false,
                        );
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
                        move || {
                            if mass_edit.get() {
                                "btn sm primary"
                            } else {
                                "btn sm"
                            }
                        },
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
                    input_sig("search", "input-sm w-200", "Filter title...", search),
                    select_sig(
                        "input-sm",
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
                            move || {
                                if kind_filter.get() == kcmp {
                                    "chip active"
                                } else {
                                    "chip"
                                }
                            },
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
                    div_t("card-title", crate::api::fmt_pre("Movies — ", &(sub_name))),
                    el(
                        "auto-grid",
                        vec![dyn_v(move || {
                            let cards: Vec<AnyView> = movie_extra
                                .get()
                                .into_iter()
                                .map(|x| {
                                    let t = s_field(&x, &["title", "name"]).to_string();
                                    let sub =
                                        s_field(&x, &["overview", "reason", "status"]).to_string();
                                    el("subbox", vec![div_t("fw-600", t), div_t("field-hint", sub)])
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
                return el("skeleton h-220", vec![]);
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
                        let (k_cls, k_lbl) = kind_badge_spec(&it);
                        let yr = i_field(&it, &["year"]);
                        let mon = b_field(&it, &["monitored"]);
                        let qp = s_field(&it, &["quality_profile"]).to_string();
                        let pct = item_completion_pct(&it);
                        tr_clickable(
                            vec![
                                td_v("", sensitive(title)),
                                td_v("", span_t(k_cls, k_lbl.to_string())),
                                td_t(
                                    "mono",
                                    if yr > 0 {
                                        yr.to_string()
                                    } else {
                                        "-".to_string()
                                    },
                                ),
                                td_v(
                                    "",
                                    status_badge(
                                        if mon { "ok" } else { "info" },
                                        if mon { "Yes" } else { "No" }.to_string(),
                                    ),
                                ),
                                td_t("mono", crate::api::fmt_suf(&(fmt_fixed0(pct)), "%")),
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
                let show_kb = kind == "all";
                let cards: Vec<AnyView> = list
                    .into_iter()
                    .map(|it| poster_card_view(it, app, mass_edit, selected, show_kb))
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
                                strong_t(crate::api::fmt_suf(
                                    &(selected.get().len()),
                                    " item(s) selected",
                                ))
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
                                        label: crate::api::fmt_suf(&(cnt), " selected items"),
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

    let run_lookup = move || {
        let q = lookup_q.get_untracked().trim().to_string();
        if q.is_empty() {
            lookup_err.set(Some("Enter a title to search.".to_string()));
            return;
        }
        let k = if kind == "all" {
            lookup_kind.get_untracked()
        } else {
            kind.to_string()
        };
        lookup_busy.set(true);
        lookup_err.set(None);
        lookup_note.set(None);
        spawn_local(async move {
            let ep = crate::api::sbuf!("/api/v1/metadata/lookup?q=", url_encode(&q), "&kind=", k);
            let res = api_get(&ep).await;
            lookup_busy.set(false);
            lookup_ran.set(true);
            match res {
                Ok(v) => {
                    let note = s_field(&v, &["note"]).trim().to_string();
                    lookup_note.set((!note.is_empty()).then_some(note));
                    let arr = if let Some(a) = v.as_array() {
                        a.clone()
                    } else {
                        arr_field(&v, &["candidates", "results", "items"]).to_vec()
                    };
                    if arr.is_empty() {
                        manual_open.set(true);
                        if manual_title.get_untracked().trim().is_empty() {
                            manual_title.set(q);
                        }
                    }
                    lookup_results.set(arr);
                }
                Err(e) => {
                    lookup_err.set(Some(e.to_string()));
                    lookup_results.set(Vec::new());
                }
            }
        });
    };

    let submit_add = move |payload: Value, refresh_bg: bool| {
        let do_search = search_after_add.get_untracked();
        add_busy.set(true);
        spawn_local(async move {
            match api_post("/api/v1/library", payload).await {
                Ok(created) => {
                    add_busy.set(false);
                    add_open.set(false);
                    app.toast("ok", "Added to library");
                    app.trigger_refresh();
                    let new_id = s_field(&created, &["id"]).to_string();
                    if refresh_bg && !new_id.is_empty() {
                        let refresh_id = new_id.clone();
                        spawn_local(async move {
                            let _ = api_post(
                                "/api/v1/metadata/refresh",
                                json!({ "item_id": refresh_id, "force": true }),
                            )
                            .await;
                            app.trigger_refresh();
                        });
                    }
                    if do_search && !new_id.is_empty() {
                        let sid = new_id.clone();
                        spawn_local(async move {
                            match api_post(
                                &crate::api::fmt_wrap(
                                    "/api/v1/library/",
                                    &(url_encode(&sid)),
                                    "/search",
                                ),
                                json!({}),
                            )
                            .await
                            {
                                Ok(v) => {
                                    let cnt = v.as_array().map_or(0, Vec::len);
                                    app.toast(
                                        "info",
                                        crate::api::fmt_wrap(
                                            "Missing search found ",
                                            &(cnt),
                                            " release(s)",
                                        ),
                                    );
                                }
                                Err(e) => app.toast(
                                    "warn",
                                    crate::api::fmt_pre("Added, but search failed: ", &(e)),
                                ),
                            }
                        });
                    }
                }
                Err(e) => {
                    add_busy.set(false);
                    app.toast("danger", e.to_string());
                }
            }
        });
    };

    let chosen_root = move || -> Option<String> {
        let sel = selected_root.get_untracked();
        let trimmed = if sel == "__custom__" {
            manual_root.get_untracked().trim().to_string()
        } else {
            sel.trim().to_string()
        };
        (!trimmed.is_empty()).then_some(trimmed)
    };

    let add_modal = modal_box(add_open, "Add to Library", move || {
        let search_input = view! {
            <input
                type="text"
                class="f-180"
                placeholder="Search TMDB / TVMaze metadata..."
                prop:value=move || lookup_q.get()
                on:input=move |ev| lookup_q.set(event_target_value(&ev))
                on:keydown=move |ev| {
                    if ev.key() == "Enter" {
                        run_lookup();
                    }
                }
            />
        }
        .into_any();

        let mut search_bar_kids = vec![search_input];
        if kind == "all" {
            search_bar_kids.push(select_sig(
                "input-sm",
                vec![
                    ("tv".to_string(), "TV".to_string()),
                    ("movie".to_string(), "Movie".to_string()),
                ],
                lookup_kind,
            ));
        }
        search_bar_kids.push(btn_dyn(
            || "btn primary",
            move || lookup_busy.get(),
            move || {
                if lookup_busy.get() {
                    "Searching...".to_string()
                } else {
                    "Search".to_string()
                }
            },
            run_lookup,
        ));

        let status_banners = dyn_v(move || {
            let mut kids = Vec::new();
            if let Some(err) = lookup_err.get() {
                kids.push(div_t("banner danger", err));
            }
            if let Some(note) = lookup_note.get() {
                kids.push(div_t("banner info", note));
            }
            if lookup_busy.get() {
                kids.push(div_t(
                    "field-hint",
                    "Searching metadata providers...".to_string(),
                ));
            } else if lookup_ran.get()
                && lookup_results.get().is_empty()
                && lookup_err.get().is_none()
            {
                kids.push(div_t(
                    "banner warn",
                    "No metadata matches found — expand or complete Add Manually below."
                        .to_string(),
                ));
            }
            el("stack", kids)
        });

        let results_list = el(
            "stack scroll-sm ofy-auto",
            vec![dyn_v(move || {
                let rows: Vec<AnyView> = lookup_results
                    .get()
                    .into_iter()
                    .map(|r| {
                        let t = s_field(&r, &["title", "name"]).to_string();
                        let yr = i_field(&r, &["year"]);
                        let poster = s_field(&r, &["poster_url"]).to_string();
                        let net =
                            s_field(&r, &["network_or_studio", "network", "studio"]).to_string();
                        let prov = s_field(&r, &["provider"]).to_string();
                        let ov = s_field(&r, &["overview"]).to_string();
                        let mut cid = s_field(&r, &["catalog_item_id"]).to_string();
                        let in_lib = b_field(&r, &["in_library"]) || !cid.is_empty();
                        if in_lib && cid.is_empty() {
                            if let Some(found) = items.get_untracked().into_iter().find(|it| {
                                s_field(it, &["title"])
                                    .trim()
                                    .eq_ignore_ascii_case(t.trim())
                            }) {
                                cid = s_field(&found, &["id"]).to_string();
                            }
                        }
                        let rc = r.clone();

                        let thumb = if poster.is_empty() {
                            div_t("poster-fallback thumb-sm-ph", t.chars().take(12).collect())
                        } else {
                            let alt = t.clone();
                            view! {
                                <img
                                    src=poster
                                    alt=alt
                                    loading="lazy"
                                    class="thumb-sm"
                                />
                            }
                            .into_any()
                        };

                        let heading = if yr > 0 {
                            crate::api::sbuf!(t, " (", yr, ")")
                        } else {
                            t.clone()
                        };
                        let meta_line = match (net.is_empty(), prov.is_empty()) {
                            (false, false) => crate::api::sbuf!(net, " · ", prov),
                            (false, true) => net,
                            (true, false) => prov,
                            (true, true) => String::new(),
                        };

                        let mut info_kids = vec![strong_t(heading)];
                        if !meta_line.is_empty() {
                            info_kids.push(div_t("field-hint", meta_line));
                        }
                        if !ov.is_empty() {
                            info_kids.push(div_t("field-hint clamp-2", ov));
                        }

                        let action = if in_lib && !cid.is_empty() {
                            let cid_open = cid.clone();
                            btn_s("badge ok", "In Library".to_string(), move || {
                                add_open.set(false);
                                app.detail_target.set(Some(DetailTarget {
                                    item_id: cid_open.clone(),
                                    initial_tab: "overview".to_string(),
                                }));
                            })
                        } else if in_lib {
                            span_t("badge ok", "In Library".to_string())
                        } else {
                            btn_dyn(
                                || "btn xs primary",
                                move || add_busy.get(),
                                || "Add".to_string(),
                                move || {
                                    let mut payload = rc.clone();
                                    if s_field(&payload, &["kind"]).is_empty() {
                                        payload["kind"] = json!(if kind == "all" {
                                            lookup_kind.get_untracked()
                                        } else {
                                            kind.to_string()
                                        });
                                    }
                                    payload["monitored"] = json!(add_monitored.get_untracked());
                                    payload["quality_profile"] =
                                        json!(selected_profile.get_untracked());
                                    if let Some(rp) = chosen_root() {
                                        payload["root_path"] = json!(rp);
                                    } else if let Some(obj) = payload.as_object_mut() {
                                        obj.remove("root_path");
                                    }
                                    submit_add(payload, false);
                                },
                            )
                        };

                        el(
                            "subbox row",
                            vec![
                                el(
                                    "flex g-10 ai-start mw-0 f-1",
                                    vec![thumb, el("mw-0 f-1", info_kids)],
                                ),
                                action,
                            ],
                        )
                    })
                    .collect();
                rows.into_any()
            })],
        );

        let shared_opts = el(
            "subbox stack",
            vec![
                div_t("field-label", "Add Options".to_string()),
                el(
                    "two-col",
                    vec![
                        el(
                            "field",
                            vec![
                                div_t("field-label", "Root Folder".to_string()),
                                dyn_v(move || {
                                    let mut opts =
                                        vec![(String::new(), "Default for media kind".to_string())];
                                    for r in root_choices.get() {
                                        opts.push((r.clone(), r));
                                    }
                                    opts.push((
                                        "__custom__".to_string(),
                                        "Custom path...".to_string(),
                                    ));
                                    select_sig("input-sm", opts, selected_root)
                                }),
                            ],
                        ),
                        el(
                            "field",
                            vec![
                                div_t("field-label", "Quality Profile".to_string()),
                                dyn_v(move || {
                                    let opts: Vec<(String, String)> = profile_choices
                                        .get()
                                        .into_iter()
                                        .map(|p| (p.clone(), p))
                                        .collect();
                                    select_sig("input-sm", opts, selected_profile)
                                }),
                            ],
                        ),
                    ],
                ),
                show_if(
                    move || selected_root.get() == "__custom__",
                    move || {
                        input_sig(
                            "text",
                            "",
                            "Custom root path (e.g. /data/media/tv)",
                            manual_root,
                        )
                    },
                ),
                el(
                    "flex wrap",
                    vec![
                        checkbox_row("check-row", "Monitored", add_monitored),
                        checkbox_row(
                            "check-row",
                            "Search for missing after add",
                            search_after_add,
                        ),
                    ],
                ),
            ],
        );

        let dup_warning = dyn_v(move || {
            let q = manual_title.get().trim().to_ascii_lowercase();
            if q.is_empty() {
                return empty();
            }
            let found = items
                .get()
                .into_iter()
                .find(|it| s_field(it, &["title"]).trim().to_ascii_lowercase() == q);
            let Some(existing) = found else {
                return empty();
            };
            let eid = s_field(&existing, &["id"]).to_string();
            let etitle = s_field(&existing, &["title"]).to_string();
            let (_, klbl) = kind_badge_spec(&existing);
            view! {
                <div class="banner warn row">
                    <span>{crate::api::sbuf!("Already in library: ", etitle, " (", klbl, ")")}</span>
                    {btn("btn xs", "Open", move || {
                        add_open.set(false);
                        app.detail_target.set(Some(DetailTarget {
                            item_id: eid.clone(),
                            initial_tab: "overview".to_string(),
                        }));
                    })}
                </div>
            }
            .into_any()
        });

        let mut manual_fields = vec![input_sig("text", "", "Title", manual_title), dup_warning];
        let mut row_inputs = Vec::new();
        if kind == "all" {
            row_inputs.push(select_sig(
                "input-sm",
                vec![
                    ("movie".to_string(), "Movie".to_string()),
                    ("tv".to_string(), "TV Series".to_string()),
                    ("channel_feed".to_string(), "YouTube / Feed".to_string()),
                ],
                manual_kind,
            ));
        }
        row_inputs.push(input_sig(
            "text",
            "input-sm w-100",
            "Year (opt)",
            manual_year,
        ));
        row_inputs.push(input_sig(
            "text",
            "input-sm f-160",
            "External ID (tmdb:123 / tvdb:123 / imdb:tt...)",
            manual_ext_id,
        ));
        manual_fields.push(el("flex wrap", row_inputs));
        manual_fields.push(btn_dyn(
            || "btn primary",
            move || add_busy.get(),
            move || {
                if add_busy.get() {
                    "Creating...".to_string()
                } else {
                    "Create Catalog Item".to_string()
                }
            },
            move || {
                let t = manual_title.get_untracked().trim().to_string();
                if t.is_empty() {
                    app.toast("warn", "Enter a title");
                    return;
                }
                let yr_raw = manual_year.get_untracked().trim().to_string();
                let year_opt = if yr_raw.is_empty() {
                    None
                } else {
                    match yr_raw.parse::<u16>() {
                        Ok(y) if (1880..=2100).contains(&y) => Some(y),
                        _ => {
                            app.toast("warn", "Year must be between 1880 and 2100");
                            return;
                        }
                    }
                };
                let ext = manual_ext_id.get_untracked().trim().to_string();
                let k_raw = if kind == "all" {
                    manual_kind.get_untracked()
                } else {
                    kind.to_string()
                };
                let k = if k_raw == "youtube" {
                    "channel_feed".to_string()
                } else {
                    k_raw
                };
                let mut payload = json!({
                    "title": t,
                    "kind": k,
                    "monitored": add_monitored.get_untracked(),
                    "quality_profile": selected_profile.get_untracked(),
                });
                if let Some(y) = year_opt {
                    payload["year"] = json!(y);
                }
                if !ext.is_empty() {
                    payload["external_id"] = json!(ext);
                }
                if k == "channel_feed" {
                    payload["feed_type"] = json!("youtube");
                    payload["is_youtube"] = json!(true);
                }
                if let Some(rp) = chosen_root() {
                    payload["root_path"] = json!(rp);
                }
                submit_add(payload, true);
            },
        ));

        let manual_details = view! {
            <details class="subbox stack" prop:open=move || manual_open.get()>
                <summary
                    class="ptr fw-600 fs-13"
                    on:click=move |ev| {
                        ev.prevent_default();
                        manual_open.update(|o| *o = !*o);
                    }
                >"Or Add Manually"</summary>
                <div class="stack mt-8">{manual_fields}</div>
            </details>
        }
        .into_any();

        vec![
            el("flex wrap", search_bar_kids),
            status_banners,
            results_list,
            shared_opts,
            manual_details,
        ]
        .into_any()
    });
    page_kids.push(add_modal);

    el("page-wrap", page_kids)
}

struct OAuthPopupHandles {
    channel: Option<web_sys::BroadcastChannel>,
    _on_bc: Option<Closure<dyn FnMut(web_sys::MessageEvent)>>,
    on_win_msg: Closure<dyn FnMut(web_sys::MessageEvent)>,
}

fn teardown_oauth_listeners(handles: StoredValue<Option<OAuthPopupHandles>, LocalStorage>) {
    let _ = handles.try_update_value(|slot| {
        if let Some(h) = slot.take() {
            if let Some(ch) = h.channel {
                ch.set_onmessage(None);
                ch.close();
            }
            let _ = window().remove_event_listener_with_callback(
                "message",
                h.on_win_msg.as_ref().unchecked_ref(),
            );
        }
    });
}

fn sync_youtube_oauth_subs(
    app: AppState,
    busy: RwSignal<bool>,
    banner: RwSignal<Option<(String, String)>>,
) {
    if busy.get_untracked() {
        return;
    }
    busy.set(true);
    spawn_local(async move {
        let res = api_post("/api/v1/youtube/subscriptions/sync", json!({})).await;
        let _ = busy.try_set(false);
        match res {
            Ok(v) => {
                let sum = v.get("summary").unwrap_or(&v);
                let fetched = i_field(sum, &["total_fetched"]);
                let added = i_field(sum, &["added"]);
                let updated = i_field(sum, &["updated"]);
                let msg = crate::api::sbuf!(
                    "Synced ",
                    fetched,
                    " YouTube subscription(s): ",
                    added,
                    " added, ",
                    updated,
                    " updated"
                );
                app.toast("ok", msg.clone());
                let _ = banner.try_set(Some(("ok".to_string(), msg)));
                app.trigger_refresh();
            }
            Err(e) => {
                let msg = crate::api::fmt_pre("Subscription sync failed: ", &(e));
                app.toast("danger", msg.clone());
                let _ = banner.try_set(Some(("danger".to_string(), msg)));
            }
        }
    });
}

fn youtube_video_status_tone(st: &str) -> &'static str {
    match st {
        "downloaded" => "ok",
        "downloading" => "accent",
        "failed" => "danger",
        "skipped" => "warn",
        _ => "info",
    }
}

struct YoutubeOAuthOrigin {
    origin: String,
    redirect_uri: String,
    is_loopback: bool,
    browser_oauth_supported: bool,
}

fn is_raw_ip_host(host: &str) -> bool {
    let h = host.trim();
    if h.is_empty() {
        return false;
    }
    if h.starts_with('[') || h.contains(':') {
        return true;
    }
    let mut octets = 0usize;
    for part in h.split('.') {
        if part.is_empty() || part.len() > 3 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        octets += 1;
    }
    octets == 4
}

fn classify_youtube_oauth_origin() -> YoutubeOAuthOrigin {
    let loc = window().location();
    let origin = loc.origin().unwrap_or_default();
    let protocol = loc.protocol().unwrap_or_default();
    let hostname = loc.hostname().unwrap_or_default();
    let is_loopback = hostname.eq_ignore_ascii_case("localhost")
        || hostname == "127.0.0.1"
        || hostname == "::1"
        || hostname == "[::1]"
        || hostname.starts_with("127.");
    let is_https = protocol.eq_ignore_ascii_case("https:");
    let browser_oauth_supported = is_loopback || (is_https && !is_raw_ip_host(&hostname));
    let redirect_uri = if origin.is_empty() {
        "/api/v1/youtube/oauth/callback".to_string()
    } else {
        crate::api::fmt_suf(&origin, "/api/v1/youtube/oauth/callback")
    };
    YoutubeOAuthOrigin {
        origin,
        redirect_uri,
        is_loopback,
        browser_oauth_supported,
    }
}

fn render_qr_svg(qr_val: &Value) -> Option<AnyView> {
    let size = qr_val.get("size").and_then(Value::as_u64)? as usize;
    let rows = qr_val.get("rows").and_then(Value::as_array)?;
    if size == 0 || size > 64 || rows.len() != size {
        return None;
    }
    let pad = 4usize;
    let total = size + pad * 2;
    let mut path = String::with_capacity(size * size * 4);
    for (y, row_val) in rows.iter().enumerate() {
        let row = row_val.as_str()?;
        for (x, b) in row.bytes().enumerate() {
            if b == b'1' {
                use std::fmt::Write as _;
                let _ = write!(&mut path, "M{},{}h1v1h-1z", x + pad, y + pad);
            }
        }
    }
    let vb = crate::api::sbuf!("0 0 ", total, " ", total);
    let total_s = total.to_string();
    Some(
        view! {
            <div class="subbox" style="padding:6px;background:#fff;border-radius:8px;flex:0 0 auto;">
                <svg
                    xmlns="http://www.w3.org/2000/svg"
                    viewBox=vb
                    width="124"
                    height="124"
                    role="img"
                    aria-label="QR code for Google Device Sign-In"
                >
                    <rect x="0" y="0" width=total_s.clone() height=total_s fill="#ffffff" />
                    <path d=path fill="#000000" />
                </svg>
            </div>
        }
        .into_any(),
    )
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
    let connect_tab_inited = RwSignal::new(false);

    let grab_url = RwSignal::new(String::new());
    let grab_quality = RwSignal::new(String::new());
    let grab_busy = RwSignal::new(false);
    let add_ch_in = RwSignal::new(String::new());
    let add_ch_busy = RwSignal::new(false);
    let poll_busy = RwSignal::new(false);
    let queue_busy = RwSignal::new(false);
    let poll_ch_busy = RwSignal::new(Option::<String>::None);
    let toggle_ch_busy = RwSignal::new(Option::<String>::None);
    let yt_banner = RwSignal::new(Option::<(String, String)>::None);

    let takeout_text = RwSignal::new(String::new());
    let takeout_file_lbl = RwSignal::new(String::new());
    let takeout_busy = RwSignal::new(false);

    let cookies_text = RwSignal::new(String::new());
    let cookies_file_lbl = RwSignal::new(String::new());
    let cookies_busy = RwSignal::new(false);

    let ytdl_yaml_open = RwSignal::new(false);
    let ytdl_yaml_txt = RwSignal::new(String::new());
    let ytdl_cfg_txt = RwSignal::new(String::new());
    let ytdl_file_lbl = RwSignal::new(String::new());
    let ytdl_busy = RwSignal::new(false);
    let ytdl_preview = RwSignal::new(Value::Null);
    let ytdl_err = RwSignal::new(Option::<String>::None);

    let oauth_cid = RwSignal::new(String::new());
    let oauth_sec = RwSignal::new(String::new());
    let oauth_json_lbl = RwSignal::new(String::new());
    let oauth_cid_seeded = RwSignal::new(false);
    let oauth_creds_open = RwSignal::new(true);
    let creds_auto_inited = RwSignal::new(false);
    let oauth_save_busy = RwSignal::new(false);
    let oauth_sync_busy = RwSignal::new(false);
    let oauth_disconnect_busy = RwSignal::new(false);

    let web_oauth_busy = RwSignal::new(false);
    let web_oauth_waiting = RwSignal::new(false);
    let web_oauth_url = RwSignal::new(Option::<String>::None);
    let web_oauth_gen = RwSignal::new(0u64);
    let oauth_handles = StoredValue::new_local(None::<OAuthPopupHandles>);

    let device_box = RwSignal::new(Value::Null);
    let device_start_busy = RwSignal::new(false);
    let device_remaining_secs = RwSignal::new(0i64);
    let device_poll_status = RwSignal::new(String::new());
    let device_poll_gen = RwSignal::new(0u64);

    on_cleanup(move || {
        let _ = web_oauth_gen.try_update(|g| *g += 1);
        let _ = device_poll_gen.try_update(|g| *g += 1);
        teardown_oauth_listeners(oauth_handles);
        oauth_handles.dispose();
    });

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/youtube/status").await {
                if let Some(oa) = v.get("oauth") {
                    let cid_cfg = b_field(oa, &["client_id_configured"]);
                    let has_accounts = !arr_field(oa, &["accounts"]).is_empty();
                    if creds_auto_inited.try_get_untracked() == Some(false) {
                        let _ = creds_auto_inited.try_set(true);
                        let _ = oauth_creds_open.try_set(!cid_cfg);
                    }
                    if connect_tab_inited.try_get_untracked() == Some(false) {
                        let _ = connect_tab_inited.try_set(true);
                        if cid_cfg || has_accounts {
                            let _ = connect_tab.try_set("oauth".to_string());
                        }
                    }
                    let cid_val = s_field(oa, &["client_id"]);
                    if !cid_val.is_empty()
                        && oauth_cid_seeded.try_get_untracked() == Some(false)
                        && oauth_cid
                            .try_get_untracked()
                            .is_some_and(|s| s.trim().is_empty())
                    {
                        let _ = oauth_cid.try_set(cid_val.to_string());
                        let _ = oauth_cid_seeded.try_set(true);
                    }
                }
                let _ = yt_status.try_set(v);
            }
            if let Ok(v) = api_get("/api/v1/youtube/channels").await {
                let _ = channels.try_set(arr_field(&v, &["channels", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/youtube/videos").await {
                let _ = videos.try_set(arr_field(&v, &["videos", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/youtube/playlists").await {
                let _ = playlists.try_set(arr_field(&v, &["playlists", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/youtube/presets").await {
                let _ = presets.try_set(arr_field(&v, &["presets", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/feeds/rss").await {
                let _ = rss_feeds.try_set(arr_field(&v, &["feeds", "items"]).to_vec());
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
                        "input-sm w-270",
                        "Quick Grab URL (YouTube / feed)...",
                        grab_url,
                    ),
                    select_sig(
                        "input-sm",
                        vec![
                            (String::new(), "Default Quality".to_string()),
                            ("2160p".to_string(), "2160p (4K)".to_string()),
                            ("1080p".to_string(), "1080p".to_string()),
                            ("best".to_string(), "Best Available".to_string()),
                            ("audio".to_string(), "Audio Only (M4A/MP3)".to_string()),
                        ],
                        grab_quality,
                    ),
                    btn_dyn(
                        || "btn sm primary",
                        move || grab_busy.get(),
                        move || {
                            if grab_busy.get() {
                                "Grabbing...".to_string()
                            } else {
                                "Quick Grab".to_string()
                            }
                        },
                        move || {
                            if grab_busy.get_untracked() {
                                return;
                            }
                            let u = grab_url.get_untracked().trim().to_string();
                            let q = grab_quality.get_untracked();
                            if u.is_empty() {
                                app.toast("warn", "Enter a YouTube or media URL to grab.");
                                return;
                            }
                            grab_busy.set(true);
                            spawn_local(async move {
                                let res = api_post(
                                    "/api/v1/youtube/grab",
                                    json!({ "url": u, "quality": q }),
                                )
                                .await;
                                let _ = grab_busy.try_set(false);
                                match res {
                                    Ok(_) => {
                                        let _ = grab_url.try_set(String::new());
                                        app.toast("ok", "Queued Quick Grab");
                                        app.trigger_refresh();
                                    }
                                    Err(e) => app.toast("danger", e.to_string()),
                                }
                            });
                        },
                    ),
                    btn_dyn(
                        || "btn sm",
                        move || poll_busy.get(),
                        move || {
                            if poll_busy.get() {
                                "Polling...".to_string()
                            } else {
                                "Poll Enabled".to_string()
                            }
                        },
                        move || {
                            if poll_busy.get_untracked() {
                                return;
                            }
                            poll_busy.set(true);
                            spawn_local(async move {
                                let res = api_post("/api/v1/youtube/poll", json!({})).await;
                                let _ = poll_busy.try_set(false);
                                match res {
                                    Ok(v) => {
                                        let polled = i_field(&v, &["channels_polled"]);
                                        let queued = i_field(&v, &["videos_queued"]);
                                        let errs = arr_field(&v, &["errors"]);
                                        if polled == 0 && errs.is_empty() {
                                            let msg = "No enabled channels to poll — add or enable a channel first".to_string();
                                            app.toast("warn", msg.clone());
                                            let _ =
                                                yt_banner.try_set(Some(("warn".to_string(), msg)));
                                        } else if errs.is_empty() {
                                            let msg = crate::api::sbuf!(
                                                "Polled ",
                                                polled,
                                                " channel(s) · ",
                                                queued,
                                                " new video(s) queued"
                                            );
                                            app.toast("ok", msg.clone());
                                            let _ =
                                                yt_banner.try_set(Some(("ok".to_string(), msg)));
                                        } else {
                                            let msg = crate::api::sbuf!(
                                                "Polled ",
                                                polled,
                                                " channel(s) · ",
                                                queued,
                                                " queued · ",
                                                errs.len(),
                                                " error(s)"
                                            );
                                            app.toast("warn", msg.clone());
                                            let _ =
                                                yt_banner.try_set(Some(("warn".to_string(), msg)));
                                        }
                                        app.trigger_refresh();
                                    }
                                    Err(e) => {
                                        let msg = e.to_string();
                                        app.toast("danger", msg.clone());
                                        let _ =
                                            yt_banner.try_set(Some(("danger".to_string(), msg)));
                                    }
                                }
                            });
                        },
                    ),
                    btn_dyn(
                        || "btn sm",
                        move || queue_busy.get(),
                        move || {
                            if queue_busy.get() {
                                "Running Queue...".to_string()
                            } else {
                                "Run Queue".to_string()
                            }
                        },
                        move || {
                            if queue_busy.get_untracked() {
                                return;
                            }
                            queue_busy.set(true);
                            spawn_local(async move {
                                let res = api_post("/api/v1/youtube/queue/run", json!({})).await;
                                let _ = queue_busy.try_set(false);
                                match res {
                                    Ok(v) => {
                                        let processed = i_field(&v, &["processed"]);
                                        let succeeded = i_field(&v, &["succeeded"]);
                                        let skipped = i_field(&v, &["skipped"]);
                                        let failed = i_field(&v, &["failed"]);
                                        let (tone, msg) = if processed == 0 {
                                            (
                                                "info",
                                                "Download queue is empty — no queued videos to process.".to_string(),
                                            )
                                        } else if failed > 0 {
                                            (
                                                "warn",
                                                crate::api::sbuf!(
                                                    "Queue run: ",
                                                    processed,
                                                    " processed (",
                                                    succeeded,
                                                    " downloaded, ",
                                                    skipped,
                                                    " skipped, ",
                                                    failed,
                                                    " failed)"
                                                ),
                                            )
                                        } else {
                                            (
                                                "ok",
                                                crate::api::sbuf!(
                                                    "Queue run complete: ",
                                                    succeeded,
                                                    " downloaded, ",
                                                    skipped,
                                                    " skipped"
                                                ),
                                            )
                                        };
                                        app.toast(tone, msg.clone());
                                        let _ = yt_banner.try_set(Some((tone.to_string(), msg)));
                                        app.trigger_refresh();
                                    }
                                    Err(e) => {
                                        let msg = e.to_string();
                                        app.toast("danger", msg.clone());
                                        let _ =
                                            yt_banner.try_set(Some(("danger".to_string(), msg)));
                                    }
                                }
                            });
                        },
                    ),
                    btn_dyn(
                        move || {
                            if show_connect.get() {
                                "btn sm primary"
                            } else {
                                "btn sm"
                            }
                        },
                        || false,
                        || "Connect & OAuth".to_string(),
                        move || show_connect.update(|v| *v = !*v),
                    ),
                    btn("btn sm", "Import ytdl-sub YAML", move || {
                        ytdl_err.set(None);
                        ytdl_preview.set(Value::Null);
                        ytdl_yaml_open.set(true);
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
        let ch_list = channels.get();
        let ch_list_total = ch_list.len() as i64;
        let ch_list_enabled = ch_list
            .iter()
            .filter(|ch| b_field(ch, &["download_enabled", "enabled", "auto_download"]))
            .count() as i64;
        let stats_obj = st.get("stats");
        let ch_total = stats_obj
            .and_then(|s| s.get("channels_total").and_then(Value::as_i64))
            .unwrap_or(ch_list_total)
            .max(ch_list_total);
        let ch_enabled = stats_obj
            .and_then(|s| s.get("channels_enabled").and_then(Value::as_i64))
            .unwrap_or(ch_list_enabled);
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
                    crate::api::sbuf!(ch_enabled, " active / ", ch_total, " total"),
                    if ch_enabled == 0 && ch_total > 0 {
                        "Enable channels below to auto-poll".to_string()
                    } else {
                        "Auto-mirror enabled channels".to_string()
                    },
                ),
                kpi_card(
                    "Queued & Active Downloads",
                    queued.to_string(),
                    crate::api::fmt_suf(&(vid_total), " total tracked videos"),
                ),
                kpi_card(
                    "Failed Downloads",
                    failed.to_string(),
                    "Retry or inspect cookies".to_string(),
                ),
            ],
        )
    });

    let action_banner = dyn_v(move || {
        let Some((tone, msg)) = yt_banner.get() else {
            return empty();
        };
        let cls = crate::api::fmt_pre("banner ", &(tone));
        view! {
            <div class=cls role="status">
                <span>{msg}</span>
                {btn("btn xs ghost", "Dismiss", move || yt_banner.set(None))}
            </div>
        }
        .into_any()
    });

    let connect_panel = show_if(
        move || show_connect.get(),
        move || {
            let origin_info = classify_youtube_oauth_origin();
            let origin_str = origin_info.origin.clone();
            let redirect_uri = origin_info.redirect_uri.clone();
            let redirect_copy = redirect_uri.clone();
            let is_loopback = origin_info.is_loopback;
            let browser_oauth_ok = origin_info.browser_oauth_supported;

            el(
                "card",
                vec![
                    card_head(
                        "YouTube Setup — Connect & Sync",
                        "Import subscriptions with zero Google Cloud setup (Takeout CSV / Cookies.txt), or link Google OAuth for automatic sync",
                        vec![btn("btn sm", "Hide", move || show_connect.set(false))],
                    ),
                    segmented(
                        vec![
                            ("takeout", "1. Takeout CSV (No Cloud)"),
                            ("cookies", "2. Cookies.txt (No Cloud)"),
                            ("oauth", "3. Google OAuth (Auto-Sync)"),
                        ],
                        connect_tab,
                    ),
                    dyn_v(move || match connect_tab.get().as_str() {
                        "takeout" => el(
                            "stack",
                            vec![
                                div_t(
                                    "field-hint",
                                    "Import your YouTube subscriptions from Google Takeout (subscriptions.csv or OPML) without Google Cloud credentials.".to_string(),
                                ),
                                file_upload_row(
                                    app,
                                    ".csv,.opml,.xml",
                                    "Upload subscriptions.csv / .opml (<= 2 MiB) or paste below",
                                    takeout_text,
                                    takeout_file_lbl,
                                ),
                                textarea_sig(
                                    "4",
                                    "mono",
                                    "Paste Google Takeout subscriptions.csv or OPML...",
                                    takeout_text,
                                ),
                                el(
                                    "flex wrap",
                                    vec![btn_dyn(
                                        || "btn primary sm",
                                        move || takeout_busy.get(),
                                        move || {
                                            if takeout_busy.get() {
                                                "Importing...".to_string()
                                            } else {
                                                "Import Subscriptions".to_string()
                                            }
                                        },
                                        move || {
                                            if takeout_busy.get_untracked() {
                                                return;
                                            }
                                            let csv = takeout_text.get_untracked();
                                            if csv.trim().is_empty() {
                                                app.toast("warn", "Paste or upload Takeout CSV/OPML content first.");
                                                return;
                                            }
                                            takeout_busy.set(true);
                                            spawn_local(async move {
                                                let res = api_post(
                                                    "/api/v1/youtube/subscriptions/import-takeout",
                                                    json!({ "content": csv }),
                                                )
                                                .await;
                                                let _ = takeout_busy.try_set(false);
                                                match res {
                                                    Ok(v) => {
                                                        let sum = v.get("summary").unwrap_or(&v);
                                                        let fetched = i_field(sum, &["total_fetched"]);
                                                        let added = i_field(sum, &["added"]);
                                                        let updated = i_field(sum, &["updated"]);
                                                        app.toast(
                                                            "ok",
                                                            crate::api::sbuf!("Takeout import: ", fetched, " parsed (", added, " added, ", updated, " updated)"),
                                                        );
                                                        app.trigger_refresh();
                                                    }
                                                    Err(e) => app.toast("danger", e.to_string()),
                                                }
                                            });
                                        },
                                    )],
                                ),
                            ],
                        ),
                        "cookies" => {
                            let st = yt_status.get();
                            let cookies_configured = st
                                .get("config")
                                .map(|c| b_field(c, &["cookies_configured"]))
                                .unwrap_or(false);
                            el(
                                "stack",
                                vec![
                                    div_t(
                                        "banner info",
                                        "Only needed for age-restricted or member-only downloads. Standard public channels and RSS feeds work without cookies.".to_string(),
                                    ),
                                    file_upload_row(
                                        app,
                                        ".txt",
                                        "Upload Netscape cookies.txt (<= 2 MiB) or paste below",
                                        cookies_text,
                                        cookies_file_lbl,
                                    ),
                                    textarea_sig(
                                        "4",
                                        "mono",
                                        "# Netscape HTTP Cookie File...",
                                        cookies_text,
                                    ),
                                    el(
                                        "flex wrap",
                                        {
                                            let mut btns = vec![
                                                btn_dyn(
                                                    || "btn sm",
                                                    move || cookies_busy.get(),
                                                    move || {
                                                        if cookies_busy.get() {
                                                            "Saving...".to_string()
                                                        } else {
                                                            "Seal Cookies in Vault".to_string()
                                                        }
                                                    },
                                                    move || {
                                                        if cookies_busy.get_untracked() {
                                                            return;
                                                        }
                                                        let c = cookies_text.get_untracked();
                                                        if c.trim().is_empty() {
                                                            app.toast("warn", "Paste or upload cookies.txt content first.");
                                                            return;
                                                        }
                                                        cookies_busy.set(true);
                                                        spawn_local(async move {
                                                            let res = api_post(
                                                                "/api/v1/youtube/cookies",
                                                                json!({ "cookies_txt": c }),
                                                            )
                                                            .await;
                                                            let _ = cookies_busy.try_set(false);
                                                            match res {
                                                                Ok(_) => {
                                                                    app.toast("ok", "Sealed cookies.txt in AES-256-GCM Vault");
                                                                    app.trigger_refresh();
                                                                }
                                                                Err(e) => app.toast("danger", e.to_string()),
                                                            }
                                                        });
                                                    },
                                                ),
                                                btn_dyn(
                                                    || "btn primary sm",
                                                    move || cookies_busy.get(),
                                                    move || {
                                                        if cookies_busy.get() {
                                                            "Syncing...".to_string()
                                                        } else {
                                                            "Sync Subscriptions from Cookies".to_string()
                                                        }
                                                    },
                                                    move || {
                                                        if cookies_busy.get_untracked() {
                                                            return;
                                                        }
                                                        let c = cookies_text.get_untracked();
                                                        cookies_busy.set(true);
                                                        spawn_local(async move {
                                                            let payload = if c.trim().is_empty() {
                                                                json!({})
                                                            } else {
                                                                json!({ "cookies_txt": c })
                                                            };
                                                            let res = api_post(
                                                                "/api/v1/youtube/subscriptions/sync-cookies",
                                                                payload,
                                                            )
                                                            .await;
                                                            let _ = cookies_busy.try_set(false);
                                                            match res {
                                                                Ok(v) => {
                                                                    let sum = v.get("summary").unwrap_or(&v);
                                                                    let fetched = i_field(sum, &["total_fetched"]);
                                                                    let added = i_field(sum, &["added"]);
                                                                    app.toast(
                                                                        "ok",
                                                                        crate::api::sbuf!("Cookies sync: ", fetched, " found (", added, " new)"),
                                                                    );
                                                                    app.trigger_refresh();
                                                                }
                                                                Err(e) => app.toast("danger", e.to_string()),
                                                            }
                                                        });
                                                    },
                                                ),
                                            ];
                                            if cookies_configured {
                                                btns.push(btn_dyn(
                                                    || "btn sm danger",
                                                    move || cookies_busy.get(),
                                                    || "Clear Vault Cookies".to_string(),
                                                    move || {
                                                        if cookies_busy.get_untracked() {
                                                            return;
                                                        }
                                                        cookies_busy.set(true);
                                                        spawn_local(async move {
                                                            let res = api_delete("/api/v1/youtube/cookies").await;
                                                            let _ = cookies_busy.try_set(false);
                                                            match res {
                                                                Ok(_) => {
                                                                    let _ = cookies_text.try_set(String::new());
                                                                    let _ = cookies_file_lbl.try_set(String::new());
                                                                    app.toast("info", "Cleared sealed YouTube cookies");
                                                                    app.trigger_refresh();
                                                                }
                                                                Err(e) => app.toast("danger", e.to_string()),
                                                            }
                                                        });
                                                    },
                                                ));
                                            }
                                            btns
                                        },
                                    ),
                                ],
                            )
                        }
                        _ => {
                            let st = yt_status.get();
                            let oa = st.get("oauth").cloned().unwrap_or(Value::Null);
                            let cid_configured = b_field(&oa, &["client_id_configured"]);
                            let sec_configured = b_field(&oa, &["client_secret_configured"]);
                            let sec_hint = s_field(&oa, &["client_secret_hint"]).to_string();
                            let cred_src = s_field(&oa, &["credential_source"]).to_string();
                            let client_type = s_field(&oa, &["client_type"]).to_string();
                            let accounts = arr_field(&oa, &["accounts"]).to_vec();
                            let prefer_device =
                                !browser_oauth_ok || client_type == "device";
                            let prev_acct_count = accounts.len();

                            let origin_banner = if !browser_oauth_ok {
                                let disp_origin = if origin_str.is_empty() {
                                    "this LAN address".to_string()
                                } else {
                                    origin_str.clone()
                                };
                                view! {
                                    <div class="banner warn" role="status">
                                        <span>
                                            <strong>"LAN / NAS address detected ("{disp_origin}"): "</strong>
                                            "Google blocks Browser OAuth redirects to raw LAN IPs. Use "
                                            <strong>"Device Sign-In"</strong>
                                            " with a Google Cloud "
                                            <strong>"TVs and Limited Input devices"</strong>
                                            " Client ID (no Redirect URI needed), or use Takeout CSV / Cookies.txt with zero Google Cloud setup."
                                        </span>
                                    </div>
                                }
                                .into_any()
                            } else {
                                let label_prefix = if is_loopback {
                                    "Localhost origin detected: "
                                } else {
                                    "HTTPS origin detected: "
                                };
                                let copy_u = redirect_copy.clone();
                                view! {
                                    <div class="banner info row" role="status">
                                        <span class="mw-0 f-1 trunc">
                                            <strong>{label_prefix}</strong>
                                            "Browser OAuth supported · Callback: "
                                            <span class="mono">{redirect_uri.clone()}</span>
                                        </span>
                                        {btn("btn xs", "Copy URI", move || {
                                            copy_to_clipboard(app, copy_u.clone(), "Redirect URI copied");
                                        })}
                                    </div>
                                }
                                .into_any()
                            };

                            let accounts_view = if accounts.is_empty() {
                                div_t(
                                    "field-hint",
                                    if prefer_device {
                                        "No Google account linked yet. Configure a TVs & Limited Input devices Client ID below, then use Device Sign-In (QR / code)."
                                    } else {
                                        "No Google account linked yet. Use Sign in with Google (Browser) or Device Sign-In below."
                                    }
                                    .to_string(),
                                )
                            } else {
                                let cards: Vec<AnyView> = accounts
                                    .into_iter()
                                    .map(|acct| {
                                        let aid = s_field(&acct, &["id"]).to_string();
                                        let label = s_field(&acct, &["account_label", "id"]).to_string();
                                        let handle = s_field(&acct, &["youtube_handle"]).to_string();
                                        let status_str = s_field(&acct, &["status"]).to_string();
                                        let scope = s_field(&acct, &["scope"]).to_string();
                                        let last_sync = s_field(&acct, &["last_synced_at"]).to_string();
                                        let last_err = s_field(&acct, &["last_error"]).to_string();
                                        let tone = match status_str.as_str() {
                                            "connected" => "ok",
                                            "needs_reauth" | "error" => "warn",
                                            _ => "info",
                                        };
                                        let sub_line = if handle.is_empty() {
                                            crate::api::fmt_pre("Scope: ", &(scope))
                                        } else {
                                            crate::api::sbuf!(handle, " · Scope: ", scope)
                                        };
                                        let mut meta_kids = vec![
                                            el(
                                                "flex wrap",
                                                vec![
                                                    strong_cls("sensitive-text", label),
                                                    status_badge(tone, status_str),
                                                ],
                                            ),
                                            div_t("field-hint trunc", sub_line),
                                        ];
                                        if !last_sync.is_empty() {
                                            meta_kids.push(el(
                                                "flex",
                                                vec![
                                                    span_t("field-hint", "Last synced:".to_string()),
                                                    time_cell_view(&last_sync),
                                                ],
                                            ));
                                        }
                                        if !last_err.is_empty() {
                                            meta_kids.push(div_t("banner warn", last_err));
                                        }
                                        el(
                                            "subbox row",
                                            vec![
                                                el("mw-0 f-1", meta_kids),
                                                el(
                                                    "flex wrap",
                                                    vec![
                                                        btn_dyn(
                                                            || "btn sm primary",
                                                            move || oauth_sync_busy.get(),
                                                            move || {
                                                                if oauth_sync_busy.get() {
                                                                    "Syncing...".to_string()
                                                                } else {
                                                                    "Sync Subscriptions Now".to_string()
                                                                }
                                                            },
                                                            move || sync_youtube_oauth_subs(app, oauth_sync_busy, yt_banner),
                                                        ),
                                                        btn_dyn(
                                                            || "btn sm danger",
                                                            move || oauth_disconnect_busy.get(),
                                                            move || {
                                                                if oauth_disconnect_busy.get() {
                                                                    "Disconnecting...".to_string()
                                                                } else {
                                                                    "Disconnect".to_string()
                                                                }
                                                            },
                                                            move || {
                                                                if oauth_disconnect_busy.get_untracked() {
                                                                    return;
                                                                }
                                                                let disc_id = aid.clone();
                                                                oauth_disconnect_busy.set(true);
                                                                spawn_local(async move {
                                                                    let res = api_post(
                                                                        "/api/v1/youtube/oauth/disconnect",
                                                                        json!({ "account_id": disc_id }),
                                                                    )
                                                                    .await;
                                                                    let _ = oauth_disconnect_busy.try_set(false);
                                                                    match res {
                                                                        Ok(_) => {
                                                                            app.toast("info", "Disconnected Google account");
                                                                            app.trigger_refresh();
                                                                        }
                                                                        Err(e) => app.toast("danger", e.to_string()),
                                                                    }
                                                                });
                                                            },
                                                        ),
                                                    ],
                                                ),
                                            ],
                                        )
                                    })
                                    .collect();
                                el("stack", cards)
                            };

                            let redir_for_start = redirect_uri.clone();
                            let redir_for_copy = redirect_copy.clone();
                            let client_type_for_dev = client_type.clone();
                            let browser_btn_cls: &'static str = if prefer_device {
                                "btn sm"
                            } else {
                                "btn sm primary"
                            };
                            let device_btn_cls: &'static str = if prefer_device {
                                "btn sm primary"
                            } else {
                                "btn sm"
                            };

                            let sign_in_row = el(
                                "flex wrap",
                                vec![
                                    btn_dyn(
                                        move || device_btn_cls,
                                        move || !cid_configured || device_start_busy.get(),
                                        move || {
                                            if device_start_busy.get() {
                                                "Starting Device Flow...".to_string()
                                            } else {
                                                "Device Sign-In (NAS / LAN / QR)".to_string()
                                            }
                                        },
                                        move || {
                                            if device_start_busy.get_untracked() || !cid_configured {
                                                return;
                                            }
                                            if client_type_for_dev == "web" {
                                                app.toast(
                                                    "warn",
                                                    "Saved client is a Web Application client; Device Sign-In requires a 'TVs and Limited Input devices' Client ID in Google Cloud Console.",
                                                );
                                            }
                                            let my_gen = device_poll_gen.get_untracked().wrapping_add(1);
                                            device_poll_gen.set(my_gen);
                                            device_start_busy.set(true);
                                            spawn_local(async move {
                                                let res = api_post(
                                                    "/api/v1/youtube/oauth/device/start",
                                                    json!({}),
                                                )
                                                .await;
                                                let _ = device_start_busy.try_set(false);
                                                if device_poll_gen.try_get_untracked() != Some(my_gen) {
                                                    return;
                                                }
                                                let v = match res {
                                                    Ok(v) => v,
                                                    Err(e) => {
                                                        let msg = e.to_string();
                                                        app.toast("danger", msg.clone());
                                                        let _ = yt_banner.try_set(Some(("danger".to_string(), msg)));
                                                        return;
                                                    }
                                                };
                                                let dc = s_field(&v, &["device_code"]).to_string();
                                                let expires_in = i_field(&v, &["expires_in"]).max(30);
                                                let mut interval_s = i_field(&v, &["interval"]).clamp(3, 30);
                                                let _ = device_box.try_set(v);
                                                let _ = device_remaining_secs.try_set(expires_in);
                                                let _ = device_poll_status.try_set(
                                                    "Waiting for approval in Google...".to_string(),
                                                );
                                                if dc.is_empty() {
                                                    return;
                                                }

                                                let deadline_ms =
                                                    js_sys::Date::now() + (expires_in as f64) * 1000.0;
                                                let mut wait_left = interval_s;
                                                while device_poll_gen.try_get_untracked() == Some(my_gen) {
                                                    let rem = ((deadline_ms - js_sys::Date::now()) / 1000.0)
                                                        .ceil() as i64;
                                                    if rem <= 0 {
                                                        let _ = device_remaining_secs.try_set(0);
                                                        let _ = device_poll_status.try_set(
                                                            "Device code expired — start a new sign-in.".to_string(),
                                                        );
                                                        app.toast("warn", "Google device code expired");
                                                        break;
                                                    }
                                                    let _ = device_remaining_secs.try_set(rem);
                                                    if wait_left > 0 {
                                                        sleep_ms(1000).await;
                                                        wait_left -= 1;
                                                        continue;
                                                    }
                                                    match api_post(
                                                        "/api/v1/youtube/oauth/device/poll",
                                                        json!({ "device_code": dc }),
                                                    )
                                                    .await
                                                    {
                                                        Ok(pr) => {
                                                            if device_poll_gen.try_get_untracked() != Some(my_gen) {
                                                                break;
                                                            }
                                                            match s_field(&pr, &["status"]) {
                                                                "connected" => {
                                                                    let _ = device_box.try_set(Value::Null);
                                                                    let _ = device_poll_status.try_set(String::new());
                                                                    let lbl = pr
                                                                        .pointer("/account/account_label")
                                                                        .and_then(Value::as_str)
                                                                        .unwrap_or("YouTube Account");
                                                                    app.toast(
                                                                        "ok",
                                                                        crate::api::fmt_wrap("Connected ", &(lbl), " — syncing subscriptions..."),
                                                                    );
                                                                    app.trigger_refresh();
                                                                    sync_youtube_oauth_subs(app, oauth_sync_busy, yt_banner);
                                                                    break;
                                                                }
                                                                "pending" => {
                                                                    if b_field(&pr, &["slow_down"]) {
                                                                        interval_s = (interval_s + 5).min(60);
                                                                        let _ = device_poll_status.try_set(crate::api::fmt_wrap("Waiting for approval (polling every ", &(interval_s), "s)..."));
                                                                    } else {
                                                                        let _ = device_poll_status.try_set(
                                                                            "Waiting for approval in Google...".to_string(),
                                                                        );
                                                                    }
                                                                    wait_left = interval_s;
                                                                }
                                                                "expired" | "denied" => {
                                                                    let err = s_field(&pr, &["error"]);
                                                                    let msg = if err.is_empty() {
                                                                        "Device sign-in ended."
                                                                    } else {
                                                                        err
                                                                    };
                                                                    let _ = device_poll_status.try_set(msg.to_string());
                                                                    app.toast("warn", msg);
                                                                    break;
                                                                }
                                                                _ => {
                                                                    wait_left = interval_s;
                                                                }
                                                            }
                                                        }
                                                        Err(e) => {
                                                            let msg = crate::api::fmt_pre("Device poll failed: ", &(e));
                                                            let _ = device_poll_status.try_set(msg.clone());
                                                            app.toast("danger", msg);
                                                            break;
                                                        }
                                                    }
                                                }
                                            });
                                        },
                                    ),
                                    btn_dyn(
                                        move || browser_btn_cls,
                                        move || {
                                            !cid_configured
                                                || !browser_oauth_ok
                                                || web_oauth_busy.get()
                                        },
                                        move || {
                                            if web_oauth_busy.get() {
                                                "Starting Google Sign-In...".to_string()
                                            } else if !browser_oauth_ok {
                                                "Browser Sign-In (HTTPS / localhost only)".to_string()
                                            } else {
                                                "Sign in with Google (Browser)".to_string()
                                            }
                                        },
                                        move || {
                                            if web_oauth_busy.get_untracked()
                                                || !cid_configured
                                                || !browser_oauth_ok
                                            {
                                                return;
                                            }
                                            let ruri = redir_for_start.clone();
                                            let expected_origin = window().location().origin().unwrap_or_default();
                                            let my_gen = web_oauth_gen.get_untracked().wrapping_add(1);
                                            web_oauth_gen.set(my_gen);
                                            teardown_oauth_listeners(oauth_handles);
                                            web_oauth_busy.set(true);

                                            spawn_local(async move {
                                                let res = api_post(
                                                    "/api/v1/youtube/oauth/start",
                                                    json!({ "redirect_uri": ruri }),
                                                )
                                                .await;
                                                let _ = web_oauth_busy.try_set(false);
                                                if web_oauth_gen.try_get_untracked() != Some(my_gen) {
                                                    return;
                                                }
                                                let Ok(v) = res else {
                                                    if let Err(e) = res {
                                                        app.toast("danger", e.to_string());
                                                    }
                                                    return;
                                                };
                                                let auth_url = s_field(&v, &["auth_url"]).to_string();
                                                if !is_safe_http_url(&auth_url) {
                                                    app.toast("danger", "Server returned an invalid OAuth URL.");
                                                    return;
                                                }
                                                let _ = web_oauth_url.try_set(Some(auth_url.clone()));
                                                let _ = web_oauth_waiting.try_set(true);

                                                let done = Rc::new(Cell::new(false));
                                                let handle_payload = {
                                                    let done = done.clone();
                                                    move |payload: Value| {
                                                        if payload.get("type").and_then(Value::as_str)
                                                            != Some("monarr-youtube-oauth")
                                                        {
                                                            return;
                                                        }
                                                        if web_oauth_gen.try_get_untracked() != Some(my_gen) {
                                                            return;
                                                        }
                                                        if done.replace(true) {
                                                            return;
                                                        }
                                                        // Defer teardown via spawn_local so the active wasm-bindgen
                                                        // Closure is never dropped while executing on stack.
                                                        spawn_local(async move {
                                                            if web_oauth_gen.try_get_untracked() != Some(my_gen) {
                                                                return;
                                                            }
                                                            let _ = web_oauth_gen.try_update(|g| *g += 1);
                                                            let _ = web_oauth_waiting.try_set(false);
                                                            let _ = web_oauth_url.try_set(None);
                                                            teardown_oauth_listeners(oauth_handles);

                                                            if payload.get("ok").and_then(Value::as_bool) == Some(true) {
                                                                let lbl = s_field(&payload, &["label"]);
                                                                let msg = if lbl.is_empty() {
                                                                    "Google account connected — syncing subscriptions...".to_string()
                                                                } else {
                                                                    crate::api::fmt_wrap("Connected ", &(lbl), " — syncing subscriptions...")
                                                                };
                                                                app.toast("ok", msg);
                                                                app.trigger_refresh();
                                                                sync_youtube_oauth_subs(app, oauth_sync_busy, yt_banner);
                                                            } else {
                                                                let err = s_field(&payload, &["error"]);
                                                                let msg = if err.is_empty() {
                                                                    "Google Sign-In failed or was cancelled.".to_string()
                                                                } else {
                                                                    crate::api::fmt_pre("Google Sign-In failed: ", &(err))
                                                                };
                                                                app.toast("danger", msg.clone());
                                                                let _ = yt_banner.try_set(Some(("danger".to_string(), msg)));
                                                            }
                                                        });
                                                    }
                                                };

                                                let bc_opt = web_sys::BroadcastChannel::new("monarr-youtube-oauth").ok();
                                                let on_bc_opt = bc_opt.as_ref().map(|bc| {
                                                    let hp = handle_payload.clone();
                                                    let cb = Closure::<dyn FnMut(web_sys::MessageEvent)>::new(
                                                        move |ev: web_sys::MessageEvent| {
                                                            if let Some(val) = parse_js_json(&ev.data()) {
                                                                hp(val);
                                                            }
                                                        },
                                                    );
                                                    bc.set_onmessage(Some(cb.as_ref().unchecked_ref()));
                                                    cb
                                                });

                                                let exp_origin = expected_origin.clone();
                                                let hp_win = handle_payload.clone();
                                                let on_win_msg = Closure::<dyn FnMut(web_sys::MessageEvent)>::new(
                                                    move |ev: web_sys::MessageEvent| {
                                                        if exp_origin.is_empty() || ev.origin() != exp_origin {
                                                            return;
                                                        }
                                                        if let Some(val) = parse_js_json(&ev.data()) {
                                                            hp_win(val);
                                                        }
                                                    },
                                                );
                                                let _ = window().add_event_listener_with_callback(
                                                    "message",
                                                    on_win_msg.as_ref().unchecked_ref(),
                                                );

                                                let _ = oauth_handles.try_update_value(|slot| {
                                                    *slot = Some(OAuthPopupHandles {
                                                        channel: bc_opt,
                                                        _on_bc: on_bc_opt,
                                                        on_win_msg,
                                                    });
                                                });

                                                let opened = window()
                                                    .open_with_url_and_target_and_features(
                                                        &auth_url,
                                                        "monarr_google_oauth",
                                                        "popup=yes,width=540,height=720",
                                                    )
                                                    .ok()
                                                    .flatten()
                                                    .is_some();
                                                if !opened {
                                                    app.toast(
                                                        "warn",
                                                        "Popup blocked by browser — use the Google Sign-In link below.",
                                                    );
                                                }

                                                // Status-poll fallback in case popup messaging is blocked by browser privacy settings.
                                                let hp_poll = handle_payload;
                                                spawn_local(async move {
                                                    for _ in 0..120 {
                                                        sleep_ms(2500).await;
                                                        if web_oauth_gen.try_get_untracked() != Some(my_gen) {
                                                            break;
                                                        }
                                                        if let Ok(st_v) = api_get("/api/v1/youtube/status").await {
                                                            let accts = st_v
                                                                .get("oauth")
                                                                .map(|o| arr_field(o, &["accounts"]))
                                                                .unwrap_or(&[]);
                                                            if accts.len() > prev_acct_count {
                                                                let lbl = accts
                                                                    .first()
                                                                    .map(|a| s_field(a, &["account_label"]))
                                                                    .unwrap_or("YouTube Account");
                                                                hp_poll(json!({
                                                                    "type": "monarr-youtube-oauth",
                                                                    "ok": true,
                                                                    "label": lbl,
                                                                }));
                                                                break;
                                                            }
                                                        }
                                                    }
                                                });
                                            });
                                        },
                                    ),
                                ],
                            );

                            let waiting_box = dyn_v(move || {
                                if !web_oauth_waiting.get() {
                                    return empty();
                                }
                                let url_opt = web_oauth_url.get().filter(|u| is_safe_http_url(u));
                                view! {
                                    <div class="banner info row" role="status">
                                        <span>"Waiting for Google Sign-In in popup window..."</span>
                                        <div class="flex wrap">
                                            {url_opt.map(|u| view! {
                                                <a class="btn xs primary" href=u target="_blank" rel="noopener noreferrer">
                                                    "Open Google Sign-In"
                                                </a>
                                            })}
                                            {btn("btn xs", "Cancel", move || {
                                                web_oauth_gen.update(|g| *g += 1);
                                                web_oauth_waiting.set(false);
                                                web_oauth_url.set(None);
                                                teardown_oauth_listeners(oauth_handles);
                                            })}
                                        </div>
                                    </div>
                                }
                                .into_any()
                            });

                            let device_panel = dyn_v(move || {
                                let d = device_box.get();
                                if d.is_null() {
                                    return empty();
                                }
                                let code = s_field(&d, &["user_code"]).to_string();
                                let code_copy = code.clone();
                                let raw_url = s_field(&d, &["verification_url"]).to_string();
                                let safe_url = is_safe_http_url(&raw_url).then_some(raw_url);
                                let qr_view = d.get("qr_matrix").and_then(render_qr_svg);
                                let rem = device_remaining_secs.get();
                                let st_msg = device_poll_status.get();
                                view! {
                                    <div class="subbox stack">
                                        <div class="row g-12">
                                            {qr_view}
                                            <div class="mw-0 f-1">
                                                <div class="field-label">"Google Device Code"</div>
                                                <div class="mono fs-20 fw-700">{code}</div>
                                                <div class="field-hint">
                                                    {if rem > 0 {
                                                        crate::api::sbuf!(st_msg, " · Expires in ", fmt_duration(rem))
                                                    } else {
                                                        st_msg
                                                    }}
                                                </div>
                                                <div class="flex wrap mt-8">
                                                    {btn("btn sm", "Copy Code", move || {
                                                        copy_to_clipboard(app, code_copy.clone(), "Device code copied");
                                                    })}
                                                    {safe_url.map(|u| view! {
                                                        <a class="btn sm primary" href=u target="_blank" rel="noopener noreferrer">
                                                            "Open Google Activation"
                                                        </a>
                                                    })}
                                                    {btn("btn sm ghost", "Cancel", move || {
                                                        device_poll_gen.update(|g| *g += 1);
                                                        device_box.set(Value::Null);
                                                        device_poll_status.set(String::new());
                                                    })}
                                                </div>
                                            </div>
                                        </div>
                                    </div>
                                }
                                .into_any()
                            });

                            let client_type_badge = match client_type.as_str() {
                                "web" => Some("Web App Client"),
                                "device" => Some("TV / Device Client"),
                                "installed" => Some("Desktop / Installed"),
                                _ => None,
                            };

                            let setup_instructions = if !browser_oauth_ok {
                                "1. In Google Cloud Console, enable YouTube Data API v3. 2. Create an OAuth Client ID of type 'TVs and Limited Input devices' (no Redirect URI needed). 3. Upload the downloaded client_secret_*.json below, or paste Client ID & Secret."
                            } else {
                                "1. In Google Cloud Console, enable YouTube Data API v3. 2. Create a 'Web application' OAuth Client ID (with the Redirect URI below) or 'TVs and Limited Input devices' for Device Sign-In. 3. Upload client_secret_*.json below, or paste Client ID & Secret."
                            };

                            let creds_section = view! {
                                <details class="subbox stack" prop:open=move || oauth_creds_open.get()>
                                    <summary
                                        class="row ptr fw-600 fs-13"
                                        on:click=move |ev| {
                                            ev.prevent_default();
                                            oauth_creds_open.update(|o| *o = !*o);
                                        }
                                    >
                                        <span>"Google OAuth App Credentials"</span>
                                        <span class="flex wrap">
                                            {status_badge(
                                                if cid_configured { "ok" } else { "warn" },
                                                if cid_configured { "Client ID Ready" } else { "Setup Needed" }.to_string(),
                                            )}
                                            {client_type_badge.map(|t| status_badge("info", t.to_string()))}
                                            {sec_configured.then(|| status_badge("info", crate::api::fmt_pre("Secret: ", &(sec_hint))))}
                                            {(!cred_src.is_empty() && cred_src != "none").then(|| status_badge("", cred_src.clone()))}
                                        </span>
                                    </summary>
                                    <div class="stack mt-10">
                                        <div class="field-hint">{setup_instructions}</div>
                                        <div class="file-drop-row subbox">
                                            <div class="row g-8">
                                                <input
                                                    type="file"
                                                    accept=".json,application/json"
                                                    on:change=move |ev| {
                                                        if let Some(input) = ev
                                                            .target()
                                                            .and_then(|t| t.dyn_into::<web_sys::HtmlInputElement>().ok())
                                                        {
                                                            if let Some(file) = input.files().and_then(|fl| fl.get(0)) {
                                                                let fname = file.name();
                                                                if file.size() > 262_144.0 {
                                                                    app.toast("warn", "OAuth JSON file is too large (max 256 KiB).");
                                                                } else {
                                                                    oauth_save_busy.set(true);
                                                                    spawn_local(async move {
                                                                        let text_res = JsFuture::from(file.text()).await;
                                                                        let Ok(js_txt) = text_res else {
                                                                            let _ = oauth_save_busy.try_set(false);
                                                                            app.toast("danger", "Failed to read OAuth JSON file.");
                                                                            return;
                                                                        };
                                                                        let raw = js_txt.as_string().unwrap_or_default();
                                                                        let res = api_post(
                                                                            "/api/v1/youtube/oauth/config",
                                                                            json!({ "client_json": raw }),
                                                                        )
                                                                        .await;
                                                                        let _ = oauth_save_busy.try_set(false);
                                                                        match res {
                                                                            Ok(v) => {
                                                                                let _ = oauth_json_lbl.try_set(fname);
                                                                                let _ = oauth_sec.try_set(String::new());
                                                                                let _ = oauth_creds_open.try_set(false);
                                                                                let ctype = s_field(&v, &["client_type"]);
                                                                                let msg = match ctype {
                                                                                    "device" => "Saved TV / Device OAuth client in Vault — click Device Sign-In above!",
                                                                                    "web" => "Saved Web App OAuth client in Vault",
                                                                                    _ => "OAuth client_secret JSON sealed in Vault",
                                                                                };
                                                                                app.toast("ok", msg);
                                                                                app.trigger_refresh();
                                                                            }
                                                                            Err(e) => app.toast("danger", e.to_string()),
                                                                        }
                                                                    });
                                                                }
                                                            }
                                                            input.set_value("");
                                                        }
                                                    }
                                                />
                                                <span class="field-hint">
                                                    {move || {
                                                        let lbl = oauth_json_lbl.get();
                                                        if lbl.is_empty() {
                                                            "Upload Google Cloud client_secret_*.json (auto-detects Client ID, Secret & type)".to_string()
                                                        } else {
                                                            crate::api::fmt_pre("Imported: ", &(lbl))
                                                        }
                                                    }}
                                                </span>
                                            </div>
                                        </div>
                                        {browser_oauth_ok.then(|| {
                                            let r_disp = redirect_uri.clone();
                                            let r_cp = redir_for_copy.clone();
                                            view! {
                                                <div class="subbox row">
                                                    <div class="mw-0 f-1">
                                                        <div class="field-label">"Authorized Redirect URI (Web Application client only)"</div>
                                                        <div class="mono trunc fs-12">{r_disp}</div>
                                                    </div>
                                                    {btn("btn xs", "Copy URI", move || {
                                                        copy_to_clipboard(app, r_cp.clone(), "Redirect URI copied");
                                                    })}
                                                </div>
                                            }
                                        })}
                                        <div class="two-col">
                                            {input_sig("text", "", "Google OAuth Client ID", oauth_cid)}
                                            {input_sig(
                                                "password",
                                                "",
                                                if sec_configured { "Client Secret (leave blank to keep existing)" } else { "Google OAuth Client Secret" },
                                                oauth_sec,
                                            )}
                                        </div>
                                        <div class="flex wrap">
                                            {btn_dyn(
                                                || "btn sm primary",
                                                move || oauth_save_busy.get(),
                                                move || {
                                                    if oauth_save_busy.get() {
                                                        "Saving...".to_string()
                                                    } else {
                                                        "Save Credentials".to_string()
                                                    }
                                                },
                                                move || {
                                                    if oauth_save_busy.get_untracked() {
                                                        return;
                                                    }
                                                    let cid = oauth_cid.get_untracked().trim().to_string();
                                                    let sec = oauth_sec.get_untracked().trim().to_string();
                                                    if cid.is_empty() {
                                                        app.toast("warn", "Enter your Google OAuth Client ID.");
                                                        return;
                                                    }
                                                    oauth_save_busy.set(true);
                                                    spawn_local(async move {
                                                        let mut payload = json!({ "client_id": cid });
                                                        if !sec.is_empty() {
                                                            payload["client_secret"] = json!(sec);
                                                        }
                                                        let res = api_post("/api/v1/youtube/oauth/config", payload).await;
                                                        let _ = oauth_save_busy.try_set(false);
                                                        match res {
                                                            Ok(_) => {
                                                                let _ = oauth_sec.try_set(String::new());
                                                                let _ = oauth_creds_open.try_set(false);
                                                                app.toast("ok", "OAuth credentials sealed in Vault");
                                                                app.trigger_refresh();
                                                            }
                                                            Err(e) => app.toast("danger", e.to_string()),
                                                        }
                                                    });
                                                },
                                            )}
                                        </div>
                                    </div>
                                </details>
                            }.into_any();

                            let mut kids = vec![origin_banner, accounts_view, sign_in_row];
                            if !cid_configured {
                                kids.push(div_t(
                                    "field-hint",
                                    "Upload client_secret_*.json (or enter your Client ID) below to enable sign-in, or use Tab 1 (Takeout CSV) / Tab 2 (Cookies.txt) with zero Google Cloud setup.".to_string(),
                                ));
                            }
                            kids.push(waiting_box);
                            kids.push(device_panel);
                            kids.push(creds_section);
                            el("stack", kids)
                        }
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
                    input_sig("text", "input-sm", "Add @handle, URL, or UC...", add_ch_in),
                    btn_dyn(
                        || "btn sm primary",
                        move || add_ch_busy.get(),
                        move || {
                            if add_ch_busy.get() {
                                "Adding...".to_string()
                            } else {
                                "Add Channel".to_string()
                            }
                        },
                        move || {
                            if add_ch_busy.get_untracked() {
                                return;
                            }
                            let c = add_ch_in.get_untracked().trim().to_string();
                            if c.is_empty() {
                                app.toast("warn", "Enter a channel @handle, URL, or UC... ID.");
                                return;
                            }
                            add_ch_busy.set(true);
                            spawn_local(async move {
                                let res = api_post(
                                    "/api/v1/youtube/channels",
                                    json!({ "input": c, "download_enabled": true }),
                                )
                                .await;
                                let _ = add_ch_busy.try_set(false);
                                match res {
                                    Ok(v) => {
                                        let _ = add_ch_in.try_set(String::new());
                                        let ch_title = v
                                            .pointer("/channel/title")
                                            .and_then(Value::as_str)
                                            .unwrap_or("Channel");
                                        let queued = v
                                            .pointer("/poll/queued")
                                            .and_then(Value::as_i64)
                                            .unwrap_or(0);
                                        let msg = if queued > 0 {
                                            crate::api::sbuf!(
                                                "Added ",
                                                ch_title,
                                                " · ",
                                                queued,
                                                " video(s) queued"
                                            )
                                        } else {
                                            crate::api::fmt_wrap(
                                                "Added ",
                                                &(ch_title),
                                                " (auto-download enabled)",
                                            )
                                        };
                                        app.toast("ok", msg);
                                        app.trigger_refresh();
                                    }
                                    Err(e) => app.toast("danger", e.to_string()),
                                }
                            });
                        },
                    ),
                ],
            ),
        ],
    );

    let tab_body = dyn_v(move || match subtab.get().as_str() {
        "videos" => {
            let list = videos.get();
            if list.is_empty() {
                return empty_state(
                    "Download queue is empty",
                    "Paste a URL in Quick Grab above or enable a channel and click Poll Enabled.",
                );
            }
            let rows: Vec<AnyView> = list
                .into_iter()
                .map(|v| {
                    let id = s_field(&v, &["video_id", "id"]).to_string();
                    let title = s_field(&v, &["title"]).to_string();
                    let ch = s_field(&v, &["channel_title", "channel_id"]).to_string();
                    let st = s_field(&v, &["status"]).to_string();
                    let tone = youtube_video_status_tone(&st);
                    let busy_dis = st == "downloading" || st == "downloaded";
                    let act_lbl = if st == "failed" { "Retry" } else { "Download" };
                    tr_cells(vec![
                        td_v("", sensitive(title)),
                        td_v("", sensitive(ch)),
                        td_v("", status_badge(tone, st)),
                        td_v(
                            "",
                            btn_dis("btn xs primary", act_lbl.to_string(), busy_dis, move || {
                                fire_post_silent(
                                    app,
                                    crate::api::fmt_wrap(
                                        "/api/v1/youtube/videos/",
                                        &(url_encode(&id)),
                                        "/action",
                                    ),
                                    json!({ "action": "download" }),
                                    "Video queued for download",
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
            let list = playlists.get();
            if list.is_empty() {
                return empty_state(
                    "No playlists tracked",
                    "Add a YouTube playlist URL above (or import via ytdl-sub YAML) to mirror playlist items.",
                );
            }
            let cards: Vec<AnyView> = list
                .into_iter()
                .map(|p| {
                    el(
                        "card",
                        vec![
                            strong_cls(
                                "sensitive-text",
                                s_field(&p, &["title", "name"]).to_string(),
                            ),
                            div_t(
                                "field-hint trunc",
                                s_field(
                                    &p,
                                    &["playlist_url", "channel_url", "url", "channel_id", "id"],
                                )
                                .to_string(),
                            ),
                        ],
                    )
                })
                .collect();
            el("auto-grid", cards)
        }
        "presets" => {
            let list = presets.get();
            if list.is_empty() {
                return empty_state(
                    "No download presets",
                    "Presets control video quality, codecs, SponsorBlock, and Plex folder templates.",
                );
            }
            let cards: Vec<AnyView> = list
                .into_iter()
                .map(|p| {
                    let obj = p.get("preset").unwrap_or(&p);
                    let res = p.get("resolved").unwrap_or(&p);
                    let title = s_field(obj, &["name", "id"]).to_string();
                    let q = s_field(res, &["quality", "default_quality"]).to_string();
                    let cont = s_field(res, &["container", "container_format"]).to_string();
                    let vc = s_field(res, &["video_codec", "default_video_codec"]).to_string();
                    let out_root = s_field(res, &["output_root", "root_path"]).to_string();
                    el(
                        "card",
                        vec![
                            el(
                                "row",
                                vec![
                                    strong_t(title),
                                    status_badge(
                                        "info",
                                        crate::api::sbuf!(
                                            if q.is_empty() { "best" } else { &q },
                                            if cont.is_empty() { "" } else { " · " },
                                            cont
                                        ),
                                    ),
                                ],
                            ),
                            div_t(
                                "field-hint trunc",
                                crate::api::sbuf!(
                                    "Codec: ",
                                    if vc.is_empty() { "auto" } else { &vc },
                                    " · Root: ",
                                    if out_root.is_empty() {
                                        "default"
                                    } else {
                                        &out_root
                                    }
                                ),
                            ),
                        ],
                    )
                })
                .collect();
            el("auto-grid", cards)
        }
        "rss" => {
            let list = rss_feeds.get();
            if list.is_empty() {
                return empty_state(
                    "No RSS or podcast feeds",
                    "Add an RSS/podcast feed URL via Operations or API to track episodes.",
                );
            }
            let cards: Vec<AnyView> = list
                .into_iter()
                .map(|f| {
                    el(
                        "card",
                        vec![
                            strong_cls(
                                "sensitive-text",
                                s_field(&f, &["title", "name"]).to_string(),
                            ),
                            div_t(
                                "field-hint trunc",
                                s_field(&f, &["feed_url", "url", "id"]).to_string(),
                            ),
                        ],
                    )
                })
                .collect();
            el("auto-grid", cards)
        }
        _ => {
            let list = channels.get();
            if list.is_empty() {
                return empty_state(
                    "No YouTube channels yet",
                    "Add a @handle, channel URL, or UC... ID above, or connect via Google Sign-In / Takeout CSV.",
                );
            }
            let cards: Vec<AnyView> = list
                .into_iter()
                .map(|ch| {
                    let id = s_field(&ch, &["channel_id", "id"]).to_string();
                    let title = s_field(&ch, &["title", "name"]).to_string();
                    let handle = s_field(&ch, &["handle", "channel_url", "url"]).to_string();
                    let source = s_field(&ch, &["source"]).to_string();
                    let last_err = s_field(&ch, &["last_error"]).to_string();
                    let dl_cnt = i_field(&ch, &["downloaded_count"]);
                    let q_cnt = i_field(&ch, &["queued_count"]);
                    let enabled = b_field(&ch, &["download_enabled", "enabled", "auto_download"]);
                    let id_t = id.clone();
                    let id_t_cmp = id.clone();
                    let id_p = id.clone();
                    let id_p_cmp = id.clone();

                    let mut card_kids = vec![
                        el(
                            "row",
                            vec![
                                el(
                                    "mw-0 f-1",
                                    vec![
                                        div_t("trunc sensitive-text fw-600", title),
                                        div_t("field-hint trunc", handle),
                                    ],
                                ),
                                status_badge(
                                    if enabled { "ok" } else { "info" },
                                    if enabled { "Active" } else { "Paused" }.to_string(),
                                ),
                            ],
                        ),
                        div_t(
                            "field-hint",
                            crate::api::sbuf!(
                                if source.is_empty() {
                                    String::new()
                                } else {
                                    crate::api::fmt_suf(&(source), " · ")
                                },
                                dl_cnt,
                                " downloaded · ",
                                q_cnt,
                                " queued"
                            ),
                        ),
                    ];
                    if !last_err.is_empty() {
                        card_kids.push(div_t("banner warn", last_err));
                    }
                    card_kids.push(el(
                        "flex wrap",
                        vec![
                            btn_dyn(
                                || "btn xs",
                                move || toggle_ch_busy.get().as_deref() == Some(id_t_cmp.as_str()),
                                move || if enabled { "Disable" } else { "Enable" }.to_string(),
                                move || {
                                    if toggle_ch_busy.get_untracked().is_some() {
                                        return;
                                    }
                                    let cid = id_t.clone();
                                    toggle_ch_busy.set(Some(cid.clone()));
                                    spawn_local(async move {
                                        let res = api_post(
                                            "/api/v1/youtube/channels/bulk-select",
                                            json!({
                                                "channel_ids": [cid],
                                                "download_enabled": !enabled
                                            }),
                                        )
                                        .await;
                                        let _ = toggle_ch_busy.try_set(None);
                                        match res {
                                            Ok(_) => {
                                                app.toast(
                                                    "ok",
                                                    if enabled {
                                                        "Channel paused"
                                                    } else {
                                                        "Channel enabled for auto-polling"
                                                    },
                                                );
                                                app.trigger_refresh();
                                            }
                                            Err(e) => app.toast("danger", e.to_string()),
                                        }
                                    });
                                },
                            ),
                            btn_dyn(
                                || "btn xs primary",
                                move || poll_ch_busy.get().as_deref() == Some(id_p_cmp.as_str()),
                                move || {
                                    if poll_ch_busy.get().as_deref() == Some(id_p.as_str()) {
                                        "Polling...".to_string()
                                    } else {
                                        "Poll Now".to_string()
                                    }
                                },
                                move || {
                                    if poll_ch_busy.get_untracked().is_some() {
                                        return;
                                    }
                                    let cid = id.clone();
                                    poll_ch_busy.set(Some(cid.clone()));
                                    spawn_local(async move {
                                        let res = api_post(
                                            &crate::api::fmt_wrap(
                                                "/api/v1/youtube/channels/",
                                                &(url_encode(&cid)),
                                                "/poll",
                                            ),
                                            json!({}),
                                        )
                                        .await;
                                        let _ = poll_ch_busy.try_set(None);
                                        match res {
                                            Ok(v) => {
                                                let seen = i_field(&v, &["entries_seen"]);
                                                let disc = i_field(&v, &["discovered_new"]);
                                                let queued = i_field(&v, &["queued"]);
                                                let skipped = i_field(&v, &["skipped"]);
                                                let msg = crate::api::sbuf!(
                                                    "Channel polled: ",
                                                    seen,
                                                    " entries, ",
                                                    disc,
                                                    " new, ",
                                                    queued,
                                                    " queued (",
                                                    skipped,
                                                    " skipped)"
                                                );
                                                app.toast(
                                                    if queued > 0 { "ok" } else { "info" },
                                                    msg.clone(),
                                                );
                                                let _ = yt_banner.try_set(Some((
                                                    if queued > 0 { "ok" } else { "info" }
                                                        .to_string(),
                                                    msg,
                                                )));
                                                app.trigger_refresh();
                                            }
                                            Err(e) => {
                                                let msg = e.to_string();
                                                app.toast("danger", msg.clone());
                                                let _ = yt_banner
                                                    .try_set(Some(("danger".to_string(), msg)));
                                            }
                                        }
                                    });
                                },
                            ),
                        ],
                    ));
                    el("card", card_kids)
                })
                .collect();
            el("auto-grid", cards)
        }
    });

    let run_ytdl_import = move |dry_run: bool| {
        if ytdl_busy.get_untracked() {
            return;
        }
        let sub_yaml = ytdl_yaml_txt.get_untracked();
        let cfg_yaml = ytdl_cfg_txt.get_untracked();
        if sub_yaml.trim().is_empty() {
            app.toast("warn", "Paste or upload ytdl-sub subscriptions.yaml first.");
            return;
        }
        ytdl_busy.set(true);
        ytdl_err.set(None);
        spawn_local(async move {
            let res = api_post(
                "/api/v1/youtube/import-ytdl-sub",
                json!({
                    "config_yaml": cfg_yaml,
                    "subscriptions_yaml": sub_yaml,
                    "dry_run": dry_run,
                }),
            )
            .await;
            let _ = ytdl_busy.try_set(false);
            match res {
                Ok(v) => {
                    let ch_cnt = arr_field(&v, &["channels_to_upsert"]).len();
                    let pr_cnt = arr_field(&v, &["presets_to_create"]).len();
                    let warns = arr_field(&v, &["warnings"]).len();
                    if dry_run {
                        let _ = ytdl_preview.try_set(v);
                        app.toast(
                            "info",
                            crate::api::sbuf!(
                                "Dry-run: ",
                                ch_cnt,
                                " channel(s), ",
                                pr_cnt,
                                " preset(s)"
                            ),
                        );
                    } else if ch_cnt == 0 && pr_cnt == 0 {
                        let msg = "Parsed 0 channels and 0 presets — check YAML format or click Load Example YAML.".to_string();
                        let _ = ytdl_err.try_set(Some(msg.clone()));
                        app.toast("warn", msg);
                    } else {
                        let _ = ytdl_yaml_open.try_set(false);
                        let msg = if warns > 0 {
                            crate::api::sbuf!(
                                "Imported ",
                                ch_cnt,
                                " channel(s) & ",
                                pr_cnt,
                                " preset(s) (",
                                warns,
                                " warning(s))"
                            )
                        } else {
                            crate::api::sbuf!(
                                "Imported ",
                                ch_cnt,
                                " channel(s) & ",
                                pr_cnt,
                                " preset(s)"
                            )
                        };
                        app.toast("ok", msg.clone());
                        let _ = yt_banner.try_set(Some(("ok".to_string(), msg)));
                        app.trigger_refresh();
                    }
                }
                Err(e) => {
                    let msg = e.to_string();
                    let _ = ytdl_err.try_set(Some(msg.clone()));
                    app.toast("danger", msg);
                }
            }
        });
    };

    let yaml_modal = modal_narrow(ytdl_yaml_open, "Import ytdl-sub YAML", move || {
        let example_ytdl = "\
__preset__:
  ytdl_options:
    format: \"bestvideo[height<=1080]+bestaudio/best\"
    merge_output_format: \"mp4\"

Plex TV Show by Date:
  \"Veritasium\":
    url: \"https://www.youtube.com/channel/UCHnyfMqiRRG1u-2MsSQLbXA\"
  \"3Blue1Brown\":
    url: \"https://www.youtube.com/channel/UCYO_jab_esuFRV4b17AJtAw\"";

        vec![
            div_t(
                "field-hint",
                "Migrate existing ytdl-sub channel subscriptions & presets into Monarr.".to_string(),
            ),
            file_upload_row(
                app,
                ".yml,.yaml",
                "Upload subscriptions.yaml (<= 2 MiB) or paste below",
                ytdl_yaml_txt,
                ytdl_file_lbl,
            ),
            el(
                "flex wrap",
                vec![
                    btn("btn xs", "Load Example YAML", move || {
                        ytdl_yaml_txt.set(example_ytdl.to_string());
                        ytdl_file_lbl.set("example-subscriptions.yaml".to_string());
                        ytdl_err.set(None);
                        ytdl_preview.set(Value::Null);
                    }),
                    btn("btn xs ghost", "Clear", move || {
                        ytdl_yaml_txt.set(String::new());
                        ytdl_cfg_txt.set(String::new());
                        ytdl_file_lbl.set(String::new());
                        ytdl_err.set(None);
                        ytdl_preview.set(Value::Null);
                    }),
                ],
            ),
            textarea_sig(
                "8",
                "mono",
                "Paste ytdl-sub subscriptions.yaml...",
                ytdl_yaml_txt,
            ),
            view! {
                <details class="subbox">
                    <summary class="ptr fs-125 fw-600">
                        "Optional: config.yaml (custom presets)"
                    </summary>
                    <div class="mt-8">
                        {textarea_sig("4", "mono", "Optional ytdl-sub config.yaml (presets: ...)", ytdl_cfg_txt)}
                    </div>
                </details>
            }
            .into_any(),
            dyn_v(move || {
                let mut kids = Vec::new();
                if let Some(err) = ytdl_err.get() {
                    kids.push(div_t("banner danger", err));
                }
                let prev = ytdl_preview.get();
                if !prev.is_null() {
                    let chans = arr_field(&prev, &["channels_to_upsert"]);
                    let prs = arr_field(&prev, &["presets_to_create"]);
                    let warns = arr_field(&prev, &["warnings"]);
                    let names: Vec<String> = chans
                        .iter()
                        .take(8)
                        .map(|c| s_field(c, &["display_name", "channel_id"]).to_string())
                        .collect();
                    kids.push(div_t(
                        "banner info",
                        crate::api::sbuf!("Preview: ", chans.len(), " channel(s) (", if names.is_empty() {
                                "none".to_string()
                            } else {
                                names.join(", ")
                            }, "), ", prs.len(), " preset(s), ", warns.len(), " warning(s)"),
                    ));
                }
                el("stack", kids)
            }),
            el(
                "flex wrap",
                vec![
                    btn_dyn(
                        || "btn sm",
                        move || ytdl_busy.get(),
                        move || {
                            if ytdl_busy.get() {
                                "Working...".to_string()
                            } else {
                                "Preview (Dry-Run)".to_string()
                            }
                        },
                        move || run_ytdl_import(true),
                    ),
                    btn_dyn(
                        || "btn sm primary",
                        move || ytdl_busy.get(),
                        move || {
                            if ytdl_busy.get() {
                                "Importing...".to_string()
                            } else {
                                "Import Subscriptions".to_string()
                            }
                        },
                        move || run_ytdl_import(false),
                    ),
                ],
            ),
        ]
        .into_any()
    });

    el(
        "page-wrap",
        vec![
            toolbar,
            kpis,
            action_banner,
            connect_panel,
            subtab_bar,
            tab_body,
            yaml_modal,
        ],
    )
}

fn format_item_label(it: &Value) -> String {
    let title = s_field(it, &["title"]);
    let yr = i_field(it, &["year"]);
    if yr > 0 {
        crate::api::sbuf!(title, " (", yr, ")")
    } else {
        title.to_string()
    }
}

fn render_kometa_rule_row(app: AppState, r: Value, rule_busy: RwSignal<Option<String>>) -> AnyView {
    let id = s_field(&r, &["id", "name"]).to_string();
    let name = s_field(&r, &["name", "title"]).to_string();
    let rkind = s_field(&r, &["rule_kind"]).to_string();
    let mkind = s_field(&r, &["media_kind"]).to_string();
    let btype = s_field(&r, &["builder_type"]).to_string();
    let sched = s_field(&r, &["schedule_cron"]).to_string();
    let enabled = b_field(&r, &["enabled"]);

    let (rk_cls, rk_lbl) = if rkind.eq_ignore_ascii_case("overlay") {
        ("badge violet", "Overlay")
    } else {
        ("badge info", "Collection")
    };
    let mk_lbl = match mkind.to_ascii_lowercase().as_str() {
        "tv" | "series" => "TV",
        "channel_feed" => "Feeds",
        _ => "Movies",
    };
    let mut sub_parts = Vec::new();
    if !btype.is_empty() {
        sub_parts.push(btype.replace('_', " "));
    }
    if !sched.is_empty() {
        sub_parts.push(crate::api::fmt_pre("Schedule: ", &(sched)));
    }
    sub_parts.push(if enabled { "Active" } else { "Disabled" }.to_string());

    let id_tog = id.clone();
    let id_tog_cmp = id.clone();
    let id_del = id.clone();
    let id_del_cmp = id.clone();

    el(
        "subbox row",
        vec![
            el(
                "stack mw-0 f-1 g-4",
                vec![
                    el(
                        "flex wrap",
                        vec![
                            strong_t(name),
                            status_badge(rk_cls, rk_lbl.to_string()),
                            span_t("badge", mk_lbl.to_string()),
                        ],
                    ),
                    div_t("field-hint trunc", sub_parts.join(" · ")),
                ],
            ),
            el(
                "flex wrap",
                vec![
                    btn_dyn(
                        move || if enabled { "btn xs primary" } else { "btn xs" },
                        move || rule_busy.get().as_deref() == Some(id_tog_cmp.as_str()),
                        move || if enabled { "Enabled" } else { "Disabled" }.to_string(),
                        move || {
                            if rule_busy.get_untracked().is_some() {
                                return;
                            }
                            let rid = id_tog.clone();
                            rule_busy.set(Some(rid.clone()));
                            spawn_local(async move {
                                let res = api_put(
                                    &crate::api::fmt_pre(
                                        "/api/v1/collections/rules/",
                                        &(url_encode(&rid)),
                                    ),
                                    json!({ "enabled": !enabled }),
                                )
                                .await;
                                let _ = rule_busy.try_set(None);
                                match res {
                                    Ok(_) => {
                                        app.toast(
                                            "ok",
                                            if enabled {
                                                "Rule disabled"
                                            } else {
                                                "Rule enabled"
                                            },
                                        );
                                        app.trigger_refresh();
                                    }
                                    Err(e) => app.toast("danger", e.to_string()),
                                }
                            });
                        },
                    ),
                    btn_dyn(
                        || "btn xs danger",
                        move || rule_busy.get().as_deref() == Some(id_del_cmp.as_str()),
                        || "Delete".to_string(),
                        move || {
                            if rule_busy.get_untracked().is_some() {
                                return;
                            }
                            let rid = id_del.clone();
                            rule_busy.set(Some(rid.clone()));
                            spawn_local(async move {
                                let res = api_delete(&crate::api::fmt_pre(
                                    "/api/v1/collections/rules/",
                                    &(url_encode(&rid)),
                                ))
                                .await;
                                let _ = rule_busy.try_set(None);
                                match res {
                                    Ok(_) => {
                                        app.toast("ok", "Collection rule deleted");
                                        app.trigger_refresh();
                                    }
                                    Err(e) => app.toast("danger", e.to_string()),
                                }
                            });
                        },
                    ),
                ],
            ),
        ],
    )
}

fn render_overlay_studio_body(
    prev: Value,
    diff: Value,
    ov: Value,
    lib_items: Vec<Value>,
) -> AnyView {
    if !prev.is_null() {
        let item_id = s_field(&prev, &["item_id"]).to_string();
        let rk = s_field(&prev, &["rating_key"]).to_string();
        let badges = arr_field(&prev, &["badges"]);
        let clean_b64 = s_field(&prev, &["clean_image_base64"]).to_string();
        let clean_ct = s_field(&prev, &["clean_content_type"]);
        let clean_url = if !clean_b64.is_empty() {
            let ct = if clean_ct.is_empty() {
                "image/jpeg"
            } else {
                clean_ct
            };
            crate::api::sbuf!("data:", ct, ";base64,", clean_b64)
        } else {
            let direct = s_field(&prev, &["clean_url", "original_url", "poster_url"]).to_string();
            if !direct.is_empty() {
                direct
            } else if !item_id.is_empty() {
                crate::api::fmt_wrap("/api/v1/posters/", &(url_encode(&item_id)), "?original=1")
            } else {
                String::new()
            }
        };

        let ov_b64 = s_field(&prev, &["jpeg_base64"]).to_string();
        let ov_ct = s_field(&prev, &["content_type"]);
        let overlaid_url = if !ov_b64.is_empty() {
            let ct = if ov_ct.is_empty() {
                "image/jpeg"
            } else {
                ov_ct
            };
            crate::api::sbuf!("data:", ct, ";base64,", ov_b64)
        } else {
            s_field(&prev, &["overlaid_url", "preview_url", "rendered_url"]).to_string()
        };

        let title_lbl = lib_items
            .iter()
            .find(|it| s_field(it, &["id"]) == item_id)
            .map(format_item_label)
            .unwrap_or_else(|| item_id.clone());

        let mut kids = vec![el(
            "row",
            vec![
                strong_cls("sensitive-text", title_lbl),
                if rk.is_empty() {
                    empty()
                } else {
                    span_t("badge mono", crate::api::fmt_pre("Plex #", &(rk)))
                },
            ],
        )];

        if badges.is_empty() {
            kids.push(div_t(
                "field-hint",
                "No overlay badges matched this item's metadata/MediaInfo.".to_string(),
            ));
        } else {
            let chips: Vec<AnyView> = badges
                .iter()
                .filter_map(|b| b.as_str())
                .map(|s| span_t("badge accent", s.to_string()))
                .collect();
            kids.push(el("flex wrap", chips));
        }

        if !clean_url.is_empty() || !overlaid_url.is_empty() {
            let mut thumbs = Vec::new();
            if !clean_url.is_empty() {
                thumbs.push(overlay_thumb(
                    "Clean Original",
                    clean_url,
                    "Clean original poster",
                ));
            }
            if !overlaid_url.is_empty() {
                thumbs.push(overlay_thumb(
                    "Rendered Overlay",
                    overlaid_url,
                    "Rendered overlay poster",
                ));
            }
            kids.push(el("overlay-compare", thumbs));
        }
        kids.push(raw_json(redact_preview_json(prev), "Inspect raw JSON"));
        return el("stack", kids);
    }

    if !diff.is_null() {
        let local_only = diff.get("plex_configured").and_then(Value::as_bool) == Some(false);
        let note = s_field(&diff, &["note"]).to_string();
        let evaluated = i_field(&diff, &["collections_evaluated"]);
        let synced = i_field(&diff, &["collections_synced"]);
        let added = i_field(&diff, &["items_added"]);
        let removed = i_field(&diff, &["items_removed"]);
        let is_dry = b_field(&diff, &["dry_run"]);
        let diffs = arr_field(&diff, &["diffs"]);
        let missing = arr_field(&diff, &["missing_candidates"]);

        let mut kids = Vec::new();
        if local_only {
            let msg = if note.is_empty() {
                "Plex is not configured — showing local catalog rule preview.".to_string()
            } else {
                note
            };
            kids.push(div_t("banner info", msg));
        }
        kids.push(kv_grid(vec![
            (
                "Mode",
                if is_dry {
                    "Dry-Run Preview"
                } else {
                    "Live Sync"
                }
                .to_string(),
                "kv-val",
            ),
            ("Collections", evaluated.to_string(), "kv-val"),
            ("Synced", synced.to_string(), "kv-val"),
            (
                "To Add / Remove",
                crate::api::sbuf!("+", added, " / -", removed),
                "kv-val",
            ),
        ]));
        if diffs.is_empty() {
            kids.push(empty_state(
                "No collection diffs computed",
                "Add or enable collection rules above, then run Dry-Run Diff.",
            ));
        } else {
            let rows: Vec<AnyView> = diffs
                .iter()
                .map(|d| {
                    let cname = s_field(d, &["collection_name", "rule_id"]).to_string();
                    let sec = s_field(d, &["plex_section_key"]).to_string();
                    let n_add = arr_field(d, &["to_add"]).len();
                    let n_rem = arr_field(d, &["to_remove"]).len();
                    let n_keep = arr_field(d, &["unchanged"]).len();
                    let n_unm = arr_field(d, &["unmatched_in_plex"]).len();
                    let st_badge = if b_field(d, &["created"]) {
                        status_badge("ok", "Created".to_string())
                    } else if b_field(d, &["dry_run"]) {
                        status_badge("info", "Dry-Run".to_string())
                    } else {
                        status_badge("ok", "Synced".to_string())
                    };
                    tr_cells(vec![
                        td_v("", strong_cls("sensitive-text", cname)),
                        td_t(
                            "mono",
                            if sec.is_empty() {
                                "—".to_string()
                            } else {
                                sec
                            },
                        ),
                        td_t("mono", crate::api::fmt_pre("+", &(n_add))),
                        td_t("mono", crate::api::fmt_pre("-", &(n_rem))),
                        td_t("mono", n_keep.to_string()),
                        td_t("mono", n_unm.to_string()),
                        td_v("", st_badge),
                    ])
                })
                .collect();
            kids.push(table_view(
                &[
                    "Collection",
                    "Section",
                    "Add",
                    "Remove",
                    "Keep",
                    "Unmatched",
                    "State",
                ],
                rows,
            ));
        }
        if !missing.is_empty() {
            kids.push(div_t(
                "field-hint",
                crate::api::fmt_suf(
                    &(missing.len()),
                    " missing candidate title(s) not yet in library.",
                ),
            ));
        }
        kids.push(raw_json(diff, "Inspect raw JSON"));
        return el("stack", kids);
    }

    if ov.is_null() {
        return empty_state(
            "Loading overlay status...",
            "Select a library title above to preview poster overlays.",
        );
    }

    let applied_cnt = i_field(&ov, &["applied_count"]).max(0);
    let total_cnt = i_field(&ov, &["total"]).max(0);
    let orig_bytes = i_field(&ov, &["originals_bytes"]).max(0) as u64;
    let states = arr_field(&ov, &["states"]);

    let mut kids = vec![
        div_t(
            "field-hint",
            "Clean original posters are backed up before applying badges so every overlay can be cleanly reverted.".to_string(),
        ),
        kv_grid(vec![
            ("Active Overlays", applied_cnt.to_string(), "kv-val"),
            ("Tracked Posters", total_cnt.to_string(), "kv-val"),
            ("Backed-Up Originals", fmt_bytes(orig_bytes), "kv-val"),
        ]),
    ];

    if states.is_empty() {
        kids.push(empty_state(
            "No poster overlays applied yet",
            "Pick a library item above to preview badges, or run Preview Overlays (Dry-Run).",
        ));
    } else {
        let rows: Vec<AnyView> = states
            .iter()
            .take(50)
            .map(|st| {
                let rk = s_field(st, &["plex_item_rating_key"]).to_string();
                let cid = s_field(st, &["catalog_item_id"]).to_string();
                let title = if cid.is_empty() {
                    crate::api::fmt_pre("Plex #", &(rk))
                } else {
                    lib_items
                        .iter()
                        .find(|it| s_field(it, &["id"]) == cid)
                        .map(format_item_label)
                        .unwrap_or_else(|| cid.clone())
                };
                let applied = !s_field(st, &["applied_hash"]).is_empty();
                let err = s_field(st, &["last_error"]).to_string();
                let badges_list: Vec<AnyView> = arr_field(st, &["applied_badges"])
                    .iter()
                    .filter_map(|b| b.as_str())
                    .map(|s| span_t("badge", s.to_string()))
                    .collect();
                let badges_cell = if badges_list.is_empty() {
                    span_t("field-hint", "None".to_string())
                } else {
                    el("flex wrap", badges_list)
                };
                let st_badge = if !err.is_empty() {
                    status_badge("danger", "Error".to_string())
                } else if applied {
                    status_badge("ok", "Applied".to_string())
                } else {
                    status_badge("info", "Clean".to_string())
                };
                let ts = s_field(st, &["applied_at", "updated_at"]);
                tr_cells(vec![
                    td_v("", sensitive(title)),
                    td_t("mono", rk),
                    td_v("", badges_cell),
                    td_v("", st_badge),
                    td_v("", time_cell_view(ts)),
                ])
            })
            .collect();
        kids.push(table_view(
            &["Media Item", "Rating Key", "Badges", "Status", "Updated"],
            rows,
        ));
    }
    kids.push(raw_json(ov, "Inspect raw JSON"));
    el("stack", kids)
}

fn collections_workspace(app: AppState) -> AnyView {
    let rules = RwSignal::new(Vec::<Value>::new());
    let overlays = RwSignal::new(Value::Null);
    let diff_out = RwSignal::new(Value::Null);
    let plex_configured = RwSignal::new(Option::<bool>::None);
    let lib_items = RwSignal::new(Vec::<Value>::new());
    let lib_loading = RwSignal::new(false);
    let lib_loaded = RwSignal::new(false);

    let yaml_open = RwSignal::new(false);
    let yaml_txt = RwSignal::new(String::new());
    let yaml_file_lbl = RwSignal::new(String::new());
    let yaml_busy = RwSignal::new(false);
    let yaml_preview = RwSignal::new(Value::Null);
    let yaml_err = RwSignal::new(Option::<String>::None);

    let picker_query = RwSignal::new(String::new());
    let picker_open = RwSignal::new(false);
    let preview_id = RwSignal::new(String::new());
    let preview_label = RwSignal::new(String::new());
    let preview_out = RwSignal::new(Value::Null);
    let preview_busy = RwSignal::new(false);
    let preview_err = RwSignal::new(Option::<String>::None);

    let diff_busy = RwSignal::new(false);
    let sync_busy = RwSignal::new(false);
    let overlay_apply_busy = RwSignal::new(false);
    let overlay_run_out = RwSignal::new(Value::Null);
    let rule_busy = RwSignal::new(Option::<String>::None);

    let fetch_library_picker = move || {
        if lib_loading.get_untracked() {
            return;
        }
        lib_loading.set(true);
        spawn_local(async move {
            let res = api_get("/api/v1/library?limit=200").await;
            let _ = lib_loading.try_set(false);
            if let Ok(v) = res {
                let list = if let Some(a) = v.as_array() {
                    a.clone()
                } else {
                    arr_field(&v, &["items", "series", "movies"]).to_vec()
                };
                let _ = lib_items.try_set(list);
                let _ = lib_loaded.try_set(true);
            }
        });
    };

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let mods = app.modules.get();
        let plex_running = !mods.is_empty() && app.is_module_running("plex");
        if !mods.is_empty() && !plex_running {
            plex_configured.set(Some(false));
        }
        if !lib_loaded.get_untracked() {
            fetch_library_picker();
        }
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/collections/rules").await {
                let _ = rules.try_set(arr_field(&v, &["rules", "collections", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/collections/overlays").await {
                let _ = overlays.try_set(v);
            }
            if plex_running {
                if let Ok(v) = api_get("/api/v1/plex/status").await {
                    let _ = plex_configured.try_set(Some(b_field(&v, &["configured"])));
                }
            }
        });
    });

    let explainer = view! {
        <div class="explainer-banner">
            <div class="stack g-4">
                <div>
                    <strong>"Collections"</strong>
                    " — Auto-synced Plex collections built from Monarr rules or imported Kometa YAML."
                </div>
                <div class="field-hint">
                    <strong>"Poster Overlays"</strong>
                    " — Non-destructive 4K/HDR/Atmos & rating badges composited onto Plex posters. Clean originals are always backed up locally so you can revert anytime."
                </div>
            </div>
        </div>
    }
    .into_any();

    let kpis = dyn_v(move || {
        let rlist = rules.get();
        let total_rules = rlist.len();
        let enabled_rules = rlist.iter().filter(|r| b_field(r, &["enabled"])).count();
        let col_rules = rlist
            .iter()
            .filter(|r| !s_field(r, &["rule_kind"]).eq_ignore_ascii_case("overlay"))
            .count();
        let ov_rules = total_rules.saturating_sub(col_rules);

        let ov = overlays.get();
        let applied_cnt = i_field(&ov, &["applied_count"]).max(0);
        let total_states = i_field(&ov, &["total"]).max(0);
        let originals_bytes = i_field(&ov, &["originals_bytes"]).max(0) as u64;

        let (plex_val, plex_detail, plex_tone) = match plex_configured.get() {
            Some(true) => (
                "Connected".to_string(),
                "Ready for live collection & overlay sync".to_string(),
                "ok",
            ),
            Some(false) => (
                "Not Configured".to_string(),
                "Dry-run preview only until Plex is linked".to_string(),
                "warn",
            ),
            None => (
                "Checking...".to_string(),
                "Inspecting Plex module status".to_string(),
                "",
            ),
        };

        let kpi_children = vec![
            kpi_card(
                "Rules",
                total_rules.to_string(),
                crate::api::sbuf!(
                    enabled_rules,
                    " enabled · ",
                    col_rules,
                    " collection / ",
                    ov_rules,
                    " overlay"
                ),
            ),
            crate::components::dom::kpi_tone(
                "Applied Overlays",
                applied_cnt.to_string(),
                if applied_cnt == 0 {
                    "No active badges applied".to_string()
                } else {
                    "Active in Plex (originals preserved)".to_string()
                },
                if applied_cnt > 0 { "ok" } else { "" },
            ),
            kpi_card(
                "Backed-Up Originals",
                fmt_bytes(originals_bytes),
                if total_states == 0 {
                    "Backups created on first overlay".to_string()
                } else {
                    crate::api::fmt_suf(&(total_states), " poster backup(s) tracked")
                },
            ),
            crate::components::dom::kpi_tone("Plex Status", plex_val, plex_detail, plex_tone),
        ];
        el("kpi-grid", kpi_children)
    });

    let run_overlay_apply = move |dry_run: bool| {
        if overlay_apply_busy.get_untracked() {
            return;
        }
        overlay_apply_busy.set(true);
        spawn_local(async move {
            let res = api_post(
                "/api/v1/collections/overlays/apply",
                json!({ "dry_run": dry_run }),
            )
            .await;
            let _ = overlay_apply_busy.try_set(false);
            match res {
                Ok(v) => {
                    let applied = i_field(&v, &["applied"]);
                    let skipped = i_field(&v, &["skipped"]);
                    let eligible = i_field(&v, &["eligible_plex_items"]);
                    let count = i_field(&v, &["count"]);
                    let plex_ok = v
                        .get("plex_configured")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    let reason = s_field(&v, &["reason"]).to_string();
                    let _ = overlay_run_out.try_set(v.clone());

                    if dry_run {
                        let msg = if !reason.is_empty() {
                            crate::api::sbuf!("Overlay dry-run: ", eligible, " eligible · ", reason)
                        } else {
                            crate::api::sbuf!(
                                "Overlay dry-run: ",
                                count,
                                " evaluated, ",
                                skipped,
                                " unchanged (",
                                eligible,
                                " eligible Plex items)"
                            )
                        };
                        app.toast("info", msg);
                    } else if applied > 0 {
                        app.toast(
                            "ok",
                            crate::api::sbuf!(
                                "Applied overlays to ",
                                applied,
                                " poster(s) (",
                                skipped,
                                " unchanged)"
                            ),
                        );
                        app.trigger_refresh();
                    } else {
                        let tone = if !plex_ok || eligible == 0 {
                            "warn"
                        } else {
                            "info"
                        };
                        let msg = if !reason.is_empty() {
                            crate::api::fmt_pre("0 overlays applied — ", &(reason))
                        } else if !plex_ok {
                            "0 overlays applied — configure Plex server URL & token first."
                                .to_string()
                        } else if eligible == 0 {
                            "0 overlays applied — no Plex items linked to your catalog (sync Plex first).".to_string()
                        } else {
                            crate::api::fmt_wrap(
                                "0 overlays applied — all ",
                                &(skipped),
                                " eligible item(s) are already up-to-date.",
                            )
                        };
                        app.toast(tone, msg);
                        app.trigger_refresh();
                    }
                }
                Err(e) => app.toast("danger", e.to_string()),
            }
        });
    };

    let toolbar = el(
        "toolbar",
        vec![el(
            "toolbar-group",
            vec![
                btn_dyn(
                    || "btn sm",
                    move || diff_busy.get(),
                    move || {
                        if diff_busy.get() {
                            "Diffing...".to_string()
                        } else {
                            "Dry-Run Diff".to_string()
                        }
                    },
                    move || {
                        if diff_busy.get_untracked() {
                            return;
                        }
                        diff_busy.set(true);
                        spawn_local(async move {
                            let res = api_post("/api/v1/collections/dry-run", json!({})).await;
                            let _ = diff_busy.try_set(false);
                            match res {
                                Ok(v) => {
                                    let local_only =
                                        v.get("plex_configured").and_then(Value::as_bool)
                                            == Some(false);
                                    if local_only {
                                        let _ = plex_configured.try_set(Some(false));
                                    }
                                    let _ = preview_out.try_set(Value::Null);
                                    let _ = diff_out.try_set(v);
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
                                    if e.status == 400
                                        && plex_configured.try_get_untracked() != Some(Some(true))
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
                    },
                ),
                btn_dyn(
                    || "btn sm primary",
                    move || sync_busy.get(),
                    move || {
                        if sync_busy.get() {
                            "Syncing...".to_string()
                        } else {
                            "Sync to Plex".to_string()
                        }
                    },
                    move || {
                        if sync_busy.get_untracked() {
                            return;
                        }
                        if plex_configured.get_untracked() == Some(false) {
                            app.toast(
                                "warn",
                                "Configure Plex URL & token in Operations → Plex Server before syncing to Plex",
                            );
                            return;
                        }
                        sync_busy.set(true);
                        spawn_local(async move {
                            let res = api_post("/api/v1/collections/sync", json!({})).await;
                            let _ = sync_busy.try_set(false);
                            match res {
                                Ok(v) => {
                                    let synced = i_field(&v, &["collections_synced"]);
                                    let added = i_field(&v, &["items_added"]);
                                    let removed = i_field(&v, &["items_removed"]);
                                    let dry = b_field(&v, &["dry_run"]);
                                    let _ = preview_out.try_set(Value::Null);
                                    let _ = diff_out.try_set(v);
                                    let msg = if dry {
                                        crate::api::sbuf!("Sync preview (dry-run): ", synced, " collection(s), +", added, " / -", removed)
                                    } else {
                                        crate::api::sbuf!("Synced ", synced, " collection(s) to Plex (+", added, " / -", removed, ")")
                                    };
                                    app.toast("ok", msg);
                                    app.trigger_refresh();
                                }
                                Err(e) => app.toast("danger", e.to_string()),
                            }
                        });
                    },
                ),
                btn("btn sm", "Import Collections YAML", move || {
                    yaml_err.set(None);
                    yaml_preview.set(Value::Null);
                    yaml_open.set(true);
                }),
                btn_dyn(
                    || "btn sm",
                    move || overlay_apply_busy.get(),
                    move || {
                        if overlay_apply_busy.get() {
                            "Working...".to_string()
                        } else {
                            "Preview Overlays (Dry-Run)".to_string()
                        }
                    },
                    move || run_overlay_apply(true),
                ),
                btn_dyn(
                    || "btn sm",
                    move || overlay_apply_busy.get(),
                    move || {
                        if overlay_apply_busy.get() {
                            "Applying...".to_string()
                        } else {
                            "Apply Overlays".to_string()
                        }
                    },
                    move || run_overlay_apply(false),
                ),
                view! {
                    <button
                        class="btn sm danger"
                        type="button"
                        disabled=move || {
                            let cnt = i_field(&overlays.get(), &["applied_count"]).max(0);
                            cnt == 0 || overlay_apply_busy.get()
                        }
                        title=move || {
                            let cnt = i_field(&overlays.get(), &["applied_count"]).max(0);
                            if cnt == 0 {
                                "No active poster overlays to revert".to_string()
                            } else {
                                crate::api::fmt_wrap("Revert ", &(cnt), " overlaid Plex poster(s) back to clean originals")
                            }
                        }
                        on:click=move |_| {
                            let cnt = i_field(&overlays.get_untracked(), &["applied_count"]).max(0);
                            if cnt == 0 {
                                return;
                            }
                            app.danger_confirm.set(Some(DangerConfirmReq {
                                title: "Revert All Poster Overlays".to_string(),
                                subtitle: crate::api::fmt_wrap("Restores ", &(cnt), " clean original poster(s) in Plex"),
                                blast_summary: crate::api::fmt_wrap("Reverts ", &(cnt), " overlaid Plex poster(s) back to backed-up clean original artwork."),
                                confirm_label: crate::api::fmt_wrap("Revert ", &(cnt), " Overlay(s)"),
                                ack_label: Some(
                                    "I want to remove rendered overlay badges and restore backed-up clean original posters in Plex."
                                        .to_string(),
                                ),
                                endpoint: "/api/v1/collections/overlays/reset".to_string(),
                                method: "POST".to_string(),
                                payload: json!({}),
                                on_done_msg: crate::api::fmt_wrap("Reverted ", &(cnt), " overlay(s) to clean originals"),
                            }));
                        }
                    >
                        "Revert Overlays"
                    </button>
                }
                .into_any(),
            ],
        )],
    );

    let overlay_status_banner = dyn_v(move || {
        let v = overlay_run_out.get();
        if v.is_null() {
            return empty();
        }
        let dry = b_field(&v, &["dry_run"]);
        let plex_ok = v
            .get("plex_configured")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let eligible = i_field(&v, &["eligible_plex_items"]);
        let applied = i_field(&v, &["applied"]);
        let skipped = i_field(&v, &["skipped"]);
        let count = i_field(&v, &["count"]);
        let reason = s_field(&v, &["reason"]).to_string();

        let (cls, msg) = if dry {
            let extra = if reason.is_empty() {
                String::new()
            } else {
                crate::api::fmt_pre(" — ", &(reason))
            };
            (
                "banner info",
                crate::api::sbuf!(
                    "Overlay Dry-Run: ",
                    eligible,
                    " eligible Plex item(s), ",
                    count,
                    " evaluated, ",
                    skipped,
                    " already up-to-date",
                    extra
                ),
            )
        } else if applied > 0 {
            (
                "banner ok",
                crate::api::sbuf!(
                    "Applied overlays to ",
                    applied,
                    " item(s) (",
                    skipped,
                    " unchanged, ",
                    eligible,
                    " eligible)."
                ),
            )
        } else {
            let tone = if !plex_ok || eligible == 0 {
                "banner warn"
            } else {
                "banner info"
            };
            let why = if !reason.is_empty() {
                reason
            } else if !plex_ok {
                "Plex is not configured yet.".to_string()
            } else if eligible == 0 {
                "No synced Plex items matched your library catalog yet.".to_string()
            } else {
                crate::api::fmt_wrap(
                    "All ",
                    &(skipped),
                    " eligible item(s) already have matching overlays.",
                )
            };
            (
                tone,
                crate::api::sbuf!(
                    "Applied 0 overlays (",
                    eligible,
                    " eligible, ",
                    skipped,
                    " skipped) — ",
                    why
                ),
            )
        };

        view! {
            <div class=cls role="status">
                <span>{msg}</span>
                <div class="flex wrap">
                    {(!plex_ok).then(|| view! {
                        <button
                            class="btn xs primary"
                            type="button"
                            on:click=move |_| app.navigate(Route::Ops(OpsTab::Plex))
                        >
                            "Configure Plex"
                        </button>
                    })}
                    {btn("btn xs ghost", "Dismiss", move || overlay_run_out.set(Value::Null))}
                </div>
            </div>
        }
        .into_any()
    });

    let rules_card = el(
        "card",
        vec![
            div_t("card-title", "Collection & Overlay Rules".to_string()),
            dyn_v(move || {
                let list = rules.get();
                if list.is_empty() {
                    return empty_state(
                        "No collection rules configured",
                        "Import Kometa YAML or add declarative rules.",
                    );
                }
                let rows: Vec<AnyView> = list
                    .into_iter()
                    .map(|r| render_kometa_rule_row(app, r, rule_busy))
                    .collect();
                el("stack", rows)
            }),
        ],
    );

    let trigger_preview = move || {
        if preview_busy.get_untracked() {
            return;
        }
        let q = picker_query.get_untracked().trim().to_string();
        let sel_id = preview_id.get_untracked().trim().to_string();
        let sel_lbl = preview_label.get_untracked();
        let target_id = if !sel_id.is_empty() && q == sel_lbl {
            sel_id
        } else if let Some(found) = lib_items.get_untracked().into_iter().find(|it| {
            let tid = s_field(it, &["id"]);
            let title = s_field(it, &["title"]);
            let lbl = format_item_label(it);
            tid == q || title.eq_ignore_ascii_case(&q) || lbl.eq_ignore_ascii_case(&q)
        }) {
            s_field(&found, &["id"]).to_string()
        } else {
            q
        };

        if target_id.is_empty() {
            app.toast(
                "warn",
                "Pick a library title or paste a Catalog Item ID first.",
            );
            return;
        }
        let fallback_clean = lib_items
            .get_untracked()
            .into_iter()
            .find(|it| s_field(it, &["id"]) == target_id)
            .map(|it| item_poster_url(&it))
            .unwrap_or_default();

        preview_busy.set(true);
        preview_err.set(None);
        picker_open.set(false);
        spawn_local(async move {
            let ep = crate::api::fmt_pre(
                "/api/v1/collections/overlays/preview/",
                &(url_encode(&target_id)),
            );
            let res = api_post(&ep, json!({})).await;
            let orig_res = if res.is_ok() {
                api_post(&ep, json!({ "__fetch_original": true }))
                    .await
                    .ok()
            } else {
                None
            };
            let _ = preview_busy.try_set(false);
            match res {
                Ok(mut v) => {
                    if let Some(orig) = orig_res {
                        let b64 = s_field(&orig, &["image_base64", "jpeg_base64"]);
                        let ct = s_field(&orig, &["content_type"]);
                        if !b64.is_empty() {
                            if let Some(obj) = v.as_object_mut() {
                                obj.insert("clean_image_base64".to_string(), json!(b64));
                                if !ct.is_empty() {
                                    obj.insert("clean_content_type".to_string(), json!(ct));
                                }
                            }
                        }
                    } else if !fallback_clean.is_empty() {
                        if let Some(obj) = v.as_object_mut() {
                            obj.entry("clean_url".to_string())
                                .or_insert_with(|| json!(fallback_clean));
                        }
                    }
                    let _ = preview_out.try_set(v);
                }
                Err(e) => {
                    let msg = e.to_string();
                    let _ = preview_out.try_set(Value::Null);
                    let _ = preview_err.try_set(Some(msg.clone()));
                    app.toast("warn", msg);
                }
            }
        });
    };

    let media_picker = view! {
        <div class="pos-rel f-220">
            <input
                type="text"
                class="w-full"
                placeholder="Search library title (or paste Catalog ID)..."
                prop:value=move || picker_query.get()
                on:focus=move |_| {
                    if !lib_loaded.get_untracked() {
                        fetch_library_picker();
                    }
                    picker_open.set(true);
                }
                on:input=move |ev| {
                    let val = event_target_value(&ev);
                    picker_query.set(val.clone());
                    if val.trim().is_empty() || val != preview_label.get_untracked() {
                        preview_id.set(String::new());
                    }
                    picker_open.set(true);
                }
                on:keydown=move |ev| {
                    if ev.key() == "Escape" {
                        picker_open.set(false);
                    } else if ev.key() == "Enter" {
                        trigger_preview();
                    }
                }
            />
            {dyn_v(move || {
                if !picker_open.get() {
                    return empty();
                }
                let q = picker_query.get().trim().to_ascii_lowercase();
                let mut matches: Vec<Value> = lib_items
                    .get()
                    .into_iter()
                    .filter(|it| !item_is_youtube(it) && !item_is_podcast(it))
                    .filter(|it| {
                        if q.is_empty() {
                            return true;
                        }
                        let title = s_field(it, &["title"]).to_ascii_lowercase();
                        let id = s_field(it, &["id"]).to_ascii_lowercase();
                        let yr = i_field(it, &["year"]);
                        title.contains(&q)
                            || id.contains(&q)
                            || (yr > 0 && yr.to_string().contains(&q))
                    })
                    .take(20)
                    .collect();
                if matches.is_empty() {
                    matches = lib_items
                        .get()
                        .into_iter()
                        .filter(|it| {
                            q.is_empty()
                                || s_field(it, &["title"]).to_ascii_lowercase().contains(&q)
                                || s_field(it, &["id"]).to_ascii_lowercase().contains(&q)
                        })
                        .take(15)
                        .collect();
                }
                let rows: Vec<AnyView> = if lib_loading.get() && matches.is_empty() {
                    vec![div_t("field-hint", "Loading library items...".to_string())]
                } else if matches.is_empty() {
                    vec![div_t(
                        "field-hint",
                        "No matching library titles — paste an ID directly or clear search.".to_string(),
                    )]
                } else {
                    matches
                        .into_iter()
                        .map(|it| {
                            let id = s_field(&it, &["id"]).to_string();
                            let lbl = format_item_label(&it);
                            let (k_cls, k_lbl) = kind_badge_spec(&it);
                            let lbl_set = lbl.clone();
                            view! {
                                <button
                                    type="button"
                                    class="btn ghost sm row w-full jc-sb ta-l"
                                    on:mousedown=move |ev| {
                                        ev.prevent_default();
                                        preview_id.set(id.clone());
                                        preview_label.set(lbl_set.clone());
                                        picker_query.set(lbl_set.clone());
                                        picker_open.set(false);
                                    }
                                >
                                    <span class="trunc sensitive-text">{lbl}</span>
                                    <span class=k_cls>{k_lbl}</span>
                                </button>
                            }
                            .into_any()
                        })
                        .collect()
                };
                view! {
                    <div class="picker-dropdown">
                        <div class="row p-2-4">
                            <span class="field-hint">"Select Library Title"</span>
                            {btn("btn xs ghost", "Close", move || picker_open.set(false))}
                        </div>
                        <div class="stack g-2">{rows}</div>
                    </div>
                }
                .into_any()
            })}
        </div>
    }
    .into_any();

    let overlay_card = el(
        "card",
        vec![
            div_t("card-title", "Dry-Run Diff & Overlay Studio".to_string()),
            el(
                "flex wrap",
                vec![
                    media_picker,
                    btn_dyn(
                        || "btn sm primary",
                        move || preview_busy.get(),
                        move || {
                            if preview_busy.get() {
                                "Rendering...".to_string()
                            } else {
                                "Preview Overlay".to_string()
                            }
                        },
                        trigger_preview,
                    ),
                    dyn_v(move || {
                        if preview_out.get().is_null() && diff_out.get().is_null() {
                            return empty();
                        }
                        btn("btn sm", "Show Status", move || {
                            preview_out.set(Value::Null);
                            diff_out.set(Value::Null);
                            preview_err.set(None);
                        })
                    }),
                ],
            ),
            dyn_v(move || {
                let Some(err) = preview_err.get() else {
                    return empty();
                };
                div_t("banner warn", err)
            }),
            dyn_v(move || {
                render_overlay_studio_body(
                    preview_out.get(),
                    diff_out.get(),
                    overlays.get(),
                    lib_items.get(),
                )
            }),
        ],
    );

    let run_kometa_yaml = move |dry_run: bool| {
        if yaml_busy.get_untracked() {
            return;
        }
        let y = yaml_txt.get_untracked();
        if y.trim().is_empty() {
            app.toast("warn", "Paste or upload Kometa YAML first.");
            return;
        }
        yaml_busy.set(true);
        yaml_err.set(None);
        spawn_local(async move {
            let res = api_post(
                "/api/v1/collections/import-yaml",
                json!({ "yaml": y, "dry_run": dry_run }),
            )
            .await;
            let _ = yaml_busy.try_set(false);
            match res {
                Ok(v) => {
                    let imported = i_field(&v, &["imported_rules"]);
                    let parsed_rules = v
                        .pointer("/parsed/rules")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let warns = v
                        .pointer("/parsed/warnings")
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len);
                    if dry_run {
                        let _ = yaml_preview.try_set(v);
                        app.toast(
                            "info",
                            crate::api::fmt_wrap(
                                "Validated YAML: ",
                                &(parsed_rules.len()),
                                " rule(s) parsed",
                            ),
                        );
                    } else if imported == 0 && parsed_rules.is_empty() {
                        let msg = "0 rules imported — check YAML sections (collections, dynamic_collections, overlays) or Load Example YAML.".to_string();
                        let _ = yaml_err.try_set(Some(msg.clone()));
                        app.toast("warn", msg);
                    } else {
                        let _ = yaml_open.try_set(false);
                        let msg = if warns > 0 {
                            crate::api::sbuf!(
                                "Imported ",
                                imported,
                                " rule(s) (",
                                warns,
                                " warning(s))"
                            )
                        } else {
                            crate::api::fmt_wrap("Imported ", &(imported), " rule(s)")
                        };
                        app.toast("ok", msg);
                        app.trigger_refresh();
                    }
                }
                Err(e) => {
                    let msg = e.to_string();
                    let _ = yaml_err.try_set(Some(msg.clone()));
                    app.toast("danger", msg);
                }
            }
        });
    };

    let yaml_modal = modal_narrow(yaml_open, "Import Collections YAML", move || {
        let example_kometa = "\
collections:
  4K HDR Showcase:
    summary: \"4K & HDR releases in your library\"
    smart_filter:
      resolution: \"4k\"
    minimum_items: 1
    sync_mode: sync

dynamic_collections:
  Top Genres:
    type: genre
    media_kind: movie
    data:
      min_count: 2

overlays:
  4K & Audio Badges:
    media_kind: movie
    smart_filter:
      resolution: \"4k\"";

        vec![
            div_t(
                "field-hint",
                "Import Kometa-compatible YAML defining collections, dynamic_collections, or poster overlays. Validate with Dry-Run before saving rules.".to_string(),
            ),
            file_upload_row(
                app,
                ".yml,.yaml",
                "Upload collections.yml (<= 2 MiB) or paste below",
                yaml_txt,
                yaml_file_lbl,
            ),
            el(
                "flex wrap",
                vec![
                    btn("btn xs", "Load Example YAML", move || {
                        yaml_txt.set(example_kometa.to_string());
                        yaml_file_lbl.set("example-collections.yml".to_string());
                        yaml_err.set(None);
                        yaml_preview.set(Value::Null);
                    }),
                    btn("btn xs ghost", "Clear", move || {
                        yaml_txt.set(String::new());
                        yaml_file_lbl.set(String::new());
                        yaml_err.set(None);
                        yaml_preview.set(Value::Null);
                    }),
                ],
            ),
            textarea_sig("8", "mono", "Paste collections YAML...", yaml_txt),
            dyn_v(move || {
                let mut kids = Vec::new();
                if let Some(err) = yaml_err.get() {
                    kids.push(div_t("banner danger", err));
                }
                let prev = yaml_preview.get();
                if !prev.is_null() {
                    let pr = prev
                        .pointer("/parsed/rules")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let warns = prev
                        .pointer("/parsed/warnings")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let chips: Vec<AnyView> = pr
                        .iter()
                        .map(|r| {
                            let n = s_field(r, &["name"]).to_string();
                            let rk = s_field(r, &["rule_kind"]).to_string();
                            let tone = if rk == "overlay" { "badge violet" } else { "badge info" };
                            span_t(tone, crate::api::sbuf!(n, " (", rk, ")"))
                        })
                        .collect();
                    kids.push(el(
                        "subbox stack",
                        vec![
                            strong_t(crate::api::sbuf!("Dry-Run Validation: ", pr.len(), " rule(s) parsed · ", warns.len(), " warning(s)")),
                            if chips.is_empty() {
                                div_t("field-hint", "No rules found in YAML.".to_string())
                            } else {
                                el("flex wrap", chips)
                            },
                        ],
                    ));
                }
                el("stack", kids)
            }),
            el(
                "flex wrap",
                vec![
                    btn_dyn(
                        || "btn sm",
                        move || yaml_busy.get(),
                        move || {
                            if yaml_busy.get() {
                                "Validating...".to_string()
                            } else {
                                "Validate (Dry-Run)".to_string()
                            }
                        },
                        move || run_kometa_yaml(true),
                    ),
                    btn_dyn(
                        || "btn sm primary",
                        move || yaml_busy.get(),
                        move || {
                            if yaml_busy.get() {
                                "Importing...".to_string()
                            } else {
                                "Import Rules".to_string()
                            }
                        },
                        move || run_kometa_yaml(false),
                    ),
                ],
            ),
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
                    "Plex server is not configured — Dry-Run Diff runs a local catalog rule preview; configure Plex to diff, sync collections, and apply poster overlays."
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
            explainer,
            kpis,
            toolbar,
            plex_banner,
            overlay_status_banner,
            el("two-col", vec![rules_card, overlay_card]),
            yaml_modal,
        ],
    )
}
