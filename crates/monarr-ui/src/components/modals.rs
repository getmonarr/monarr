use crate::api::{
    api_post_form, arr_field, b_field, fmt_bytes, fmt_duration, i_field, item_fanart_url,
    item_poster_url, s_field, spawn_mutation, spawn_req_cb, spawn_req_res, url_encode,
};
use crate::components::dom as sk;
use crate::components::dom::{self, IconKind};
use crate::components::overlays::safe_http_url;
use crate::json_lite::{json, Value};
use crate::state::{AppState, DetailTarget, ISearchTarget};
use leptos::prelude::*;
use ui_kit as k;
use wasm_bindgen_futures::spawn_local;

#[inline(never)]
pub fn global_modals() -> AnyView {
    let app = expect_context::<AppState>();
    vec![
        detail_drawer(app),
        interactive_search_modal(app),
        find_add_modal(app),
        help_assistant_modal(app),
        pr_merge_modal(app),
        unified_delete_modal(app),
        transfer_remove_modal(app),
    ]
    .into_any()
}

fn drawer_shell(on_close: Box<dyn Fn()>, kids: Vec<AnyView>) -> AnyView {
    view! {
        <div class="drawer-backdrop" on:click=move |_| on_close()>
            <aside
                class="drawer-panel wide"
                role="dialog"
                aria-modal="true"
                on:click=move |ev| ev.stop_propagation()
            >{kids}</aside>
        </div>
    }
    .into_any()
}

fn modal_shell(
    backdrop_cls: &'static str,
    card_cls: &'static str,
    aria_label: &'static str,
    on_backdrop: Box<dyn Fn()>,
    head: Vec<AnyView>,
    body: Vec<AnyView>,
    foot: Option<Vec<AnyView>>,
) -> AnyView {
    let aria_opt = (!aria_label.is_empty()).then_some(aria_label);
    let foot_v = foot.map(|f| k::div("modal-foot", f));
    view! {
        <div class=backdrop_cls on:click=move |_| on_backdrop()>
            <div
                class=card_cls
                role="dialog"
                aria-modal="true"
                aria-label=aria_opt
                on:click=move |ev| ev.stop_propagation()
            >
                <div class="modal-head">{head}</div>
                <div class="modal-body">{body}</div>
                {foot_v}
            </div>
        </div>
    }
    .into_any()
}

fn h2_cls(cls: &'static str, kids: Vec<AnyView>) -> AnyView {
    dom::h2_cls(cls, kids)
}

fn h3_el(cls: &'static str, text: String) -> AnyView {
    dom::h3_t(cls, text)
}

fn img_el(cls: &'static str, src: String, alt: String) -> AnyView {
    dom::img(cls, src, alt, false)
}

fn div_role(cls: &'static str, role: &'static str, kids: Vec<AnyView>) -> AnyView {
    dom::el_role(cls, role, String::new(), false, kids)
}

fn ext_link_btn(href: String, label: &'static str) -> AnyView {
    dom::ext_link("btn xs", href, label)
}

fn input_ph_str(ph: String, sig: RwSignal<String>) -> AnyView {
    view! {
        <input
            type="text"
            placeholder=ph
            prop:value=move || sig.get()
            on:input=move |ev| sig.set(event_target_value(&ev))
        />
    }
    .into_any()
}

fn radio_row(
    name: &'static str,
    val: &'static str,
    sig: RwSignal<String>,
    label: Vec<AnyView>,
) -> AnyView {
    view! {
        <label class="check-row">
            <input
                type="radio"
                name=name
                value=val
                prop:checked=move || sig.get() == val
                on:change=move |_| sig.set(val.to_string())
            />
            <span>{label}</span>
        </label>
    }
    .into_any()
}

fn check_dyn(sig: RwSignal<bool>, label: Box<dyn Fn() -> String + Send + Sync>) -> AnyView {
    view! {
        <label class="check-row">
            <input
                type="checkbox"
                prop:checked=move || sig.get()
                on:change=move |ev| sig.set(event_target_checked(&ev))
            />
            <span>{move || label()}</span>
        </label>
    }
    .into_any()
}

fn prov_step(done_cls: &'static str, label: &'static str, hint: String) -> AnyView {
    k::div(
        done_cls,
        vec![
            k::span("field-label", label.to_string()),
            k::span("field-hint", hint),
        ],
    )
}

