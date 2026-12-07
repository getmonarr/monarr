use crate::api::{
    api_delete, api_get, api_patch, api_post, api_post_form, arr_field, b_field, fmt_bytes,
    i_field, item_fanart_url, item_poster_url, s_field, spawn_mutation, url_encode,
};
use crate::components::icons::IconKind;
use crate::components::overlays::safe_http_url;
use crate::state::{AppState, ISearchTarget};
use crate::views::schedule::kit as sk;
use leptos::prelude::*;
use serde_json::{json, Value};
use ui_kit as k;
use wasm_bindgen_futures::spawn_local;

#[component]
pub fn GlobalModals() -> impl IntoView {
    let app = expect_context::<AppState>();
    vec![
        detail_drawer(app),
        interactive_search_modal(app),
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

fn h2_el(style: &'static str, kids: Vec<AnyView>) -> AnyView {
    view! { <h2 style=style>{kids}</h2> }.into_any()
}

fn h3_el(cls: &'static str, text: String) -> AnyView {
    view! { <h3 class=cls>{text}</h3> }.into_any()
}

fn img_el(cls: &'static str, src: String, alt: String) -> AnyView {
    view! { <img class=cls src=src alt=alt /> }.into_any()
}

fn bg_div(cls: &'static str, style: String) -> AnyView {
    view! { <div class=cls style=style></div> }.into_any()
}

fn div_role(cls: &'static str, role: &'static str, kids: Vec<AnyView>) -> AnyView {
    view! { <div class=cls role=role>{kids}</div> }.into_any()
}

fn ext_link_btn(href: String, label: &'static str) -> AnyView {
    view! {
        <a class="btn xs" href=href target="_blank" rel="noopener noreferrer">{label}</a>
    }
    .into_any()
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
                        sk::el_s(
                            "",
                            "min-width:0;",
                            vec![
                                h2_el(
                                    "font-size:17px;",
                                    vec![sk::sensitive(display_title.clone())],
                                ),
                                k::div_text("card-sub", format!("{kind} · {year}")),
                            ],
                        ),
                        k::div(
                            "flex wrap",
                            vec![
                                sk::btn_icon(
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
                                sk::btn_icon(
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
                    sk::btn_dyn(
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
                                let id = id_art.clone();
                                spawn_local(async move {
                                    if let Ok(v) = api_get(&format!(
                                        "/api/v1/library/{}/artwork/candidates",
                                        url_encode(&id)
                                    ))
                                    .await
                                    {
                                        art_candidates.set(v);
                                    }
                                });
                            } else if t == "files" && rename_out.get_untracked().is_null() {
                                let id = id_ren.clone();
                                spawn_local(async move {
                                    if let Ok(v) = api_get(&format!(
                                        "/api/v1/library/{}/rename-preview",
                                        url_encode(&id)
                                    ))
                                    .await
                                    {
                                        rename_out.set(v);
                                    }
                                });
                            }
                        },
                    )
                })
                .collect();

                tab_btns.push(k::show_if(
                    Box::new(move || app.is_module_compiled("media-subtitles")),
                    Box::new(move || {
                        sk::btn_dyn(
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

                let subnav = sk::el_s(
                    "subnav-bar",
                    "padding:8px 20px;",
                    vec![k::div("subnav-tabs", tab_btns)],
                );

                let mut hero_kids = Vec::new();
                if !fanart.is_empty() || !poster.is_empty() {
                    let bg = if !fanart.is_empty() {
                        fanart
                    } else {
                        poster.clone()
                    };
                    hero_kids.push(bg_div(
                        "detail-hero-bg",
                        format!("background-image:url('{bg}');"),
                    ));
                }
                if !poster.is_empty() {
                    hero_kids.push(img_el("detail-hero-poster", poster, display_title));
                }
                let mut hero_body_kids = vec![k::div(
                    "flex wrap",
                    vec![
                        sk::status_badge(
                            if monitored { "ok" } else { "info" },
                            if monitored {
                                "Monitored"
                            } else {
                                "Unmonitored"
                            }
                            .to_string(),
                        ),
                        sk::status_badge(
                            if hnr_locked { "warn" } else { "ok" },
                            if hnr_locked {
                                "HnR Protected"
                            } else {
                                "No HnR Lock"
                            }
                            .to_string(),
                        ),
                        sk::status_badge(
                            if max_nlink > 1 { "accent" } else { "info" },
                            format!("Max nlink: {max_nlink}"),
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
                            format!("{} IDs", ext_ids.len()),
                        ),
                        prov_step(
                            if nodes.is_empty() {
                                "prov-step"
                            } else {
                                "prov-step done"
                            },
                            "2. Nodes",
                            format!("{} items", nodes.len()),
                        ),
                        prov_step(
                            if bindings.is_empty() {
                                "prov-step"
                            } else {
                                "prov-step active"
                            },
                            "3. Transfers",
                            format!("{} bound", bindings.len()),
                        ),
                        prov_step(
                            if files.is_empty() {
                                "prov-step"
                            } else {
                                "prov-step done"
                            },
                            "4. Hardlinks",
                            format!("{} files", files.len()),
                        ),
                        prov_step(
                            if grabs.is_empty() {
                                "prov-step"
                            } else {
                                "prov-step done"
                            },
                            "5. Grab Log",
                            format!("{} grabs", grabs.len()),
                        ),
                    ],
                ));
                hero_kids.push(k::div("detail-hero-body", hero_body_kids));

                let nodes_sv = StoredValue::new(nodes);
                let item_id_sv = StoredValue::new(item_id);
                let bindings_sv = StoredValue::new(bindings);
                let grabs_sv = StoredValue::new(grabs);
                let files_sv = StoredValue::new(files);

                let tab_overview = k::show_if(
                    Box::new(move || active_tab.get() == "overview"),
                    Box::new(move || {
                        let ns = nodes_sv.get_value();
                        let total = ns.len();
                        let iid = item_id_sv.get_value();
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
                                    let label_disp = if label.is_empty() {
                                        format!(
                                            "S{:02}E{:02}",
                                            i_field(n, &["season"]),
                                            i_field(n, &["episode", "number"])
                                        )
                                    } else {
                                        label
                                    };
                                    let date =
                                        s_field(n, &["air_date", "release_date"]).to_string();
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
                                        format!("Showing first 120 of {total} nodes"),
                                    ),
                                    k::span("badge", format!("{total} total")),
                                ],
                            )
                        } else {
                            k::span("badge", format!("{total} total"))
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
                                                                let id_p = id_pin.clone();
                                                                let url_p = u_pin.clone();
                                                                spawn_local(async move {
                                                                    match api_post(
                                                                        &format!(
                                                                            "/api/v1/library/{}/artwork/pin",
                                                                            url_encode(&id_p)
                                                                        ),
                                                                        json!({ "kind": "poster", "url": url_p }),
                                                                    )
                                                                    .await
                                                                    {
                                                                        Ok(_) => {
                                                                            app.toast(
                                                                                "ok",
                                                                                "Poster pinned",
                                                                            );
                                                                            app.trigger_refresh();
                                                                        }
                                                                        Err(e) => app.toast(
                                                                            "danger",
                                                                            e.to_string(),
                                                                        ),
                                                                    }
                                                                });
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
                                k::span("badge mono", format!("{prov_name}: {val}"))
                            })
                            .collect();
                        k::div(
                            "card",
                            vec![
                                k::div_text(
                                    "card-title",
                                    "Edit Monitoring & Quality Profile".to_string(),
                                ),
                                k::check(
                                    "Monitored for automated acquisition & upgrades",
                                    mon_edit,
                                ),
                                k::input("Quality Profile", "text", "", prof_edit),
                                k::div(
                                    "flex",
                                    vec![k::btn(
                                        "btn primary",
                                        "Save Changes",
                                        Box::new(move || {
                                            let id_s = id_for_save.get_value();
                                            let mon = mon_edit.get_untracked();
                                            let qp = prof_edit.get_untracked();
                                            spawn_local(async move {
                                                match api_patch(
                                                    &format!("/api/v1/tv/{}", url_encode(&id_s)),
                                                    json!({ "monitored": mon, "quality_profile": qp }),
                                                )
                                                .await
                                                {
                                                    Ok(_) => {
                                                        app.toast("ok", "Item updated");
                                                        app.trigger_refresh();
                                                    }
                                                    Err(e) => app.toast("danger", e.to_string()),
                                                }
                                            });
                                        }),
                                    )],
                                ),
                                k::div(
                                    "subbox",
                                    vec![
                                        sk::div_ts(
                                            "field-label",
                                            "margin-bottom:6px;",
                                            "External IDs".to_string(),
                                        ),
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
                            Box::new(|| sk::el_s("skeleton", "height:120px;", vec![])),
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
        table_cls(headers, rows, "", max_h)
    }

    pub fn table_cls(
        headers: &'static [&'static str],
        rows: Vec<Vec<AnyView>>,
        extra_cls: &'static str,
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
        let cls = if extra_cls.is_empty() {
            "table-wrap".to_string()
        } else {
            format!("table-wrap {extra_cls}")
        };
        view! {
            <div class=cls style=max_h>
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
                "max-height:var(--scroll-sm);",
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
                    return sk::empty();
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

fn interactive_search_modal(app: AppState) -> AnyView {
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

    k::show_if(
        Box::new(move || app.isearch_target.get().is_some()),
        Box::new(move || {
            k::dyn_v(Box::new(move || {
                let Some(target) = app.isearch_target.get() else {
                    return sk::empty();
                };
                let item_id = StoredValue::new(target.item_id.clone());
                let chips: Vec<AnyView> = [
                    ("all", "All Releases"),
                    ("approved", "Approved Only"),
                    ("rejected", "Rejected Only"),
                ]
                .into_iter()
                .map(|(m, lbl)| {
                    sk::btn_dyn(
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
                    k::div("chip-bar", chips),
                    k::show_if(
                        Box::new(move || loading.get()),
                        Box::new(|| sk::el_s("skeleton", "height:140px;", vec![])),
                    ),
                    k::show_if(
                        Box::new(move || !loading.get()),
                        Box::new(move || {
                            k::dyn_v(Box::new(move || {
                                let fm = filter_mode.get();
                                let rows: Vec<Value> = results
                                    .get()
                                    .into_iter()
                                    .filter(|r| {
                                        let rejected = !arr_field(r, &["rejections"]).is_empty()
                                            || b_field(r, &["rejected"]);
                                        match fm.as_str() {
                                            "approved" => !rejected,
                                            "rejected" => rejected,
                                            _ => true,
                                        }
                                    })
                                    .collect();
                                if rows.is_empty() {
                                    return k::div_text(
                                        "empty-state",
                                        "No releases matched.".to_string(),
                                    );
                                }
                                let tbl_rows: Vec<Vec<AnyView>> = rows
                                    .into_iter()
                                    .map(|r| {
                                        let r_title =
                                            s_field(&r, &["title", "release_title"]).to_string();
                                        let rejs = arr_field(&r, &["rejections"])
                                            .iter()
                                            .filter_map(|x| x.as_str())
                                            .collect::<Vec<_>>()
                                            .join(", ");
                                        let approved =
                                            rejs.is_empty() && !b_field(&r, &["rejected"]);
                                        let qual =
                                            s_field(&r, &["quality_name", "quality"]).to_string();
                                        let score = i_field(&r, &["custom_format_score", "score"]);
                                        let idx =
                                            s_field(&r, &["indexer", "indexer_name"]).to_string();
                                        let sz = fmt_bytes(
                                            i_field(&r, &["size_bytes", "size"]).max(0) as u64,
                                        );
                                        let id_g = item_id.get_value();
                                        let cand = r;
                                        let mut rel_kids = vec![sk::div_ts(
                                            "sensitive-text",
                                            "font-weight:600;",
                                            r_title,
                                        )];
                                        if !rejs.is_empty() {
                                            rel_kids.push(sk::div_ts(
                                                "field-hint",
                                                "color:var(--danger-fg);",
                                                rejs,
                                            ));
                                        }
                                        vec![
                                            sk::status_badge(
                                                if approved { "ok" } else { "danger" },
                                                if approved { "Approved" } else { "Rejected" }
                                                    .to_string(),
                                            ),
                                            k::div("", rel_kids),
                                            k::span("badge", qual),
                                            k::span("mono", score.to_string()),
                                            k::span("mono", format!("{idx} · {sz}")),
                                            k::btn(
                                                if approved {
                                                    "btn xs primary"
                                                } else {
                                                    "btn xs warning"
                                                },
                                                if approved { "Grab" } else { "Force Grab" },
                                                Box::new(move || {
                                                    let id_p = id_g.clone();
                                                    let c = cand.clone();
                                                    spawn_local(async move {
                                                        match api_post(
                                                            &format!(
                                                                "/api/v1/library/{}/grab",
                                                                url_encode(&id_p)
                                                            ),
                                                            json!({ "candidate": c, "force": !approved }),
                                                        )
                                                        .await
                                                        {
                                                            Ok(_) => app.toast(
                                                                "ok",
                                                                "Release grabbed & queued",
                                                            ),
                                                            Err(e) => app.toast(
                                                                "danger",
                                                                format!("Grab failed: {e}"),
                                                            ),
                                                        }
                                                    });
                                                }),
                                            ),
                                        ]
                                    })
                                    .collect();
                                k::table_cls(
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
                                )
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
                                h3_el("", format!("Interactive Search — {}", target.title)),
                                k::div_text(
                                    "card-sub",
                                    "Exact quality parsing, custom-format scoring & rejection reasons".to_string(),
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

fn help_assistant_modal(app: AppState) -> AnyView {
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

    let run_assistant = move |ep: &'static str, topic: String| {
        busy.set(true);
        let n = note.get_untracked();
        spawn_local(async move {
            let res = api_post(ep, json!({ "topic": topic, "note": n })).await;
            busy.set(false);
            match res {
                Ok(v) => output.set(serde_json::to_string_pretty(&v).unwrap_or_default()),
                Err(e) => output.set(format!("Error: {e}")),
            }
        });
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
                            format!("Sidecar: {backend} · ready={ready}")
                        };
                        k::div_text("field-hint", txt)
                    })),
                    sk::input_sig(
                        "text",
                        "",
                        "",
                        "Optional question or diagnostic note...",
                        note,
                    ),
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
                                    let t = topic_tv.clone();
                                    let n = note.get_untracked();
                                    spawn_local(async move {
                                        let _ = api_post(
                                            "/api/v1/tv-alerts",
                                            json!({ "title": t, "message": n }),
                                        )
                                        .await;
                                        app.toast("ok", "TV Alert sent");
                                    });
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
                                h3_el("", format!("Help & AI Assistant — {topic}")),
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

        let mut head_left = vec![h3_el("", modal_title.to_string())];
        if !branch.is_empty() {
            head_left.push(k::div_text("card-sub", branch));
        }

        let mut summary_badges = vec![k::span(status_badge_cls, status_lbl)];
        if !blast_radius.is_empty() {
            summary_badges.push(k::span(blast_cls, format!("Blast: {blast_radius}")));
        }
        if !ver_status.is_empty() {
            summary_badges.push(k::span("badge mono", format!("Verifier: {ver_status}")));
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
                format!("Root cause: {root_cause}"),
            ));
        }
        if !ver_summary.is_empty() {
            summary_kids.push(k::div_text(
                "field-hint",
                format!("Verification: {ver_summary}"),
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
                            format!(
                                "High blast-radius guard — type \"{expected_phrase}\" to confirm"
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
                        busy.set(true);
                        let id_p = id_retry.clone();
                        spawn_local(async move {
                            let res = api_post(
                                "/api/v1/assistant/incidents/retry",
                                json!({ "id": id_p }),
                            )
                            .await;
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
                        busy.set(true);
                        let id_p = id_merge.clone();
                        let sha_p = sha_merge.clone();
                        let phrase_val = phrase.get_untracked().trim().to_string();
                        spawn_local(async move {
                            let mut body = json!({ "head_sha": sha_p });
                            if !phrase_val.is_empty() {
                                body["confirm_phrase"] = json!(phrase_val);
                            }
                            let res = api_post(
                                &format!("/api/v1/assistant/incidents/{}/merge", url_encode(&id_p)),
                                body,
                            )
                            .await;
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
                            busy.set(true);
                            let ids_c = ids.clone();
                            let df = delete_files.get_untracked();
                            let ex = add_exclusion.get_untracked();
                            spawn_local(async move {
                                let res = if ids_c.len() == 1 {
                                    api_delete(&format!(
                                        "/api/v1/library/{}?delete_files={df}&add_exclusion={ex}",
                                        url_encode(&ids_c[0])
                                    ))
                                    .await
                                } else {
                                    api_post(
                                        "/api/v1/library/bulk-delete",
                                        json!({ "ids": ids_c, "delete_files": df, "add_exclusion": ex }),
                                    )
                                    .await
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
                                h3_el("", format!("Delete — {label}")),
                                k::div_text("card-sub", format!("{cnt} catalog item(s) selected")),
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
                                sk::status_badge("danger", format!("HnR Risk ({hnr_count})")),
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
                                    format!("Hardlinks nlink > 1 ({hardlink_files} files)"),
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
                            verdict_kids.push(sk::el_s(
                                "row",
                                "font-size:12px;",
                                vec![
                                    sk::div_ts("sensitive-text trunc", "flex:1;", nm),
                                    sk::status_badge(tone, format!("{cls} · nlink>1: {hl}")),
                                ],
                            ));
                            if !reason.is_empty() {
                                verdict_kids.push(k::div_text("field-hint sensitive-text", reason));
                            }
                        }
                        kids.push(sk::el_s("subbox stack", "gap:4px;", verdict_kids));
                    }
                    if hnr_count == 0 && hardlink_files == 0 && hl_torrents == 0 {
                        kids.push(k::div_text(
                            "subbox field-hint",
                            "No active HnR lock or shared hardlink (nlink > 1) conflicts reported. Default policy keeps all files on disk.".to_string(),
                        ));
                    }
                    sk::el_s("stack", "gap:8px;", kids)
                }));

                let policy_box = sk::el_s(
                    "subbox stack",
                    "gap:8px;",
                    vec![
                        k::div_text("field-label", "Delete Policy".to_string()),
                        radio_row(
                            "transfer_remove_policy",
                            "torrent_only",
                            delete_policy,
                            vec![
                                k::strong("Remove torrent only — keep disk files".to_string()),
                                sk::text(" (torrent_only · default)"),
                            ],
                        ),
                        radio_row(
                            "transfer_remove_policy",
                            "safe_hardlink",
                            delete_policy,
                            vec![
                                k::strong("Remove torrent + unshared files".to_string()),
                                sk::text(" (safe_hardlink — preserves nlink > 1 inodes)"),
                            ],
                        ),
                    ],
                );

                let phase2 = check_dyn(
                    ack,
                    Box::new(move || {
                        format!(
                            "Phase-2 Confirm: remove {count} transfer(s) using policy '{}'",
                            delete_policy.get()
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
                                    )
                                    .await
                                    {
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
                                    app.toast(
                                        "danger",
                                        format!("Removed {ok}/{}; error: {err}", list.len()),
                                    );
                                } else {
                                    app.transfer_remove_target.set(None);
                                    app.escape_tick.update(|n| *n += 1);
                                    app.toast("ok", format!("Removed {ok} transfer(s) ({pol})"));
                                }
                                app.trigger_refresh();
                            });
                        }),
                    ),
                ];

                modal_shell(
                    "backdrop confirm-layer",
                    "modal-card narrow",
                    "Remove Transfer Confirmation",
                    Box::new(move || app.transfer_remove_target.set(None)),
                    vec![
                        sk::el_s(
                            "",
                            "min-width:0;",
                            vec![
                                h3_el("sensitive-text trunc", format!("Remove Transfer — {label}")),
                                k::div_text(
                                    "card-sub sensitive-text",
                                    format!(
                                        "{count} transfer(s) · {tracker}{}",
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