fn detail_drawer(app: AppState) -> AnyView {
    let prov = RwSignal::new(Value::Null);
    let rename_out = RwSignal::new(Value::Null);
    let art_candidates = RwSignal::new(Value::Null);
    let loading = RwSignal::new(false);
    let active_tab = RwSignal::new("overview".to_string());
    let mon_edit = RwSignal::new(true);
    let prof_edit = RwSignal::new("default".to_string());
    let bucket_edit = RwSignal::new(String::new());

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        if let Some(target) = app.detail_target.get() {
            active_tab.set(target.initial_tab.clone());
            if app.buckets.get_untracked().is_empty() {
                app.refresh_buckets();
            }
            loading.set(true);
            prov.set(Value::Null);
            rename_out.set(Value::Null);
            art_candidates.set(Value::Null);
            let id = target.item_id.clone();
            spawn_req_cb(
                app,
                "GET",
                crate::api::fmt_wrap("/api/v1/library/", &(url_encode(&id)), "/provenance"),
                None,
                Some(loading),
                "Failed to load provenance",
                Box::new(move |v| {
                    if let Some(item) = v.get("item") {
                        let _ = mon_edit.try_set(b_field(item, &["monitored"]));
                        let qp = s_field(item, &["quality_profile"]);
                        if !qp.is_empty() {
                            let _ = prof_edit.try_set(qp.to_string());
                        }
                        let _ = bucket_edit.try_set(s_field(item, &["bucket_id"]).to_string());
                    }
                    let _ = prov.try_set(v);
                }),
            );
        }
    });

    k::show_if(
        Box::new(move || app.detail_target.get().is_some()),
        Box::new(move || {
            k::dyn_v(Box::new(move || {
                let Some(target) = app.detail_target.get() else {
                    return sk::empty();
                };
                let item_id = target.item_id.clone();
                let data = prov.get();
                let item = data.get("item").cloned().unwrap_or(Value::Null);
                let title = s_field(&item, &["title"]).to_string();
                let display_title = if title.is_empty() {
                    item_id.clone()
                } else {
                    title
                };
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
                let bindings =
                    arr_field(&data, &["transfer_bindings", "bindings", "transfers"]).to_vec();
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

                let head = k::div(
                    "drawer-head",
                    vec![
                        dom::el(
                            "mw-0",
                            vec![
                                h2_cls("fs-17", vec![dom::sensitive(display_title.clone())]),
                                k::div_text("card-sub", crate::api::sbuf!(kind, " · ", year)),
                            ],
                        ),
                        k::div(
                            "flex wrap",
                            vec![
                                dom::btn_icon(
                                    "btn sm primary",
                                    IconKind::Search,
                                    14,
                                    "Interactive Search",
                                    move || {
                                        app.isearch_target.set(Some(ISearchTarget {
                                            item_id: id_for_search.clone(),
                                            title: title_for_search.clone(),
                                            query: title_for_search.clone(),
                                            node_id: None,
                                        }));
                                    },
                                ),
                                dom::btn_icon(
                                    "btn sm danger",
                                    IconKind::Trash,
                                    14,
                                    "Delete",
                                    move || {
                                        app.delete_target.set(Some(crate::state::DeleteTarget {
                                            ids: vec![id_for_del.clone()],
                                            label: title_for_del.clone(),
                                        }));
                                    },
                                ),
                                k::btn(
                                    "btn sm",
                                    "Close",
                                    Box::new(move || app.detail_target.set(None)),
                                ),
                            ],
                        ),
                    ],
                );

                let mut tab_btns: Vec<AnyView> = [
                    ("overview", "Provenance & Nodes"),
                    ("transfers", "Transfers & History"),
                    ("files", "Files & Rename"),
                    ("artwork", "Artwork Picker"),
                    ("edit", "Edit & External IDs"),
                ]
                .into_iter()
                .map(|(t, label)| {
                    let id_art = id_for_art.get_value();
                    let id_ren = id_for_art.get_value();
                    dom::btn_dyn(
                        move || {
                            if active_tab.get() == t {
                                "subnav-tab active"
                            } else {
                                "subnav-tab"
                            }
                        },
                        || false,
                        move || label.to_string(),
                        move || {
                            active_tab.set(t.to_string());
                            if t == "artwork" && art_candidates.get_untracked().is_null() {
                                spawn_req_res(
                                    "GET",
                                    crate::api::fmt_wrap(
                                        "/api/v1/library/",
                                        &(url_encode(&id_art)),
                                        "/artwork/candidates",
                                    ),
                                    None,
                                    Box::new(move |res| {
                                        if let Ok(v) = res {
                                            let _ = art_candidates.try_set(v);
                                        }
                                    }),
                                );
                            } else if t == "files" && rename_out.get_untracked().is_null() {
                                spawn_req_res(
                                    "GET",
                                    crate::api::fmt_wrap(
                                        "/api/v1/library/",
                                        &(url_encode(&id_ren)),
                                        "/rename-preview",
                                    ),
                                    None,
                                    Box::new(move |res| {
                                        if let Ok(v) = res {
                                            let _ = rename_out.try_set(v);
                                        }
                                    }),
                                );
                            }
                        },
                    )
                })
                .collect();

                tab_btns.push(k::show_if(
                    Box::new(move || app.is_module_compiled("media-subtitles")),
                    Box::new(move || {
                        dom::btn_dyn(
                            move || {
                                if active_tab.get() == "subtitles" {
                                    "subnav-tab active"
                                } else {
                                    "subnav-tab"
                                }
                            },
                            || false,
                            || "Subtitles".to_string(),
                            move || active_tab.set("subtitles".to_string()),
                        )
                    }),
                ));

                let subnav = dom::el("subnav-bar p-8-20", vec![k::div("subnav-tabs", tab_btns)]);

                let mut hero_kids = Vec::new();
                if !fanart.is_empty() || !poster.is_empty() {
                    let bg = if !fanart.is_empty() {
                        fanart
                    } else {
                        poster.clone()
                    };
                    hero_kids.push(dom::img(
                        "detail-hero-bg backdrop-img",
                        bg,
                        String::new(),
                        true,
                    ));
                }
                if !poster.is_empty() {
                    hero_kids.push(img_el("detail-hero-poster", poster, display_title));
                }
                let mut hero_body_kids = vec![k::div(
                    "flex wrap",
                    vec![
                        dom::status_badge(
                            if monitored { "ok" } else { "info" },
                            if monitored {
                                "Monitored"
                            } else {
                                "Unmonitored"
                            }
                            .to_string(),
                        ),
                        dom::status_badge(
                            if hnr_locked { "warn" } else { "ok" },
                            if hnr_locked {
                                "HnR Protected"
                            } else {
                                "No HnR Lock"
                            }
                            .to_string(),
                        ),
                        dom::status_badge(
                            if max_nlink > 1 { "accent" } else { "info" },
                            crate::api::fmt_pre("Max nlink: ", &(max_nlink)),
                        ),
                    ],
                )];
                if !path.is_empty() {
                    hero_body_kids.push(k::div_text("mono field-hint sensitive-text", path));
                }
                hero_body_kids.push(k::div(
                    "prov-stepper",
                    vec![
                        prov_step(
                            "prov-step done",
                            "1. Catalog",
                            crate::api::fmt_suf(&(ext_ids.len()), " IDs"),
                        ),
                        prov_step(
                            if nodes.is_empty() {
                                "prov-step"
                            } else {
                                "prov-step done"
                            },
                            "2. Nodes",
                            crate::api::fmt_suf(&(nodes.len()), " items"),
                        ),
                        prov_step(
                            if bindings.is_empty() {
                                "prov-step"
                            } else {
                                "prov-step active"
                            },
                            "3. Transfers",
                            crate::api::fmt_suf(&(bindings.len()), " bound"),
                        ),
                        prov_step(
                            if files.is_empty() {
                                "prov-step"
                            } else {
                                "prov-step done"
                            },
                            "4. Hardlinks",
                            crate::api::fmt_suf(&(files.len()), " files"),
                        ),
                        prov_step(
                            if grabs.is_empty() {
                                "prov-step"
                            } else {
                                "prov-step done"
                            },
                            "5. Grab Log",
                            crate::api::fmt_suf(&(grabs.len()), " grabs"),
                        ),
                    ],
                ));
                hero_kids.push(k::div("detail-hero-body", hero_body_kids));

                let nodes_sv = StoredValue::new(nodes);
                let item_id_sv = StoredValue::new(item_id);
                let kind_sv = StoredValue::new(kind);
                let bindings_sv = StoredValue::new(bindings);
                let grabs_sv = StoredValue::new(grabs);
                let files_sv = StoredValue::new(files);

                let tab_overview = k::show_if(
                    Box::new(move || active_tab.get() == "overview"),
                    Box::new(move || {
                        let ns = nodes_sv.get_value();
                        let total = ns.len();
                        let iid = item_id_sv.get_value();
                        let item_kind = kind_sv.get_value().to_ascii_lowercase();
                        let content = if ns.is_empty() {
                            k::div_text(
                                "field-hint",
                                "No child nodes recorded for this item.".to_string(),
                            )
                        } else {
                            let rows: Vec<Vec<AnyView>> = ns
                                .iter()
                                .take(120)
                                .map(|n| {
                                    let nid = s_field(n, &["id"]).to_string();
                                    let ntitle = s_field(n, &["title"]).to_string();
                                    let label = s_field(n, &["code", "label"]).to_string();
                                    let nkind = s_field(n, &["node_kind"]).to_ascii_lowercase();
                                    let idx = i_field(n, &["index_number", "season"]);
                                    let sec = i_field(n, &["secondary_index", "episode", "number"]);
                                    let label_disp = if !label.is_empty() {
                                        label
                                    } else if nkind == "season" {
                                        if idx <= 0 {
                                            "Specials".to_string()
                                        } else {
                                            crate::api::fmt_pre("Season ", &idx)
                                        }
                                    } else if nkind == "episode" || (idx > 0 && sec > 0) {
                                        if idx > 0 || sec > 0 {
                                            crate::api::sbuf!(
                                                "S",
                                                crate::api::PadVal(&idx, 2),
                                                "E",
                                                crate::api::PadVal(&sec, 2)
                                            )
                                        } else {
                                            "Episode".to_string()
                                        }
                                    } else if nkind == "video"
                                        || item_kind == "channel_feed"
                                        || item_kind == "youtube"
                                    {
                                        if idx > 0 {
                                            crate::api::fmt_pre("#", &idx)
                                        } else {
                                            "Video".to_string()
                                        }
                                    } else if idx > 0 {
                                        crate::api::fmt_pre("#", &idx)
                                    } else {
                                        "Item".to_string()
                                    };
                                    let raw_date = s_field(
                                        n,
                                        &["air_or_release_at", "air_date", "release_date"],
                                    );
                                    let date = if raw_date.len() >= 10 {
                                        raw_date[..10].to_string()
                                    } else if raw_date.is_empty() {
                                        "—".to_string()
                                    } else {
                                        raw_date.to_string()
                                    };
                                    let avail = b_field(n, &["has_file", "available"])
                                        || s_field(n, &["status"])
                                            .eq_ignore_ascii_case("available");
                                    let id_s = iid.clone();
                                    let t_s = ntitle.clone();
                                    vec![
                                        k::span("mono", label_disp),
                                        sk::sensitive(ntitle),
                                        k::span("mono", date),
                                        sk::status_badge(
                                            if avail { "ok" } else { "warn" },
                                            if avail { "Available" } else { "Missing" }.to_string(),
                                        ),
                                        k::btn(
                                            "btn xs",
                                            "Search",
                                            Box::new(move || {
                                                app.isearch_target.set(Some(ISearchTarget {
                                                    item_id: id_s.clone(),
                                                    title: t_s.clone(),
                                                    query: t_s.clone(),
                                                    node_id: Some(nid.clone()),
                                                }));
                                            }),
                                        ),
                                    ]
                                })
                                .collect();
                            k::table_cls(
                                &["Node", "Title", "Air / Date", "Status", "Action"],
                                rows,
                                "fill-scroll",
                                "",
                            )
                        };
                        let head_right = if total > 120 {
                            k::div(
                                "flex wrap",
                                vec![
                                    k::span(
                                        "field-hint",
                                        crate::api::fmt_wrap(
                                            "Showing first 120 of ",
                                            &(total),
                                            " nodes",
                                        ),
                                    ),
                                    k::span("badge", crate::api::fmt_suf(&(total), " total")),
                                ],
                            )
                        } else {
                            k::span("badge", crate::api::fmt_suf(&(total), " total"))
                        };
                        k::div(
                            "stack fill-pane",
                            vec![k::div(
                                "card fill-card",
                                vec![
                                    k::card_head("Episodes / Nodes".to_string(), head_right),
                                    content,
                                ],
                            )],
                        )
                    }),
                );

                let tab_transfers = k::show_if(
                    Box::new(move || active_tab.get() == "transfers"),
                    Box::new(move || {
                        let bs = bindings_sv.get_value();
                        let gs = grabs_sv.get_value();
                        let b_body = if bs.is_empty() {
                            k::div_text(
                                "field-hint",
                                "No active or historical transfer bindings.".to_string(),
                            )
                        } else {
                            let rows: Vec<Vec<AnyView>> = bs
                                .iter()
                                .map(|b| {
                                    let name = s_field(b, &["release_title", "name", "info_hash"])
                                        .to_string();
                                    let state = s_field(b, &["state"]).to_string();
                                    let hnr = b_field(b, &["hnr_protected"]);
                                    vec![
                                        sk::sensitive(name),
                                        k::span("badge info", state),
                                        sk::text(if hnr { "Locked" } else { "Clear" }),
                                    ]
                                })
                                .collect();
                            k::table(&["Release / Hash", "State", "HnR Lock"], rows, "")
                        };
                        let g_body = if gs.is_empty() {
                            k::div_text("field-hint", "No grabs logged.".to_string())
                        } else {
                            let rows: Vec<Vec<AnyView>> = gs
                                .iter()
                                .map(|g| {
                                    vec![
                                        sk::sensitive(
                                            s_field(g, &["release_title", "title"]).to_string(),
                                        ),
                                        s_field(g, &["indexer_name", "indexer_id"])
                                            .to_string()
                                            .into_any(),
                                        k::span("mono", i_field(g, &["score"]).to_string()),
                                        k::span(
                                            "mono",
                                            s_field(g, &["grabbed_at", "created_at"]).to_string(),
                                        ),
                                    ]
                                })
                                .collect();
                            k::table(&["Release", "Indexer", "Score", "At"], rows, "")
                        };
                        k::div(
                            "stack",
                            vec![
                                k::div(
                                    "card",
                                    vec![
                                        k::div_text("card-title", "Bound Transfers".to_string()),
                                        b_body,
                                    ],
                                ),
                                k::div(
                                    "card",
                                    vec![
                                        k::div_text("card-title", "Grab History".to_string()),
                                        g_body,
                                    ],
                                ),
                            ],
                        )
                    }),
                );

                let tab_files = k::show_if(
                    Box::new(move || active_tab.get() == "files"),
                    Box::new(move || {
                        let fs = files_sv.get_value();
                        let f_body = if fs.is_empty() {
                            k::div_text("field-hint", "No files linked on disk yet.".to_string())
                        } else {
                            let rows: Vec<Vec<AnyView>> = fs
                                .iter()
                                .map(|f| {
                                    let p = s_field(f, &["path", "relative_path"]).to_string();
                                    let sz = fmt_bytes(
                                        i_field(f, &["size_bytes", "size"]).max(0) as u64
                                    );
                                    let nl = i_field(f, &["nlink"]);
                                    vec![
                                        k::span("mono sensitive-text", p),
                                        k::span("mono", sz),
                                        k::span("mono", nl.to_string()),
                                    ]
                                })
                                .collect();
                            k::table(&["Path", "Size", "nlink"], rows, "")
                        };
                        k::div(
                            "stack",
                            vec![
                                k::div(
                                    "card",
                                    vec![
                                        k::div_text(
                                            "card-title",
                                            "Media Files & Hardlink Inodes".to_string(),
                                        ),
                                        f_body,
                                    ],
                                ),
                                k::div(
                                    "card",
                                    vec![
                                        k::div_text(
                                            "card-title",
                                            "Organizer Rename Preview".to_string(),
                                        ),
                                        k::dyn_v(Box::new(move || {
                                            sk::structured(
                                                rename_out.get(),
                                                "Click Preview Rename above to compute destination paths.",
                                                true,
                                            )
                                        })),
                                    ],
                                ),
                            ],
                        )
                    }),
                );

                let tab_artwork = k::show_if(
                    Box::new(move || active_tab.get() == "artwork"),
                    Box::new(move || {
                        k::div(
                            "card",
                            vec![
                                k::div_text(
                                    "card-title",
                                    "Artwork Candidates (Pin Poster / Fanart)".to_string(),
                                ),
                                k::dyn_v(Box::new(move || {
                                    let cands = arr_field(
                                        &art_candidates.get(),
                                        &["posters", "candidates", "items"],
                                    )
                                    .to_vec();
                                    if cands.is_empty() {
                                        return k::div_text(
                                            "field-hint",
                                            "No alternate artwork candidates returned.".to_string(),
                                        );
                                    }
                                    let cards: Vec<AnyView> = cands
                                        .into_iter()
                                        .map(|c| {
                                            let u =
                                                s_field(&c, &["url", "thumbnail_url"]).to_string();
                                            let u_pin = u.clone();
                                            let id_pin = id_for_art.get_value();
                                            k::div(
                                                "poster-card",
                                                vec![
                                                    k::div(
                                                        "poster-art",
                                                        vec![img_el("", u, "Artwork".to_string())],
                                                    ),
                                                    k::div(
                                                        "poster-meta",
                                                        vec![k::btn(
                                                            "btn xs primary",
                                                            "Pin Poster",
                                                            Box::new(move || {
                                                                spawn_mutation(
                                                                    app,
                                                                    "POST",
                                                                    crate::api::fmt_wrap("/api/v1/library/", &(url_encode(&id_pin)), "/artwork/pin"),
                                                                    Some(json!({ "kind": "poster", "url": u_pin })),
                                                                    "Poster pinned",
                                                                    None,
                                                                );
                                                            }),
                                                        )],
                                                    ),
                                                ],
                                            )
                                        })
                                        .collect();
                                    k::div("poster-grid", cards)
                                })),
                            ],
                        )
                    }),
                );

                let tab_edit = k::show_if(
                    Box::new(move || active_tab.get() == "edit"),
                    Box::new(move || {
                        let ext_badges: Vec<AnyView> = ext_ids_sv
                            .get_value()
                            .iter()
                            .map(|e| {
                                let prov_name = s_field(e, &["provider", "source"]);
                                let val = s_field(e, &["external_id", "value", "id"]);
                                k::span("badge mono", crate::api::sbuf!(prov_name, ": ", val))
                            })
                            .collect();
                        let bucket_sel = dom::el(
                            "field",
                            vec![
                                dom::div_t("field-label", "Library Bucket".to_string()),
                                dom::select_ex(
                                    "",
                                    "input-sm",
                                    "Library Bucket",
                                    Box::new(move || bucket_edit.get()),
                                    Box::new(move |v| bucket_edit.set(v)),
                                    Box::new(move || {
                                        let mut opts =
                                            vec![(String::new(), "No Bucket".to_string())];
                                        for b in app.buckets.get() {
                                            let bid = s_field(&b, &["id"]).to_string();
                                            let bname = s_field(&b, &["name"]).to_string();
                                            if !bid.is_empty() {
                                                opts.push((bid, bname));
                                            }
                                        }
                                        opts
                                    }),
                                ),
                            ],
                        );
                        k::div(
                            "card",
                            vec![
                                k::div_text(
                                    "card-title",
                                    "Edit Monitoring, Quality & Bucket".to_string(),
                                ),
                                k::check(
                                    "Monitored for automated acquisition & upgrades",
                                    mon_edit,
                                ),
                                k::input("Quality Profile", "text", "", prof_edit),
                                bucket_sel,
                                k::div(
                                    "flex",
                                    vec![k::btn(
                                        "btn primary",
                                        "Save Changes",
                                        Box::new(move || {
                                            let id_s = id_for_save.get_value();
                                            let mon = mon_edit.get_untracked();
                                            let qp = prof_edit.get_untracked();
                                            let b_raw = bucket_edit.get_untracked();
                                            let b_val = if b_raw.trim().is_empty() {
                                                Value::Null
                                            } else {
                                                json!(b_raw)
                                            };
                                            spawn_req_cb(
                                                app,
                                                "PATCH",
                                                crate::api::fmt_pre(
                                                    "/api/v1/library/",
                                                    &(url_encode(&id_s)),
                                                ),
                                                Some(json!({
                                                    "monitored": mon,
                                                    "quality_profile": qp,
                                                    "bucket_id": b_val
                                                })),
                                                None,
                                                "Update failed",
                                                Box::new(move |_| {
                                                    app.toast("ok", "Item updated");
                                                    app.refresh_buckets();
                                                    app.trigger_refresh();
                                                }),
                                            );
                                        }),
                                    )],
                                ),
                                k::div(
                                    "subbox",
                                    vec![
                                        dom::div_t("field-label mb-6", "External IDs".to_string()),
                                        k::div("flex wrap", ext_badges),
                                    ],
                                ),
                            ],
                        )
                    }),
                );

                let tab_subs = k::show_if(
                    Box::new(move || {
                        active_tab.get() == "subtitles" && app.is_module_compiled("media-subtitles")
                    }),
                    Box::new(move || render_subtitles_drawer_tab(app, id_for_art.get_value())),
                );

                let body = k::div(
                    "drawer-body",
                    vec![
                        k::show_if(
                            Box::new(move || loading.get()),
                            Box::new(|| dom::el("skeleton h-120", vec![])),
                        ),
                        k::div("detail-hero", hero_kids),
                        tab_overview,
                        tab_transfers,
                        tab_files,
                        tab_artwork,
                        tab_edit,
                        tab_subs,
                    ],
                );

                drawer_shell(
                    Box::new(move || app.detail_target.set(None)),
                    vec![head, subnav, body],
                )
            }))
        }),
    )
}

pub(crate) mod ui_kit {
    use super::*;

    pub fn dyn_v(f: Box<dyn Fn() -> AnyView + Send + Sync>) -> AnyView {
        dom::dyn_v_boxed(f)
    }

    pub fn show_if(
        when: Box<dyn Fn() -> bool + Send + Sync>,
        body: Box<dyn Fn() -> AnyView + Send + Sync>,
    ) -> AnyView {
        dom::show_if_boxed(when, body)
    }

    pub fn div(cls: &'static str, children: Vec<AnyView>) -> AnyView {
        dom::el(cls, children)
    }

    pub fn div_text(cls: &'static str, text: String) -> AnyView {
        dom::div_t(cls, text)
    }

    pub fn span(cls: &'static str, text: String) -> AnyView {
        dom::span_t(cls, text)
    }

    pub fn strong(text: String) -> AnyView {
        dom::strong_t(text)
    }

    pub fn card_head(title: String, right: AnyView) -> AnyView {
        div("card-head", vec![div_text("card-title", title), right])
    }

    pub fn btn(cls: &'static str, label: &'static str, cb: Box<dyn Fn()>) -> AnyView {
        dom::btn_boxed(cls, label.to_string(), false, cb)
    }

    pub fn btn_dis(
        cls: &'static str,
        label: &'static str,
        disabled: Box<dyn Fn() -> bool + Send + Sync>,
        title: &'static str,
        cb: Box<dyn Fn()>,
    ) -> AnyView {
        dom::btn_dis_fn(cls, label, disabled, title, cb)
    }

    pub fn input(
        label: &'static str,
        ty: &'static str,
        ph: &'static str,
        sig: RwSignal<String>,
    ) -> AnyView {
        dom::field_input_ty(label, ty, ph, sig)
    }

    pub fn check(label: &'static str, sig: RwSignal<bool>) -> AnyView {
        dom::checkbox_row("check-row", label, sig)
    }

    pub fn select(
        label: &'static str,
        sig: RwSignal<String>,
        opts: &'static [(&'static str, &'static str)],
    ) -> AnyView {
        dom::field_select(label, sig, opts)
    }

    pub fn select_dyn(sig: RwSignal<String>, opts: Vec<(String, String)>) -> AnyView {
        dom::select_sig("f-160", opts, sig)
    }

    pub fn table(
        headers: &'static [&'static str],
        rows: Vec<Vec<AnyView>>,
        extra_cls: &'static str,
    ) -> AnyView {
        table_cls(headers, rows, extra_cls, "")
    }

    pub fn table_cls(
        headers: &'static [&'static str],
        rows: Vec<Vec<AnyView>>,
        extra_cls: &'static str,
        wrap_cls: &'static str,
    ) -> AnyView {
        let cls = if extra_cls.is_empty() {
            wrap_cls
        } else {
            extra_cls
        };
        dom::table_cells(headers, rows, cls)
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
                    let flags = crate::api::sbuf!(
                        lang,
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
                                crate::api::fmt_wrap(
                                    "/api/v1/subtitles/files/",
                                    &(url_encode(&fid_req)),
                                    "/download",
                                ),
                                Some(payload.clone()),
                                "Subtitle download queued",
                                Some(tick),
                            );
                        }),
                    );
                    vec![
                        span("mono", crate::api::fmt_suf(&(score), "%")),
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
                "scroll-sm",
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
        spawn_req_cb(
            app,
            "GET",
            crate::api::fmt_wrap("/api/v1/subtitles/items/", &(url_encode(&id)), "/tracks"),
            None,
            None,
            "Failed to load subtitles",
            Box::new(move |v| {
                let _ = sel_prof.try_set(if b_field(&v, &["disabled"]) {
                    "__disabled__".to_string()
                } else {
                    s_field(&v, &["profile_id"]).to_string()
                });
                if up_file_id.get_untracked().is_empty() {
                    if let Some(first) = arr_field(&v, &["files"]).first() {
                        let _ = up_file_id.try_set(s_field(first, &["media_file_id"]).to_string());
                    }
                }
                let _ = data.try_set(v);
            }),
        );
        spawn_req_res(
            "GET",
            "/api/v1/subtitles/profiles".to_string(),
            None,
            Box::new(move |res| {
                if let Ok(v) = res {
                    let _ = profiles.try_set(arr_field(&v, &["profiles", "items"]).to_vec());
                }
            }),
        );
    });

    let run_search = move |fid_opt: Option<String>| {
        let id = id_sv.get_value();
        let body = fid_opt
            .map(|fid| json!({ "file_id": fid }))
            .unwrap_or_else(|| json!({}));
        spawn_req_cb(
            app,
            "POST",
            crate::api::fmt_wrap("/api/v1/subtitles/items/", &(url_encode(&id)), "/search"),
            Some(body),
            Some(searching),
            "Subtitle search failed",
            Box::new(move |v| {
                let cnt = arr_field(&v, &["candidates"]).len();
                let _ = search_res.try_set(v);
                app.toast(
                    "ok",
                    crate::api::fmt_wrap("Found ", &(cnt), " subtitle candidate(s)"),
                );
            }),
        );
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
                                crate::api::fmt_wrap(
                                    "/api/v1/subtitles/items/",
                                    &(url_encode(&id)),
                                    "/profile",
                                ),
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
                    return sk::empty();
                }
                let heading = crate::api::fmt_wrap(
                    "Search Candidates (",
                    &(arr_field(&sr, &["candidates"]).len()),
                    ")",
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
                                    crate::api::fmt_pre("Upgrade:", &(ml))
                                } else {
                                    crate::api::fmt_pre("Missing:", &(ml))
                                }
                            })
                            .collect::<Vec<_>>()
                            .join(" · ");
                        let summary = crate::api::sbuf!(embedded, " embedded · ", tracks.len(), " sidecar", if missing.is_empty() {
                                String::new()
                            } else {
                                crate::api::fmt_pre(" · ", &(missing))
                            });
                        let fid_s = fid;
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
                                            crate::api::fmt_wrap("Synced (", &(off_ms), "ms)")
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
                                                let body = json!({ "video_path": vp, "sidecar_path": sp });
                                                spawn_req_cb(
                                                    app,
                                                    "POST",
                                                    crate::api::fmt_wrap("/api/v1/subtitles/tracks/", &(url_encode(&tid_sy)), "/sync"),
                                                    Some(body),
                                                    None,
                                                    "Subtitle sync failed",
                                                    Box::new(move |v| {
                                                        if b_field(&v, &["synced"]) {
                                                            let off = i_field(&v, &["offset_ms", "sync_offset_ms"]);
                                                            let msg = if off != 0 { crate::api::fmt_wrap("Subtitle synced (", &(off), " ms)") } else { "Subtitle synced".to_string() };
                                                            app.toast("ok", msg);
                                                        } else {
                                                            let err = s_field(&v, &["error", "message"]);
                                                            app.toast("danger", if err.is_empty() { "Subtitle sync failed" } else { err });
                                                        }
                                                        local_tick.update(|n| *n += 1);
                                                    }),
                                                );
                                            })),
                                            k::btn("btn xs warning", "Blacklist", Box::new(move || {
                                                spawn_mutation(app, "POST", crate::api::fmt_wrap("/api/v1/subtitles/tracks/", &(url_encode(&tid_bl)), "/blacklist"), Some(json!({ "reason": "blacklisted via UI" })), "Subtitle blacklisted", Some(local_tick));
                                            })),
                                            k::btn("btn xs danger", "Delete", Box::new(move || {
                                                spawn_mutation(app, "DELETE", crate::api::fmt_pre("/api/v1/subtitles/tracks/", &(url_encode(&tid_dl))), None, "Subtitle track deleted", Some(local_tick));
                                            })),
                                        ],
                                    );
                                    vec![
                                        k::span("badge", lang),
                                        k::span("", if prov.is_empty() { "sidecar".to_string() } else { prov }),
                                        k::span("mono", if score > 0 { crate::api::fmt_suf(&(score), "%") } else { "—".to_string() }),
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
                                &crate::api::fmt_wrap(
                                    "/api/v1/subtitles/files/",
                                    &(url_encode(&fid)),
                                    "/upload",
                                ),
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

#[inline(never)]
fn interactive_search_modal(app: AppState) -> AnyView {
    let results = RwSignal::new(Vec::<Value>::new());
    let report = RwSignal::new(Value::Null);
    let loading = RwSignal::new(false);
    let filter_mode = RwSignal::new("all".to_string());
    let query_input = RwSignal::new(String::new());
    let yt_grab_busy = RwSignal::new(Option::<String>::None);

    let run_isearch = move |item_id: String, q: String, node_id: Option<String>| {
        loading.set(true);
        results.set(Vec::new());
        report.set(Value::Null);
        let payload = json!({
            "query": q,
            "node_id": node_id,
            "include_youtube": true
        });
        spawn_req_cb(
            app,
            "POST",
            crate::api::fmt_wrap(
                "/api/v1/library/",
                &(url_encode(&item_id)),
                "/interactive-search",
            ),
            Some(payload),
            Some(loading),
            "Search failed",
            Box::new(move |v| {
                let list = if let Some(arr) = v.as_array() {
                    arr.clone()
                } else {
                    arr_field(&v, &["results", "candidates", "releases"]).to_vec()
                };
                let _ = report.try_set(v);
                let _ = results.try_set(list);
            }),
        );
    };

    Effect::new(move |_| {
        if let Some(t) = app.isearch_target.get() {
            query_input.set(t.query.clone());
            filter_mode.set("all".to_string());
            run_isearch(t.item_id, t.query, t.node_id);
        }
    });

    k::show_if(
        Box::new(move || app.isearch_target.get().is_some()),
        Box::new(move || {
            k::dyn_v(Box::new(move || {
                let Some(target) = app.isearch_target.get() else {
                    return sk::empty();
                };
                let item_id = StoredValue::new(target.item_id.clone());
                let node_id_sv = StoredValue::new(target.node_id.clone());

                let trigger_retry = move || {
                    let q = query_input.get_untracked().trim().to_string();
                    run_isearch(item_id.get_value(), q, node_id_sv.get_value());
                };

                let search_bar = k::div(
                    "flex wrap g-8",
                    vec![
                        dom::enter_input(
                            Box::new(|| "search"),
                            "f-180",
                            "Edit search query...",
                            query_input,
                            Box::new(trigger_retry),
                        ),
                        dom::btn_dyn(
                            || "btn sm primary",
                            move || loading.get(),
                            move || {
                                if loading.get() {
                                    "Searching...".to_string()
                                } else {
                                    "Search".to_string()
                                }
                            },
                            trigger_retry,
                        ),
                    ],
                );

                let chips: Vec<AnyView> = [
                    ("all", "All Releases"),
                    ("approved", "Approved Only"),
                    ("rejected", "Rejected Only"),
                ]
                .into_iter()
                .map(|(m, lbl)| {
                    dom::btn_dyn(
                        move || {
                            if filter_mode.get() == m {
                                "chip active"
                            } else {
                                "chip"
                            }
                        },
                        || false,
                        move || lbl.to_string(),
                        move || filter_mode.set(m.to_string()),
                    )
                })
                .collect();

                let body = vec![
                    search_bar,
                    k::div("chip-bar", chips),
                    k::show_if(
                        Box::new(move || loading.get()),
                        Box::new(|| dom::el("skeleton h-140", vec![])),
                    ),
                    k::show_if(
                        Box::new(move || !loading.get()),
                        Box::new(move || {
                            k::dyn_v(Box::new(move || {
                                let rep = report.get();
                                let all_res = results.get();
                                let total_count = all_res.len();
                                let fm = filter_mode.get();
                                let rows: Vec<Value> = all_res
                                    .into_iter()
                                    .filter(|r| {
                                        let has_rejs = !arr_field(r, &["rejections"]).is_empty();
                                        let rejected = has_rejs
                                            || b_field(r, &["rejected"])
                                            || (r.get("approved").and_then(Value::as_bool)
                                                == Some(false));
                                        match fm.as_str() {
                                            "approved" => !rejected,
                                            "rejected" => rejected,
                                            _ => true,
                                        }
                                    })
                                    .collect();

                                let queried_idx: Vec<String> =
                                    arr_field(&rep, &["queried_indexers"])
                                        .iter()
                                        .filter_map(Value::as_str)
                                        .map(ToString::to_string)
                                        .collect();
                                let active_idx = i_field(&rep, &["active_indexer_count"]);
                                let dur_ms = i_field(&rep, &["duration_ms"]);
                                let errs: Vec<String> = arr_field(&rep, &["errors"])
                                    .iter()
                                    .filter_map(|e| {
                                        e.as_str()
                                            .or_else(|| e.get("error").and_then(Value::as_str))
                                            .map(ToString::to_string)
                                    })
                                    .collect();
                                let yt_cands = arr_field(&rep, &["youtube_candidates"]).to_vec();

                                let mut out_kids: Vec<AnyView> = Vec::new();
                                if !rep.is_null() {
                                    let diag_cls = if !errs.is_empty() || active_idx == 0 {
                                        "banner warn"
                                    } else {
                                        "banner info"
                                    };
                                    let mut parts: Vec<String> = Vec::new();
                                    if active_idx == 0 && queried_idx.is_empty() {
                                        parts.push(
                                            "0 active indexers configured (check Settings -> Indexers)."
                                                .to_string(),
                                        );
                                    } else if !queried_idx.is_empty() {
                                        parts.push(crate::api::sbuf!(
                                            "Queried ",
                                            queried_idx.len(),
                                            " indexer(s): ",
                                            queried_idx.join(", ")
                                        ));
                                    } else if active_idx > 0 {
                                        parts.push(crate::api::sbuf!(
                                            active_idx,
                                            " active indexer(s)"
                                        ));
                                    }
                                    if dur_ms > 0 {
                                        parts.push(crate::api::fmt_suf(&dur_ms, "ms"));
                                    }
                                    if !errs.is_empty() {
                                        parts.push(crate::api::fmt_pre(
                                            "Errors: ",
                                            &errs.join(" · "),
                                        ));
                                    }
                                    if !parts.is_empty() {
                                        out_kids.push(dom::div_t(diag_cls, parts.join(" · ")));
                                    }
                                }

                                if rows.is_empty() {
                                    let msg = if total_count > 0 {
                                        crate::api::fmt_wrap(
                                            "No releases match this filter (",
                                            &total_count,
                                            " total returned — switch to All Releases).",
                                        )
                                    } else if !yt_cands.is_empty() {
                                        "No torrent/usenet releases matched — see YouTube Matches below."
                                            .to_string()
                                    } else {
                                        "No releases matched. Try refining the query above or verify indexers in Settings."
                                            .to_string()
                                    };
                                    out_kids.push(k::div_text("empty-state", msg));
                                } else {
                                    let tbl_rows: Vec<Vec<AnyView>> = rows
                                        .into_iter()
                                        .map(|r| {
                                            let cand_ref = r.get("candidate").unwrap_or(&r);
                                            let r_title = {
                                                let t =
                                                    s_field(cand_ref, &["title", "release_title"]);
                                                if t.is_empty() {
                                                    s_field(&r, &["title", "release_title"])
                                                } else {
                                                    t
                                                }
                                            }
                                            .to_string();
                                            let rejs = arr_field(&r, &["rejections"])
                                                .iter()
                                                .filter_map(|x| {
                                                    x.as_str()
                                                        .or_else(|| {
                                                            x.get("reason").and_then(Value::as_str)
                                                        })
                                                        .or_else(|| {
                                                            x.get("message").and_then(Value::as_str)
                                                        })
                                                })
                                                .collect::<Vec<_>>()
                                                .join(", ");
                                            let approved = r
                                                .get("approved")
                                                .and_then(Value::as_bool)
                                                .unwrap_or_else(|| {
                                                    rejs.is_empty() && !b_field(&r, &["rejected"])
                                                });
                                            let qual = s_field(
                                                &r,
                                                &["quality_label", "quality_name", "quality"],
                                            )
                                            .to_string();
                                            let score =
                                                i_field(&r, &["custom_format_score", "score"]);
                                            let idx = {
                                                let i =
                                                    s_field(cand_ref, &["indexer", "indexer_name"]);
                                                if i.is_empty() {
                                                    s_field(&r, &["indexer", "indexer_name"])
                                                } else {
                                                    i
                                                }
                                            }
                                            .to_string();
                                            let sz_raw = i_field(cand_ref, &["size_bytes", "size"]);
                                            let sz = fmt_bytes(sz_raw.max(0) as u64);
                                            let seeders = i_field(cand_ref, &["seeders"]);
                                            let meta_str = if seeders > 0 {
                                                crate::api::sbuf!(idx, " · ", sz, " · S:", seeders)
                                            } else {
                                                crate::api::sbuf!(idx, " · ", sz)
                                            };
                                            let id_g = item_id.get_value();
                                            let cand_payload = cand_ref.clone();
                                            let mut rel_kids =
                                                vec![dom::div_t("sensitive-text fw-600", r_title)];
                                            if !rejs.is_empty() {
                                                rel_kids
                                                    .push(dom::div_t("field-hint fg-danger", rejs));
                                            }
                                            vec![
                                                dom::status_badge(
                                                    if approved { "ok" } else { "danger" },
                                                    if approved { "Approved" } else { "Rejected" }
                                                        .to_string(),
                                                ),
                                                k::div("", rel_kids),
                                                k::span("badge", qual),
                                                k::span("mono", score.to_string()),
                                                k::span("mono", meta_str),
                                                k::btn(
                                                    if approved {
                                                        "btn xs primary"
                                                    } else {
                                                        "btn xs warning"
                                                    },
                                                    if approved { "Grab" } else { "Force Grab" },
                                                    Box::new(move || {
                                                        spawn_req_cb(
                                                            app,
                                                            "POST",
                                                            crate::api::fmt_wrap(
                                                                "/api/v1/library/",
                                                                &(url_encode(&id_g)),
                                                                "/grab",
                                                            ),
                                                            Some(json!({
                                                                "candidate": cand_payload,
                                                                "force": !approved
                                                            })),
                                                            None,
                                                            "Grab failed",
                                                            Box::new(move |_| {
                                                                app.toast(
                                                                    "ok",
                                                                    "Release grabbed & queued",
                                                                );
                                                            }),
                                                        );
                                                    }),
                                                ),
                                            ]
                                        })
                                        .collect();
                                    out_kids.push(k::table_cls(
                                        &[
                                            "Decision",
                                            "Release",
                                            "Quality",
                                            "Score",
                                            "Indexer / Size",
                                            "Action",
                                        ],
                                        tbl_rows,
                                        "fill-scroll-auto",
                                        "",
                                    ));
                                }

                                if !yt_cands.is_empty() {
                                    let yt_rows: Vec<AnyView> = yt_cands
                                        .into_iter()
                                        .map(|yc| {
                                            let vid = s_field(&yc, &["video_id"]).to_string();
                                            let title = s_field(&yc, &["title"]).to_string();
                                            let ch = s_field(&yc, &["channel"]).to_string();
                                            let dur = i_field(&yc, &["duration_secs"]);
                                            let thumb_url =
                                                s_field(&yc, &["thumbnail_url"]).to_string();
                                            let url = s_field(&yc, &["url"]).to_string();
                                            let thumb = if thumb_url.is_empty() {
                                                dom::div_t(
                                                    "poster-fallback thumb-sm-ph",
                                                    "YT".to_string(),
                                                )
                                            } else {
                                                dom::img("thumb-sm", thumb_url, title.clone(), true)
                                            };
                                            let sub = if dur > 0 {
                                                crate::api::sbuf!(ch, " · ", fmt_duration(dur))
                                            } else {
                                                ch
                                            };
                                            let vid_cmp = vid.clone();
                                            let vid_lbl = vid.clone();
                                            let grab_url = if url.is_empty() && !vid.is_empty() {
                                                crate::api::fmt_pre(
                                                    "https://www.youtube.com/watch?v=",
                                                    &vid,
                                                )
                                            } else {
                                                url
                                            };
                                            let grab_btn = dom::btn_dyn(
                                                || "btn xs primary",
                                                move || {
                                                    yt_grab_busy.get().as_deref()
                                                        == Some(vid_cmp.as_str())
                                                },
                                                move || {
                                                    if yt_grab_busy.get().as_deref()
                                                        == Some(vid_lbl.as_str())
                                                    {
                                                        "Grabbing...".to_string()
                                                    } else {
                                                        "Grab via YouTube".to_string()
                                                    }
                                                },
                                                move || {
                                                    let v_id = vid.clone();
                                                    let g_url = grab_url.clone();
                                                    yt_grab_busy.set(Some(v_id.clone()));
                                                    spawn_req_cb(
                                                        app,
                                                        "POST",
                                                        "/api/v1/youtube/grab".to_string(),
                                                        Some(json!({
                                                            "url": g_url,
                                                            "video_id": v_id
                                                        })),
                                                        None,
                                                        "YouTube grab failed",
                                                        Box::new(move |_| {
                                                            let _ = yt_grab_busy.try_set(None);
                                                            app.toast(
                                                                "ok",
                                                                "Queued for YouTube download",
                                                            );
                                                            app.trigger_refresh();
                                                        }),
                                                    );
                                                },
                                            );
                                            k::div(
                                                "subbox row",
                                                vec![
                                                    k::div(
                                                        "flex g-10 ai-start mw-0 f-1",
                                                        vec![
                                                            thumb,
                                                            k::div(
                                                                "mw-0 f-1",
                                                                vec![
                                                                    dom::div_t(
                                                                        "sensitive-text fw-600",
                                                                        title,
                                                                    ),
                                                                    dom::div_t("field-hint", sub),
                                                                ],
                                                            ),
                                                        ],
                                                    ),
                                                    grab_btn,
                                                ],
                                            )
                                        })
                                        .collect();
                                    out_kids.push(k::div(
                                        "card stack",
                                        vec![
                                            k::card_head(
                                                "YouTube Matches".to_string(),
                                                dom::span_t("badge danger", "YouTube".to_string()),
                                            ),
                                            k::div("stack", yt_rows),
                                        ],
                                    ));
                                }

                                k::div("stack", out_kids)
                            }))
                        }),
                    ),
                ];

                modal_shell(
                    "backdrop",
                    "modal-card wide",
                    "",
                    Box::new(move || app.isearch_target.set(None)),
                    vec![
                        k::div(
                            "",
                            vec![
                                h3_el(
                                    "",
                                    crate::api::fmt_pre("Interactive Search — ", &(target.title)),
                                ),
                                k::div_text(
                                    "card-sub",
                                    "Exact quality parsing, indexer diagnostics & YouTube fallback"
                                        .to_string(),
                                ),
                            ],
                        ),
                        k::btn(
                            "btn sm",
                            "Close",
                            Box::new(move || app.isearch_target.set(None)),
                        ),
                    ],
                    body,
                    None,
                )
            }))
        }),
    )
}

fn unified_source_badge(src: &str) -> (&'static str, &'static str) {
    match src {
        "tv" => ("badge info", "TV"),
        "movie" => ("badge ok", "Movie"),
        "youtube" => ("badge danger", "YouTube"),
        "podcast" => ("badge violet", "Podcast"),
        _ => ("badge", "Media"),
    }
}

#[inline(never)]
fn find_add_modal(app: AppState) -> AnyView {
    let query = RwSignal::new(String::new());
    let src_filter = RwSignal::new("all".to_string());
    let results = RwSignal::new(Vec::<Value>::new());
    let src_status = RwSignal::new(Vec::<Value>::new());
    let busy = RwSignal::new(false);
    let ran = RwSignal::new(false);
    let err_msg = RwSignal::new(Option::<String>::None);
    let sel_bucket = RwSignal::new(String::new());
    let monitored = RwSignal::new(true);
    let adding_key = RwSignal::new(Option::<String>::None);
    let added_keys = RwSignal::new(Vec::<String>::new());
    let new_bucket_open = RwSignal::new(false);
    let new_bucket_name = RwSignal::new(String::new());
    let new_bucket_color = RwSignal::new("sky".to_string());
    let new_bucket_busy = RwSignal::new(false);

    let run_unified = move |q_override: Option<String>| {
        let q = q_override
            .unwrap_or_else(|| query.get_untracked())
            .trim()
            .to_string();
        if q.is_empty() {
            err_msg.set(Some(
                "Enter a title, YouTube @handle/URL, or podcast/RSS URL.".to_string(),
            ));
            return;
        }
        let sources = src_filter.get_untracked();
        busy.set(true);
        err_msg.set(None);
        let ep = crate::api::sbuf!(
            "/api/v1/search/unified?q=",
            url_encode(&q),
            "&sources=",
            url_encode(&sources)
        );
        spawn_req_res(
            "GET",
            ep,
            None,
            Box::new(move |res| {
                let _ = busy.try_set(false);
                let _ = ran.try_set(true);
                match res {
                    Ok(v) => {
                        let _ = results.try_set(arr_field(&v, &["results", "items"]).to_vec());
                        let _ = src_status.try_set(arr_field(&v, &["source_status"]).to_vec());
                    }
                    Err(e) => {
                        let _ = err_msg.try_set(Some(e.to_string()));
                        let _ = results.try_set(Vec::new());
                        let _ = src_status.try_set(Vec::new());
                    }
                }
            }),
        );
    };

    Effect::new(move |_| {
        if let Some(init_q) = app.find_add_open.get() {
            app.refresh_buckets();
            let cur_b = app.active_bucket.get_untracked();
            sel_bucket.set(cur_b);
            err_msg.set(None);
            added_keys.set(Vec::new());
            new_bucket_open.set(false);
            let trimmed = init_q.trim().to_string();
            query.set(trimmed.clone());
            if trimmed.is_empty() {
                results.set(Vec::new());
                src_status.set(Vec::new());
                ran.set(false);
            } else {
                run_unified(Some(trimmed));
            }
        }
    });

    k::show_if(
        Box::new(move || app.find_add_open.get().is_some()),
        Box::new(move || {
            let search_bar = k::div(
                "flex wrap g-8",
                vec![
                    dom::enter_input(
                        Box::new(|| "search"),
                        "f-180",
                        "Search TV, movies, YouTube @handle/URL, or podcasts/RSS...",
                        query,
                        Box::new(move || run_unified(None)),
                    ),
                    dom::btn_dyn(
                        || "btn primary",
                        move || busy.get(),
                        move || {
                            if busy.get() {
                                "Searching...".to_string()
                            } else {
                                "Search".to_string()
                            }
                        },
                        move || run_unified(None),
                    ),
                ],
            );

            let src_chips: Vec<AnyView> = [
                ("all", "All"),
                ("tv", "TV"),
                ("movie", "Movies"),
                ("youtube", "YouTube"),
                ("podcast", "Podcasts"),
            ]
            .into_iter()
            .map(|(val, lbl)| {
                dom::btn_dyn(
                    move || {
                        if src_filter.get() == val {
                            "chip active"
                        } else {
                            "chip"
                        }
                    },
                    || false,
                    move || lbl.to_string(),
                    move || {
                        src_filter.set(val.to_string());
                        if !query.get_untracked().trim().is_empty() {
                            run_unified(None);
                        }
                    },
                )
            })
            .collect();

            let bucket_bar = k::div(
                "subbox stack g-8",
                vec![
                    k::div(
                        "flex wrap ai-c g-8",
                        vec![
                            dom::span_t("field-label", "Add to Bucket:".to_string()),
                            dom::select_ex(
                                "",
                                "input-sm",
                                "Target bucket",
                                Box::new(move || sel_bucket.get()),
                                Box::new(move |v| sel_bucket.set(v)),
                                Box::new(move || {
                                    let mut opts = vec![(String::new(), "No Bucket".to_string())];
                                    for b in app.buckets.get() {
                                        let bid = s_field(&b, &["id"]).to_string();
                                        let bname = s_field(&b, &["name"]).to_string();
                                        if !bid.is_empty() {
                                            opts.push((bid, bname));
                                        }
                                    }
                                    opts
                                }),
                            ),
                            dom::btn_dyn(
                                || "btn xs",
                                || false,
                                move || {
                                    if new_bucket_open.get() {
                                        "Cancel".to_string()
                                    } else {
                                        "+ New Bucket".to_string()
                                    }
                                },
                                move || new_bucket_open.update(|o| *o = !*o),
                            ),
                            dom::checkbox_row("check-row", "Monitored", monitored),
                        ],
                    ),
                    k::show_if(
                        Box::new(move || new_bucket_open.get()),
                        Box::new(move || {
                            let create_bucket = move || {
                                let name = new_bucket_name.get_untracked().trim().to_string();
                                if name.is_empty() {
                                    app.toast("warn", "Enter a bucket name");
                                    return;
                                }
                                let color = new_bucket_color.get_untracked();
                                spawn_req_cb(
                                    app,
                                    "POST",
                                    "/api/v1/buckets".to_string(),
                                    Some(json!({ "name": name, "color": color })),
                                    Some(new_bucket_busy),
                                    "Failed to create bucket",
                                    Box::new(move |v| {
                                        let nid = s_field(&v, &["id"]).to_string();
                                        let _ = new_bucket_name.try_set(String::new());
                                        let _ = new_bucket_open.try_set(false);
                                        if !nid.is_empty() {
                                            let _ = sel_bucket.try_set(nid);
                                        }
                                        app.refresh_buckets();
                                        app.toast("ok", "Bucket created");
                                    }),
                                );
                            };
                            k::div(
                                "flex wrap ai-c g-8",
                                vec![
                                    dom::enter_input(
                                        Box::new(|| "text"),
                                        "input-sm f-160",
                                        "Bucket name (e.g. Kids' Shows)",
                                        new_bucket_name,
                                        Box::new(create_bucket),
                                    ),
                                    dom::select_static(
                                        "input-sm",
                                        "Bucket color",
                                        new_bucket_color,
                                        &[
                                            ("sky", "Sky"),
                                            ("emerald", "Emerald"),
                                            ("amber", "Amber"),
                                            ("violet", "Violet"),
                                            ("rose", "Rose"),
                                            ("slate", "Slate"),
                                        ],
                                    ),
                                    dom::btn_dyn(
                                        || "btn xs primary",
                                        move || new_bucket_busy.get(),
                                        || "Create".to_string(),
                                        create_bucket,
                                    ),
                                ],
                            )
                        }),
                    ),
                ],
            );

            let status_strip = k::dyn_v(Box::new(move || {
                let mut kids: Vec<AnyView> = Vec::new();
                if let Some(err) = err_msg.get() {
                    kids.push(dom::div_t("banner danger", err));
                }
                let ss = src_status.get();
                if !ss.is_empty() {
                    let pills: Vec<AnyView> = ss
                        .into_iter()
                        .map(|s| {
                            let src = s_field(&s, &["source"]);
                            let (_, lbl) = unified_source_badge(src);
                            let ok = b_field(&s, &["ok"]);
                            let cnt = i_field(&s, &["count"]);
                            let msg = s_field(&s, &["message"]);
                            if ok {
                                dom::span_t(
                                    if cnt > 0 { "badge ok" } else { "badge" },
                                    crate::api::sbuf!(lbl, ": ", cnt),
                                )
                            } else {
                                let detail = if msg.is_empty() { "unavailable" } else { msg };
                                dom::span_t("badge warn", crate::api::sbuf!(lbl, ": ", detail))
                            }
                        })
                        .collect();
                    kids.push(k::div("flex wrap g-6", pills));
                }
                if busy.get() {
                    kids.push(dom::el("skeleton h-120", vec![]));
                } else if ran.get() && results.get().is_empty() && err_msg.get().is_none() {
                    kids.push(dom::div_t(
                        "empty-state",
                        "No matches found across selected sources. Try another query or paste a YouTube @handle / RSS URL.".to_string(),
                    ));
                }
                k::div("stack g-8", kids)
            }));

            let results_view = k::div(
                "stack scroll-md ofy-auto",
                vec![k::dyn_v(Box::new(move || {
                    let added_now = added_keys.get();
                    let rows: Vec<AnyView> = results
                        .get()
                        .into_iter()
                        .map(|r| {
                            let src = s_field(&r, &["source"]).to_string();
                            let ext_id = s_field(&r, &["external_id"]).to_string();
                            let title = s_field(&r, &["title"]).to_string();
                            let subtitle = s_field(&r, &["subtitle"]).to_string();
                            let yr = i_field(&r, &["year"]);
                            let poster = s_field(&r, &["poster_url"]).to_string();
                            let ov = s_field(&r, &["overview"]).to_string();
                            let feed_url = s_field(&r, &["feed_url"]).to_string();
                            let channel_url = s_field(&r, &["channel_url"]).to_string();
                            let in_lib = b_field(&r, &["already_in_library"]);
                            let existing_id = s_field(&r, &["existing_item_id"]).to_string();
                            let key = crate::api::sbuf!(&src, ":", &ext_id, ":", &title);
                            let was_added = added_now.iter().any(|k| k == &key);
                            let (src_cls, src_lbl) = unified_source_badge(&src);

                            let thumb = if poster.is_empty() {
                                dom::div_t(
                                    "poster-fallback thumb-sm-ph",
                                    title.chars().take(8).collect(),
                                )
                            } else {
                                dom::img("thumb-sm", poster.clone(), title.clone(), true)
                            };
                            let heading = if yr > 0 {
                                crate::api::sbuf!(&title, " (", yr, ")")
                            } else {
                                title.clone()
                            };
                            let mut info_kids = vec![k::div(
                                "flex wrap ai-c g-6",
                                vec![
                                    dom::strong_t(heading),
                                    dom::span_t(src_cls, src_lbl.to_string()),
                                ],
                            )];
                            if !subtitle.is_empty() {
                                info_kids.push(dom::div_t("field-hint", subtitle));
                            }
                            if !ov.is_empty() {
                                info_kids.push(dom::div_t("field-hint clamp-2", ov));
                            }

                            let action = if in_lib && !existing_id.is_empty() {
                                let eid = existing_id.clone();
                                dom::btn_s("badge ok", "In Library".to_string(), move || {
                                    app.find_add_open.set(None);
                                    app.detail_target.set(Some(DetailTarget {
                                        item_id: eid.clone(),
                                        initial_tab: "overview".to_string(),
                                    }));
                                })
                            } else if in_lib || was_added {
                                dom::span_t(
                                    "badge ok",
                                    if was_added { "Added" } else { "In Library" }.to_string(),
                                )
                            } else {
                                let k_cmp = key.clone();
                                let k_lbl = key.clone();
                                let k_set = key.clone();
                                let t_add = title.clone();
                                dom::btn_dyn(
                                    || "btn xs primary",
                                    move || adding_key.get().as_deref() == Some(k_cmp.as_str()),
                                    move || {
                                        if adding_key.get().as_deref() == Some(k_lbl.as_str()) {
                                            "Adding...".to_string()
                                        } else {
                                            "Add".to_string()
                                        }
                                    },
                                    move || {
                                        let b = sel_bucket.get_untracked();
                                        let mut payload = json!({
                                            "source": src,
                                            "title": t_add,
                                            "monitored": monitored.get_untracked(),
                                        });
                                        if let Some(obj) = payload.as_object_mut() {
                                            if !ext_id.is_empty() {
                                                obj.insert("external_id".into(), json!(ext_id));
                                            }
                                            if yr > 0 {
                                                obj.insert("year".into(), json!(yr));
                                            }
                                            if !poster.is_empty() {
                                                obj.insert("poster_url".into(), json!(poster));
                                            }
                                            if !feed_url.is_empty() {
                                                obj.insert("feed_url".into(), json!(feed_url));
                                            }
                                            if !channel_url.is_empty() {
                                                obj.insert(
                                                    "channel_url".into(),
                                                    json!(channel_url),
                                                );
                                            }
                                            if !b.trim().is_empty() {
                                                obj.insert("bucket_id".into(), json!(b));
                                            }
                                        }
                                        let k_done = k_set.clone();
                                        let t_toast = t_add.clone();
                                        adding_key.set(Some(k_set.clone()));
                                        spawn_req_res(
                                            "POST",
                                            "/api/v1/search/add".to_string(),
                                            Some(payload),
                                            Box::new(move |res| {
                                                let _ = adding_key.try_set(None);
                                                match res {
                                                    Ok(_) => {
                                                        let _ = added_keys
                                                            .try_update(|v| v.push(k_done.clone()));
                                                        app.toast(
                                                            "ok",
                                                            crate::api::fmt_pre("Added ", &t_toast),
                                                        );
                                                        app.refresh_buckets();
                                                        app.trigger_refresh();
                                                    }
                                                    Err(e) => {
                                                        app.toast("danger", e.to_string());
                                                    }
                                                }
                                            }),
                                        );
                                    },
                                )
                            };

                            k::div(
                                "subbox row",
                                vec![
                                    k::div(
                                        "flex g-10 ai-start mw-0 f-1",
                                        vec![thumb, k::div("mw-0 f-1", info_kids)],
                                    ),
                                    action,
                                ],
                            )
                        })
                        .collect();
                    rows.into_any()
                }))],
            );

            modal_shell(
                "backdrop",
                "modal-card wide",
                "Find and Add Media",
                Box::new(move || app.find_add_open.set(None)),
                vec![
                    k::div(
                        "",
                        vec![
                            h3_el("", "Find & Add".to_string()),
                            k::div_text(
                                "card-sub",
                                "Search TV, Movies, YouTube channels & Podcasts in one place"
                                    .to_string(),
                            ),
                        ],
                    ),
                    k::btn(
                        "btn sm",
                        "Close",
                        Box::new(move || app.find_add_open.set(None)),
                    ),
                ],
                vec![
                    search_bar,
                    k::div("chip-bar", src_chips),
                    bucket_bar,
                    status_strip,
                    results_view,
                ],
                None,
            )
        }),
    )
}

fn help_assistant_modal(app: AppState) -> AnyView {
    let status = RwSignal::new(Value::Null);
    let note = RwSignal::new(String::new());
    let output = RwSignal::new(String::new());
    let busy = RwSignal::new(false);

    Effect::new(move |_| {
        if app.help_ctx.get().is_some() {
            output.set(String::new());
            spawn_req_res(
                "GET",
                "/api/v1/assistant/status".to_string(),
                None,
                Box::new(move |res| {
                    if let Ok(v) = res {
                        let _ = status.try_set(v);
                    }
                }),
            );
        }
    });

    let run_assistant = move |ep: &'static str, topic: String| {
        busy.set(true);
        let n = note.get_untracked();
        spawn_req_res(
            "POST",
            ep.to_string(),
            Some(json!({ "topic": topic, "note": n })),
            Box::new(move |res| {
                let _ = busy.try_set(false);
                match res {
                    Ok(v) => {
                        let _ = output
                            .try_set(crate::json_lite::to_string_pretty(&v).unwrap_or_default());
                    }
                    Err(e) => {
                        let _ = output.try_set(crate::api::fmt_pre("Error: ", &(e)));
                    }
                }
            }),
        );
    };

    k::show_if(
        Box::new(move || app.help_ctx.get().is_some()),
        Box::new(move || {
            k::dyn_v(Box::new(move || {
                let Some(ctx) = app.help_ctx.get() else {
                    return sk::empty();
                };
                let topic = ctx.topic.clone();
                let summary = ctx.summary.clone();
                let topic_d = topic.clone();
                let topic_r = topic.clone();
                let topic_tv = topic.clone();

                let body = vec![
                    k::div_text("subbox", summary),
                    k::dyn_v(Box::new(move || {
                        let st = status.get();
                        let ready = b_field(&st, &["ready", "active_ready"]);
                        let backend = s_field(&st, &["active_backend", "backend"]);
                        let txt = if st.is_null() {
                            "Checking assistant status...".to_string()
                        } else {
                            crate::api::sbuf!("Sidecar: ", backend, " · ready=", ready)
                        };
                        k::div_text("field-hint", txt)
                    })),
                    sk::input_sig("text", "", "Optional question or diagnostic note...", note),
                    k::div(
                        "flex wrap",
                        vec![
                            k::btn_dis(
                                "btn primary",
                                "Diagnose with AI",
                                Box::new(move || busy.get()),
                                "",
                                Box::new(move || {
                                    run_assistant("/api/v1/assistant/diagnose", topic_d.clone())
                                }),
                            ),
                            k::btn_dis(
                                "btn",
                                "Propose Fix + TV Alert",
                                Box::new(move || busy.get()),
                                "",
                                Box::new(move || {
                                    run_assistant("/api/v1/assistant/repair", topic_r.clone())
                                }),
                            ),
                            k::btn(
                                "btn",
                                "Send TV Alert",
                                Box::new(move || {
                                    spawn_req_res(
                                        "POST",
                                        "/api/v1/tv-alerts".to_string(),
                                        Some(
                                            json!({ "title": topic_tv, "message": note.get_untracked() }),
                                        ),
                                        Box::new(move |_| {
                                            app.toast("ok", "TV Alert sent");
                                        }),
                                    );
                                }),
                            ),
                        ],
                    ),
                    k::dyn_v(Box::new(move || {
                        let out = output.get();
                        if out.is_empty() {
                            sk::empty()
                        } else {
                            sk::pre_code(out)
                        }
                    })),
                ];

                modal_shell(
                    "backdrop",
                    "modal-card narrow",
                    "",
                    Box::new(move || app.help_ctx.set(None)),
                    vec![
                        k::div(
                            "",
                            vec![
                                h3_el("", crate::api::fmt_pre("Help & AI Assistant — ", &(topic))),
                                k::div_text(
                                    "card-sub",
                                    "Contextual diagnostics & remediation".to_string(),
                                ),
                            ],
                        ),
                        k::btn("btn sm", "Close", Box::new(move || app.help_ctx.set(None))),
                    ],
                    body,
                    None,
                )
            }))
        }),
    )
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

fn pr_merge_modal(app: AppState) -> AnyView {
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

    k::dyn_v(Box::new(move || {
        let Some(inc) = app.pr_merge_target.get() else {
            return sk::empty();
        };
        let id = s_field(&inc, &["id"]).to_string();
        let title = s_field(&inc, &["title", "summary", "error"]).to_string();
        let status = s_field(&inc, &["status"]).to_string();
        let branch = {
            let b = incident_str(&inc, "pr_branch");
            if b.is_empty() {
                incident_str(&inc, "branch").to_string()
            } else {
                b.to_string()
            }
        };
        let (pr_url, pr_number, has_pr) = incident_has_pr(&inc);
        let safe_pr_url = safe_http_url(&pr_url);
        let head_sha = incident_str(&inc, "head_sha").to_string();
        let blast_radius = incident_str(&inc, "blast_radius").to_string();
        let ver = inc.get("verification");
        let ver_status = ver
            .map(|v| s_field(v, &["status"]))
            .unwrap_or("")
            .to_string();
        let ver_summary = ver
            .map(|v| s_field(v, &["summary"]))
            .unwrap_or("")
            .to_string();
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
            crate::api::fmt_pre("Status: ", &(status))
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
        let expected_phrase = crate::api::fmt_pre("merge #", &(pr_number));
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

        let mut head_left = vec![h3_el("", modal_title.to_string())];
        if !branch.is_empty() {
            head_left.push(k::div_text("card-sub", branch));
        }

        let mut summary_badges = vec![k::span(status_badge_cls, status_lbl)];
        if !blast_radius.is_empty() {
            summary_badges.push(k::span(
                blast_cls,
                crate::api::fmt_pre("Blast: ", &(blast_radius)),
            ));
        }
        if !ver_status.is_empty() {
            summary_badges.push(k::span(
                "badge mono",
                crate::api::fmt_pre("Verifier: ", &(ver_status)),
            ));
        }
        if let Some(url) = safe_pr_url {
            summary_badges.push(ext_link_btn(url, "Open PR"));
        }

        let mut summary_kids = Vec::new();
        if !title.is_empty() {
            summary_kids.push(k::strong(title));
        }
        summary_kids.push(k::div("flex wrap", summary_badges));
        if !root_cause.is_empty() {
            summary_kids.push(k::div_text(
                "field-hint",
                crate::api::fmt_pre("Root cause: ", &(root_cause)),
            ));
        }
        if !ver_summary.is_empty() {
            summary_kids.push(k::div_text(
                "field-hint",
                crate::api::fmt_pre("Verification: ", &(ver_summary)),
            ));
        }

        let mut body = vec![
            k::div("subbox stack", summary_kids),
            sk::structured(inc, "", true),
        ];
        if let Some(hint) = wait_hint {
            body.push(k::div("banner info", vec![k::span("", hint.to_string())]));
        }
        if can_merge {
            let mut merge_kids = vec![k::check(
                "Confirm verification & blast-radius review before merging",
                ack,
            )];
            if high_blast {
                merge_kids.push(k::div(
                    "field",
                    vec![
                        k::span(
                            "field-label",
                            crate::api::fmt_wrap(
                                "High blast-radius guard — type \"",
                                &(expected_phrase),
                                "\" to confirm",
                            ),
                        ),
                        input_ph_str(expected_phrase, phrase),
                    ],
                ));
            }
            body.push(k::div("stack", merge_kids));
        }

        let foot = (can_retry || can_merge).then(|| {
            let mut btns = Vec::new();
            if can_retry {
                btns.push(k::btn_dis(
                    "btn",
                    "Retry Auto-Repair",
                    Box::new(move || busy.get()),
                    "",
                    Box::new(move || {
                        spawn_req_cb(
                            app,
                            "POST",
                            "/api/v1/assistant/incidents/retry".to_string(),
                            Some(json!({ "id": id_retry })),
                            Some(busy),
                            "Auto-repair failed",
                            Box::new(move |_| {
                                let _ = app.pr_merge_target.try_set(None);
                                app.toast("ok", "Auto-repair queued");
                                app.trigger_refresh();
                            }),
                        );
                    }),
                ));
            }
            if can_merge {
                btns.push(k::btn_dis(
                    "btn primary",
                    "Approve & Merge",
                    Box::new(move || {
                        !ack.get()
                            || busy.get()
                            || (high_blast && phrase.get().trim() != expected_for_btn)
                    }),
                    "",
                    Box::new(move || {
                        let phrase_val = phrase.get_untracked().trim().to_string();
                        let mut body = json!({ "head_sha": sha_merge });
                        if !phrase_val.is_empty() {
                            body["confirm_phrase"] = json!(phrase_val);
                        }
                        spawn_req_cb(
                            app,
                            "POST",
                            crate::api::fmt_wrap(
                                "/api/v1/assistant/incidents/",
                                &(url_encode(&id_merge)),
                                "/merge",
                            ),
                            Some(body),
                            Some(busy),
                            "PR merge failed",
                            Box::new(move |_| {
                                let _ = app.pr_merge_target.try_set(None);
                                app.toast("ok", "PR merged");
                                app.trigger_refresh();
                            }),
                        );
                    }),
                ));
            }
            btns
        });

        modal_shell(
            "backdrop confirm-layer",
            "modal-card narrow",
            "",
            Box::new(move || {
                if !busy.get_untracked() {
                    app.pr_merge_target.set(None);
                }
            }),
            vec![
                k::div("", head_left),
                k::btn(
                    "btn sm",
                    "Close",
                    Box::new(move || app.pr_merge_target.set(None)),
                ),
            ],
            body,
            foot,
        )
    }))
}

fn unified_delete_modal(app: AppState) -> AnyView {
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
                spawn_req_res(
                    "GET",
                    crate::api::fmt_wrap(
                        "/api/v1/library/",
                        &(url_encode(&target.ids[0])),
                        "/delete-preview",
                    ),
                    None,
                    Box::new(move |res| {
                        if let Ok(v) = res {
                            let _ = preview.try_set(v);
                        }
                    }),
                );
            }
        }
    });

    k::show_if(
        Box::new(move || app.delete_target.get().is_some()),
        Box::new(move || {
            k::dyn_v(Box::new(move || {
                let Some(target) = app.delete_target.get() else {
                    return sk::empty();
                };
                let ids = target.ids.clone();
                let label = target.label.clone();
                let cnt = ids.len();

                let body = vec![
                    k::dyn_v(Box::new(move || {
                        let p = preview.get();
                        if p.is_null() {
                            k::div_text(
                                "subbox field-hint",
                                "Catalog removal preserves disk files unless checked below. Hardlinked seeding files are always checked for HnR/nlink safety.".to_string(),
                            )
                        } else {
                            sk::structured(p, "", true)
                        }
                    })),
                    k::check(
                        "Also delete linked media files on disk (respects HnR/hardlink safety)",
                        delete_files,
                    ),
                    k::check("Add to import exclusion list", add_exclusion),
                    k::check("Confirm permanent removal from Monarr library", ack),
                ];

                let foot = vec![
                    k::btn(
                        "btn",
                        "Cancel",
                        Box::new(move || app.delete_target.set(None)),
                    ),
                    k::btn_dis(
                        "btn danger",
                        "Delete Permanently",
                        Box::new(move || !ack.get() || busy.get()),
                        "",
                        Box::new(move || {
                            let df = delete_files.get_untracked();
                            let ex = add_exclusion.get_untracked();
                            let (method, path, body) = if ids.len() == 1 {
                                (
                                    "DELETE",
                                    crate::api::sbuf!(
                                        "/api/v1/library/",
                                        url_encode(&ids[0]),
                                        "?delete_files=",
                                        df,
                                        "&add_exclusion=",
                                        ex
                                    ),
                                    None,
                                )
                            } else {
                                (
                                    "POST",
                                    "/api/v1/library/bulk-delete".to_string(),
                                    Some(
                                        json!({ "ids": ids, "delete_files": df, "add_exclusion": ex }),
                                    ),
                                )
                            };
                            spawn_req_cb(
                                app,
                                method,
                                path,
                                body,
                                Some(busy),
                                "Delete failed",
                                Box::new(move |_| {
                                    let _ = app.delete_target.try_set(None);
                                    let _ = app.detail_target.try_set(None);
                                    app.toast("ok", "Deleted from library");
                                    app.trigger_refresh();
                                }),
                            );
                        }),
                    ),
                ];

                modal_shell(
                    "backdrop confirm-layer",
                    "modal-card narrow",
                    "",
                    Box::new(move || app.delete_target.set(None)),
                    vec![
                        k::div(
                            "",
                            vec![
                                h3_el("", crate::api::fmt_pre("Delete — ", &(label))),
                                k::div_text(
                                    "card-sub",
                                    crate::api::fmt_suf(&(cnt), " catalog item(s) selected"),
                                ),
                            ],
                        ),
                        k::btn(
                            "btn sm",
                            "Close",
                            Box::new(move || app.delete_target.set(None)),
                        ),
                    ],
                    body,
                    Some(foot),
                )
            }))
        }),
    )
}

fn transfer_remove_modal(app: AppState) -> AnyView {
    let delete_policy = RwSignal::new("torrent_only".to_string());
    let ack = RwSignal::new(false);
    let busy = RwSignal::new(false);
    let audit_loading = RwSignal::new(false);
    let audit_matches = RwSignal::new(Vec::<Value>::new());
    let dry_run_preview = RwSignal::new(Value::Null);
    let dry_run_busy = RwSignal::new(false);

    Effect::new(move |_| {
        if let Some(target) = app.transfer_remove_target.get() {
            delete_policy.set("torrent_only".to_string());
            ack.set(false);
            audit_matches.set(Vec::new());
            audit_loading.set(true);
            let hashes = target.hashes.clone();
            spawn_req_cb(
                app,
                "GET",
                "/api/v1/guardian/audit".to_string(),
                None,
                Some(audit_loading),
                "",
                Box::new(move |v| {
                    let entries = arr_field(&v, &["entries", "items", "transfers"]);
                    let matched: Vec<Value> = entries
                        .iter()
                        .filter(|e| {
                            let h = s_field(e, &["info_hash", "hash"]);
                            hashes.iter().any(|t| t.eq_ignore_ascii_case(h))
                        })
                        .cloned()
                        .collect();
                    let _ = audit_matches.try_set(matched);
                }),
            );
        }
    });

    Effect::new(move |_| {
        let pol = delete_policy.get();
        let Some(target) = app.transfer_remove_target.get() else {
            dry_run_preview.set(Value::Null);
            return;
        };
        let hashes = target.hashes;
        if hashes.is_empty() {
            dry_run_preview.set(Value::Null);
            return;
        }
        spawn_req_cb(
            app,
            "POST",
            "/api/v1/transfers/batch".to_string(),
            Some(json!({
                "hashes": hashes,
                "action": { "action": "remove", "delete_policy": pol },
                "dry_run": true
            })),
            Some(dry_run_busy),
            "",
            Box::new(move |v| {
                let _ = dry_run_preview.try_set(v);
            }),
        );
    });

    k::show_if(
        Box::new(move || app.transfer_remove_target.get().is_some()),
        Box::new(move || {
            k::dyn_v(Box::new(move || {
                let Some(target) = app.transfer_remove_target.get() else {
                    return sk::empty();
                };
                let hashes = target.hashes.clone();
                let label = target.label.clone();
                let tracker = target.tracker.clone();
                let is_private = target.is_private;
                let count = hashes.len();

                let safety_ctx = k::dyn_v(Box::new(move || {
                    if audit_loading.get() {
                        return k::div_text(
                            "subbox field-hint",
                            "Checking HnR obligations & hardlink (nlink > 1) safety...".to_string(),
                        );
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

                    let mut kids = Vec::new();
                    if hnr_count > 0 {
                        kids.push(div_role(
                            "banner danger",
                            "alert",
                            vec![
                                sk::status_badge("danger", crate::api::fmt_wrap("HnR Risk (", &(hnr_count), ")")),
                                k::span(
                                    "",
                                    "Active Hit-and-Run obligation detected! Removing before meeting seed time/ratio may incur tracker penalties.".to_string(),
                                ),
                            ],
                        ));
                    }
                    if hardlink_files > 0 || hl_torrents > 0 {
                        kids.push(div_role(
                            "banner warn",
                            "status",
                            vec![
                                sk::status_badge(
                                    "warn",
                                    crate::api::fmt_wrap("Hardlinks nlink > 1 (", &(hardlink_files), " files)"),
                                ),
                                k::span(
                                    "",
                                    "Shared library / cross-seed hardlinks detected. safe_hardlink preserves shared inodes (nlink > 1); torrent_only leaves all disk files untouched.".to_string(),
                                ),
                            ],
                        ));
                    }
                    if !rows.is_empty() {
                        let mut verdict_kids = vec![k::div_text(
                            "field-label",
                            "Guardian Safety Verdict".to_string(),
                        )];
                        for r in rows.into_iter().take(6) {
                            let nm = s_field(&r, &["name"]).to_string();
                            let cls = s_field(&r, &["classification"]).to_string();
                            let reason = s_field(&r, &["reason"]).to_string();
                            let hl = i_field(&r, &["shared_hardlinks"]).max(0);
                            let tone = if cls.contains("hn_r") {
                                "danger"
                            } else if cls.contains("hardlink") || hl > 0 {
                                "warn"
                            } else if cls.contains("eligible") {
                                "ok"
                            } else {
                                "info"
                            };
                            verdict_kids.push(dom::el(
                                "row fs-12",
                                vec![
                                    dom::div_t("sensitive-text trunc f-1", nm),
                                    dom::status_badge(
                                        tone,
                                        crate::api::sbuf!(cls, " · nlink>1: ", hl),
                                    ),
                                ],
                            ));
                            if !reason.is_empty() {
                                verdict_kids.push(k::div_text("field-hint sensitive-text", reason));
                            }
                        }
                        kids.push(dom::el("subbox stack g-4", verdict_kids));
                    }
                    if hnr_count == 0 && hardlink_files == 0 && hl_torrents == 0 {
                        kids.push(k::div_text(
                            "subbox field-hint",
                            "No active HnR lock or shared hardlink (nlink > 1) conflicts reported. Default policy keeps all files on disk.".to_string(),
                        ));
                    }
                    let dr = dry_run_preview.get();
                    if dry_run_busy.get() {
                        kids.push(k::div_text(
                            "field-hint",
                            "Computing dry-run file impact preview...".to_string(),
                        ));
                    } else if !dr.is_null() {
                        let preserved = i_field(
                            &dr,
                            &["hardlinks_preserved", "preserved_files", "shared_hardlinks"],
                        )
                        .max(0);
                        let unshared = i_field(
                            &dr,
                            &[
                                "unshared_files_to_delete",
                                "unshared_files",
                                "files_to_delete",
                            ],
                        )
                        .max(0);
                        let note = s_field(&dr, &["summary", "message"]).to_string();
                        let summary_line = if !note.is_empty() {
                            note
                        } else {
                            crate::api::sbuf!(
                                "Dry-run preview: ",
                                unshared,
                                " unshared file(s) will be removed · ",
                                preserved,
                                " shared hardlink(s) preserved"
                            )
                        };
                        kids.push(div_role(
                            "banner info",
                            "status",
                            vec![k::span("mono fs-12", summary_line)],
                        ));
                    }
                    dom::el("stack g-8", kids)
                }));

                let policy_box = dom::el(
                    "subbox stack g-8",
                    vec![
                        k::div_text("field-label", "Delete Policy".to_string()),
                        radio_row(
                            "transfer_remove_policy",
                            "torrent_only",
                            delete_policy,
                            vec![
                                k::strong("Remove torrent only — keep disk files".to_string()),
                                dom::text(" (torrent_only · default)"),
                            ],
                        ),
                        radio_row(
                            "transfer_remove_policy",
                            "safe_hardlink",
                            delete_policy,
                            vec![
                                k::strong("Remove torrent + unshared files".to_string()),
                                dom::text(" (safe_hardlink — preserves nlink > 1 inodes)"),
                            ],
                        ),
                    ],
                );

                let phase2 = check_dyn(
                    ack,
                    Box::new(move || {
                        crate::api::sbuf!(
                            "Phase-2 Confirm: remove ",
                            count,
                            " transfer(s) using policy '",
                            delete_policy.get(),
                            "'"
                        )
                    }),
                );

                let foot = vec![
                    k::btn(
                        "btn",
                        "Cancel",
                        Box::new(move || app.transfer_remove_target.set(None)),
                    ),
                    k::btn_dis(
                        "btn danger",
                        "Remove Transfer",
                        Box::new(move || !ack.get() || busy.get() || audit_loading.get()),
                        "",
                        Box::new(move || {
                            let list = hashes.clone();
                            let cnt = list.len();
                            let pol = delete_policy.get_untracked();
                            let pol_msg = pol.clone();
                            spawn_req_cb(
                                app,
                                "POST",
                                "/api/v1/transfers/batch".to_string(),
                                Some(json!({
                                    "hashes": list,
                                    "action": { "action": "remove", "delete_policy": pol },
                                    "dry_run": false
                                })),
                                Some(busy),
                                "Remove failed",
                                Box::new(move |_| {
                                    app.transfer_remove_target.set(None);
                                    app.escape_tick.update(|n| *n += 1);
                                    app.toast(
                                        "ok",
                                        crate::api::sbuf!(
                                            "Removed ",
                                            cnt,
                                            " transfer(s) (",
                                            pol_msg,
                                            ")"
                                        ),
                                    );
                                    app.trigger_refresh();
                                }),
                            );
                        }),
                    ),
                ];

                modal_shell(
                    "backdrop confirm-layer",
                    "modal-card narrow",
                    "Remove Transfer Confirmation",
                    Box::new(move || app.transfer_remove_target.set(None)),
                    vec![
                        dom::el(
                            "mw-0",
                            vec![
                                h3_el(
                                    "sensitive-text trunc",
                                    crate::api::fmt_pre("Remove Transfer — ", &(label)),
                                ),
                                k::div_text(
                                    "card-sub sensitive-text",
                                    crate::api::sbuf!(
                                        count,
                                        " transfer(s) · ",
                                        tracker,
                                        if is_private {
                                            " · Private Tracker"
                                        } else {
                                            ""
                                        }
                                    ),
                                ),
                            ],
                        ),
                        k::btn(
                            "btn sm",
                            "Close",
                            Box::new(move || app.transfer_remove_target.set(None)),
                        ),
                    ],
                    vec![safety_ctx, policy_box, phase2],
                    Some(foot),
                )
            }))
        }),
    )
}
