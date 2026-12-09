use crate::api::{
    api_get, arr_field, b_field, f_field, fmt_fixed1, fmt_speed, format_event_summary, get_stored,
    i_field, s_field, schedule_date_str, schedule_detail_str, set_stored, url_encode,
};
use crate::components::dom::*;
use crate::components::icons::IconKind;
use crate::components::modals::{incident_has_pr, is_reviewable_pr};
use crate::json_lite::{json, Value};
use crate::state::{AppState, LibraryTab, OpsTab, PipelineTab, Route, SettingsTab};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

#[inline(never)]
pub fn overview_view() -> AnyView {
    let app = expect_context::<AppState>();
    let readiness = RwSignal::new(Value::Null);
    let transition_status = RwSignal::new(Value::Null);
    let tx_banner_dismissed =
        RwSignal::new(get_stored("monarr_tx_banner_dismissed").as_deref() == Some("true"));
    let plex_sessions = RwSignal::new(Vec::<Value>::new());
    let upcoming = RwSignal::new(Vec::<Value>::new());
    let incidents = RwSignal::new(Vec::<Value>::new());
    let lib_counts = RwSignal::new((0usize, 0usize, 0usize)); // (total, tv, movies)
    let xfer_stats = RwSignal::new((0usize, 0usize, 0u64, 0u64)); // (total, active, dl_bps, ul_bps)
    let guardian_stats = RwSignal::new((0i64, 0i64, 0i64, 0i64, 0i64)); // (prot_total, hnr, bonus, tag, eligible_prune)
    let indexer_stats = RwSignal::new((0usize, 0usize)); // (healthy_enabled, total)
    let scorer_in = RwSignal::new(String::new());
    let scorer_out = RwSignal::new(Value::Null);
    let ev_filter = RwSignal::new("all".to_string());
    let ev_paused = RwSignal::new(false);

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/system/cutover-readiness").await {
                readiness.set(v);
            }
            if let Ok(v) = api_get("/api/v1/transition/status").await {
                let _ = transition_status.try_set(v);
            }
            if let Ok(v) = api_get("/api/v1/calendar").await {
                let mut items = arr_field(&v, &["events", "items"]).to_vec();
                items.sort_by_key(schedule_date_str);
                let today = js_sys::Date::new_0()
                    .to_iso_string()
                    .as_string()
                    .unwrap_or_default()
                    .chars()
                    .take(10)
                    .collect::<String>();
                let future: Vec<Value> = items
                    .iter()
                    .filter(|it| {
                        let d = schedule_date_str(it);
                        !d.is_empty() && (today.is_empty() || d >= today)
                    })
                    .take(8)
                    .cloned()
                    .collect();
                if !future.is_empty() {
                    upcoming.set(future);
                } else {
                    upcoming.set(items.into_iter().rev().take(8).collect());
                }
            }
            if let Ok(v) = api_get("/api/v1/assistant/incidents").await {
                incidents.set(arr_field(&v, &["incidents", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/library").await {
                let items = arr_field(&v, &["items", "series", "movies"]);
                let total = items.len();
                let tv = items
                    .iter()
                    .filter(|x| matches!(s_field(x, &["kind", "media_kind"]), "tv" | "series"))
                    .count();
                let mv = items
                    .iter()
                    .filter(|x| matches!(s_field(x, &["kind", "media_kind"]), "movie" | "movies"))
                    .count();
                lib_counts.set((total, tv, mv));
            }
            if let Ok(v) = api_get("/api/v1/transfers").await {
                let items = arr_field(&v, &["transfers", "items"]);
                let total = items.len();
                let mut active = 0usize;
                let mut dl = 0u64;
                let mut ul = 0u64;
                for t in items {
                    let t_dl = i_field(t, &["download_rate_bps", "dl_speed_bps", "download_rate"])
                        .max(0) as u64;
                    let t_ul = i_field(t, &["upload_rate_bps", "ul_speed_bps", "upload_rate"])
                        .max(0) as u64;
                    dl = dl.saturating_add(t_dl);
                    ul = ul.saturating_add(t_ul);
                    if t_dl > 0 || t_ul > 0 || s_field(t, &["state"]) == "downloading" {
                        active += 1;
                    }
                }
                app.dl_rate_bps.set(dl);
                app.ul_rate_bps.set(ul);
                xfer_stats.set((total, active, dl, ul));
            }
            if let Ok(v) = api_get("/api/v1/guardian/audit").await {
                let hnr = i_field(&v, &["protected_hnr_count"]);
                let bonus = i_field(&v, &["protected_bonus_count"]);
                let tag = i_field(&v, &["protected_tag_count"]);
                let hl = i_field(&v, &["protected_hardlink_count"]);
                let prune = i_field(&v, &["eligible_prune_count"]);
                guardian_stats.set((hnr + bonus + tag + hl, hnr, bonus, tag, prune));
            }
            if let Ok(v) = api_get("/api/v1/indexers").await {
                let items = arr_field(&v, &["indexers", "items"]);
                let total = items.len();
                let ok = items
                    .iter()
                    .filter(|idx| {
                        b_field(idx, &["enabled"])
                            && idx.get("circuit_open_until").is_none_or(Value::is_null)
                    })
                    .count();
                indexer_stats.set((ok, total));
            }
        });
    });

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        if !app.module_active("plex") {
            plex_sessions.set(Vec::new());
            return;
        }
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/plex/sessions").await {
                let _ = plex_sessions.try_set(arr_field(&v, &["sessions", "items"]).to_vec());
            }
        });
    });

    let run_scorer = move || {
        let raw = scorer_in.get_untracked().trim().to_string();
        if raw.is_empty() {
            return;
        }
        spawn_local(async move {
            match api_get(&crate::api::fmt_pre(
                "/api/v1/scoring/explain?title=",
                &(url_encode(&raw)),
            ))
            .await
            {
                Ok(v) => scorer_out.set(v),
                Err(e) => app.toast("danger", crate::api::fmt_pre("Scorer error: ", &(e))),
            }
        });
    };

    let banners = dyn_v(move || {
        let st = app.status.get();
        let read_only = b_field(
            &st,
            &[
                "runtime_mutations_locked",
                "mutations_locked",
                "shadow_read_only",
                "read_only",
            ],
        );
        let (_, _, _, _, pending_prunes) = guardian_stats.get();
        let pending_prunes = pending_prunes.max(i_field(
            &st,
            &["pending_prune_proposals", "guardian_pending"],
        ));
        let tx = transition_status.get();
        let tx_phase = s_field(&tx, &["phase"]).to_string();
        let tx_first_boot = b_field(&tx, &["first_boot_recommended"]);
        let tx_in_progress = matches!(
            tx_phase.as_str(),
            "discovered" | "shadow_synced" | "parity_verified" | "cutover_ready"
        );
        let show_tx_banner = !tx_banner_dismissed.get() && (tx_first_boot || tx_in_progress);
        let tx_score = tx
            .get("parity")
            .map(|p| i_field(p, &["overall_score"]))
            .unwrap_or(0);

        let mut list = Vec::<AnyView>::new();
        if show_tx_banner {
            let msg = if tx_first_boot {
                span_kids(
                    "",
                    vec![
                        strong_t("First-Boot Setup Ready".to_string()),
                        text(" — auto-discover *arr apps, download clients & Plex into safe Shadow Sync."),
                    ],
                )
            } else {
                let lbl = if tx_score > 0 {
                    crate::api::sbuf!(tx_phase.replace('_', " "), " · ", tx_score, "% parity")
                } else {
                    tx_phase.replace('_', " ")
                };
                span_kids(
                    "flex wrap",
                    vec![
                        strong_t("Zero-Config Transition in progress".to_string()),
                        status_badge("accent", lbl),
                    ],
                )
            };
            list.push(el(
                "banner info",
                vec![
                    el("flex wrap", vec![icon(IconKind::Play, 16), msg]),
                    el(
                        "flex wrap",
                        vec![
                            btn(
                                "btn sm primary",
                                "Launch Zero-Config Transition",
                                move || app.navigate(Route::Settings(SettingsTab::Transition)),
                            ),
                            btn("btn sm ghost", "Dismiss", move || {
                                set_stored("monarr_tx_banner_dismissed", "true", true);
                                tx_banner_dismissed.set(true);
                            }),
                        ],
                    ),
                ],
            ));
        }
        if read_only {
            list.push(el(
                "banner warn",
                vec![
                    el(
                        "flex",
                        vec![
                            icon(IconKind::Shield, 16),
                            span_kids(
                                "",
                                vec![
                                    strong_t("Shadow Read-Only Mode active".to_string()),
                                    text(" — live mutations and destructive actions are safety-locked."),
                                ],
                            ),
                        ],
                    ),
                    btn("btn sm", "Inspect Safety Locks", move || {
                        app.navigate(Route::Settings(SettingsTab::Setup))
                    }),
                ],
            ));
        }
        if pending_prunes > 0 {
            list.push(el(
                "banner info",
                vec![
                    el(
                        "flex",
                        vec![
                            icon(IconKind::Ops, 16),
                            span_kids(
                                "",
                                vec![
                                    strong_t(crate::api::fmt_suf(
                                        &(pending_prunes),
                                        " Guardian prune proposal(s)",
                                    )),
                                    text(" awaiting manual approval."),
                                ],
                            ),
                        ],
                    ),
                    btn("btn sm primary", "Review Proposals", move || {
                        app.navigate(Route::Ops(OpsTab::Guardian))
                    }),
                ],
            ));
        }
        list.into_any()
    });

    let kpi_strip = dyn_v(move || {
        let (lib_total, tv_cnt, mv_cnt) = lib_counts.get();
        let (xfer_total, xfer_active, dl, ul) = xfer_stats.get();
        let (prot_total, hnr, bonus, tag, _) = guardian_stats.get();
        let (idx_ok, idx_tot) = indexer_stats.get();
        let rd = readiness.get();
        let rss_mib = f_field(&rd, &["rss_mib"]);
        el(
            "kpi-grid",
            vec![
                kpi_card(
                    "Catalog Library",
                    lib_total.to_string(),
                    crate::api::sbuf!(tv_cnt, " series · ", mv_cnt, " movies"),
                ),
                kpi_card(
                    "Active Pipeline",
                    xfer_total.to_string(),
                    crate::api::sbuf!(
                        "↓ ",
                        fmt_speed(dl),
                        " · ↑ ",
                        fmt_speed(ul),
                        " · ",
                        xfer_active,
                        " active"
                    ),
                ),
                kpi_card(
                    "HnR Protected",
                    prot_total.to_string(),
                    crate::api::sbuf!(hnr, " HnR · ", bonus, " bonus · ", tag, " tag"),
                ),
                kpi_card(
                    "Indexers & Footprint",
                    crate::api::sbuf!(idx_ok, "/", idx_tot),
                    if rss_mib > 0.0 {
                        crate::api::fmt_wrap("RSS ", &(fmt_fixed1(rss_mib)), " MiB")
                    } else {
                        "All probes nominal".to_string()
                    },
                ),
            ],
        )
    });

    let readiness_card = el(
        "card",
        vec![
            card_head(
                "System & Cutover Readiness",
                "Live safety, vault, hardlink, and indexer checks",
                vec![
                    btn("btn sm", "Swarm Globe", move || app.navigate(Route::Globe)),
                    btn("btn sm", "Transfers", move || {
                        app.navigate(Route::Pipeline(PipelineTab::Transfers))
                    }),
                    btn("btn sm primary", "Setup & Modules", move || {
                        app.navigate(Route::Settings(SettingsTab::Setup))
                    }),
                ],
            ),
            dyn_v(move || {
                let rd = readiness.get();
                if rd.is_null() {
                    return el("skeleton h-48", vec![]);
                }
                let checks = arr_field(&rd, &["checks", "items"]).to_vec();
                let is_check_ok = |c: &Value| {
                    let st = s_field(c, &["status"]);
                    st.eq_ignore_ascii_case("ok")
                        || st.eq_ignore_ascii_case("pass")
                        || b_field(c, &["ok", "passed", "ready"])
                };
                let ok_cnt = checks.iter().filter(|c| is_check_ok(c)).count();
                let total_cnt = checks.len();
                let mode_str = s_field(&rd, &["mode", "overall", "status"]).to_string();
                let rss_mib = f_field(&rd, &["rss_mib"]);
                let overall_tone = if total_cnt > 0 && ok_cnt == total_cnt {
                    "ok"
                } else if ok_cnt > 0 {
                    "warn"
                } else {
                    "info"
                };
                let overall_lbl = if total_cnt > 0 && ok_cnt == total_cnt {
                    crate::api::sbuf!("Ready (", ok_cnt, "/", total_cnt, ")")
                } else if total_cnt > 0 {
                    crate::api::sbuf!(ok_cnt, "/", total_cnt, " Passing")
                } else {
                    "Checking".to_string()
                };
                let summary_txt = if !mode_str.is_empty() && rss_mib > 0.0 {
                    crate::api::sbuf!("Mode: ", mode_str, " · RSS ", fmt_fixed1(rss_mib), " MiB")
                } else if !mode_str.is_empty() {
                    crate::api::fmt_pre("Mode: ", &(mode_str))
                } else {
                    s_field(&rd, &["summary"]).to_string()
                };
                let tiles: Vec<AnyView> = checks
                    .into_iter()
                    .map(|c| {
                        let name = s_field(&c, &["label", "name", "id"]).to_string();
                        let st_str = s_field(&c, &["status"]);
                        let ok = is_check_ok(&c);
                        let tone = if ok {
                            "ok"
                        } else if st_str.eq_ignore_ascii_case("error")
                            || st_str.eq_ignore_ascii_case("fail")
                        {
                            "danger"
                        } else {
                            "warn"
                        };
                        let badge_lbl = if ok {
                            "Pass"
                        } else if st_str.eq_ignore_ascii_case("warn") {
                            "Warn"
                        } else {
                            "Attention"
                        };
                        let detail = s_field(&c, &["detail", "message"]).to_string();
                        subbox_row(
                            div_t("fw-600 fs-13", name),
                            detail,
                            status_badge(tone, badge_lbl.to_string()),
                        )
                    })
                    .collect();
                el(
                    "stack",
                    vec![
                        el(
                            "flex wrap",
                            vec![
                                status_badge(overall_tone, overall_lbl),
                                span_t("field-hint", summary_txt),
                            ],
                        ),
                        el("auto-grid", tiles),
                    ],
                )
            }),
        ],
    );

    let plex_card = dyn_v(move || {
        let sessions = plex_sessions.get();
        if sessions.is_empty() {
            return empty();
        }
        let items: Vec<AnyView> = sessions
            .into_iter()
            .map(|s| {
                let title = s_field(&s, &["title", "grandparent_title"]).to_string();
                let user = s_field(&s, &["user", "username"]).to_string();
                let state = s_field(&s, &["state", "player_state"]).to_string();
                el(
                    "subbox mw-220",
                    vec![
                        div_t("sensitive-text fw-600", title),
                        div_t(
                            "field-hint sensitive-text",
                            crate::api::sbuf!(user, " · ", state),
                        ),
                    ],
                )
            })
            .collect();
        el(
            "card",
            vec![
                el(
                    "card-head",
                    vec![
                        div_t("card-title", "Now Playing on Plex".to_string()),
                        btn("btn sm", "Plex Details", move || {
                            app.navigate(Route::Ops(OpsTab::Plex))
                        }),
                    ],
                ),
                el("portal-rail-row", items),
            ],
        )
    });

    let upcoming_card = el(
        "card",
        vec![
            card_head(
                "Upcoming Airs & Releases",
                "Next monitored episodes and movie milestones",
                vec![btn("btn sm", "Open Schedule", move || {
                    app.navigate(Route::Library(LibraryTab::Schedule))
                })],
            ),
            dyn_v(move || {
                let items = upcoming.get();
                if items.is_empty() {
                    return empty_state(
                        "No upcoming releases",
                        "Monitored schedule items will appear here.",
                    );
                }
                let rows: Vec<AnyView> = items
                    .into_iter()
                    .map(|it| {
                        let title = s_field(&it, &["series_title", "title"]).to_string();
                        let sub = schedule_detail_str(&it);
                        let date = schedule_date_str(&it);
                        subbox_row(
                            div_t("trunc sensitive-text fw-600", title),
                            sub,
                            span_t("badge mono", date),
                        )
                    })
                    .collect();
                el("stack", rows)
            }),
        ],
    );

    let scorer_input = view! {
        <input
            type="text"
            class="f-1"
            placeholder="Severance.S02E01.2160p.WEB-DL.DDP5.1.Atmos.DV-NTb"
            prop:value=move || scorer_in.get()
            on:input=move |ev| scorer_in.set(event_target_value(&ev))
            on:keydown=move |ev| {
                if ev.key() == "Enter" {
                    run_scorer();
                }
            }
        />
    }
    .into_any();

    let scorer_card = el(
        "card",
        vec![
            card_head(
                "Quick Release Scorer & Parser",
                "Test release tokens, quality rank, and custom-format scoring",
                vec![btn("btn sm", "Scorer Lab", move || {
                    app.navigate(Route::Settings(SettingsTab::Indexers))
                })],
            ),
            el(
                "flex",
                vec![scorer_input, btn("btn primary", "Explain", run_scorer)],
            ),
            dyn_v(move || score_breakdown(scorer_out.get())),
        ],
    );

    let events_card = el(
        "card",
        vec![
            el(
                "card-head",
                vec![
                    el(
                        "flex wrap",
                        vec![
                            div_t("card-title", "Active Stack & Live Events".to_string()),
                            dyn_v(move || {
                                let ws = app.ws_state.get();
                                if ws.is_live() {
                                    status_badge(ws.badge_tone(), ws.label())
                                } else {
                                    el(
                                        "flex g-4",
                                        vec![
                                            status_badge(ws.badge_tone(), ws.label()),
                                            btn("btn xs", "Reconnect", move || {
                                                crate::api::reconnect_events_ws(app)
                                            }),
                                        ],
                                    )
                                }
                            }),
                        ],
                    ),
                    el(
                        "flex wrap",
                        vec![
                            chip_bar_static(
                                &["all", "error", "warning", "transfer", "library"],
                                ev_filter,
                            ),
                            btn_dyn(
                                || "btn sm",
                                || false,
                                move || {
                                    if ev_paused.get() {
                                        "Resume Feed".to_string()
                                    } else {
                                        "Pause Feed".to_string()
                                    }
                                },
                                move || ev_paused.update(|p| *p = !*p),
                            ),
                        ],
                    ),
                ],
            ),
            dyn_v(move || {
                let list: Vec<Value> = incidents
                    .get()
                    .into_iter()
                    .filter(|inc| {
                        !matches!(
                            s_field(inc, &["status"]),
                            "deployed" | "resolved" | "dismissed_benign" | "pr_closed"
                        )
                    })
                    .collect();
                if list.is_empty() {
                    return empty();
                }
                let rows: Vec<AnyView> = list
                    .into_iter()
                    .map(|inc| {
                        let id = s_field(&inc, &["id"]).to_string();
                        let title = s_field(&inc, &["title", "summary", "error"]).to_string();
                        let status = s_field(&inc, &["status"]).to_string();
                        let (_, _, has_pr) = incident_has_pr(&inc);
                        let banner_cls = match status.as_str() {
                            "pr_merged" | "queued" | "researching" | "remediating"
                            | "verifying" => "banner info",
                            _ => "banner warn",
                        };
                        let detail_raw = inc
                            .get("verdict")
                            .map(|v| s_field(v, &["root_cause"]))
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| s_field(&inc, &["summary", "error"]));
                        let detail = if detail_raw.is_empty() || detail_raw == title {
                            String::new()
                        } else if detail_raw.chars().count() > 160 {
                            let mut s: String = detail_raw.chars().take(159).collect();
                            s.push('…');
                            s
                        } else {
                            detail_raw.to_string()
                        };
                        let status_txt = if status == "pr_merged" {
                            "Merged · awaiting deploy".to_string()
                        } else {
                            crate::api::fmt_pre("Status: ", &(status))
                        };
                        let mut info_kids = vec![strong_t(title)];
                        if !detail.is_empty() {
                            info_kids.push(div_t("field-hint trunc", detail));
                        }
                        info_kids.push(div_t("field-hint", status_txt));
                        let (btn_cls, btn_lbl) = if is_reviewable_pr(&status, has_pr) {
                            ("btn xs primary", "Review & Merge PR")
                        } else {
                            ("btn xs", "Inspect")
                        };
                        let inc_c = inc.clone();
                        el(
                            banner_cls,
                            vec![
                                el("mw-0 f-1", info_kids),
                                el(
                                    "flex",
                                    vec![
                                        btn(btn_cls, btn_lbl, move || {
                                            app.pr_merge_target.set(Some(inc_c.clone()))
                                        }),
                                        btn("btn xs", "Dismiss", move || {
                                            fire_post(
                                                app,
                                                "/api/v1/assistant/incidents/dismiss".to_string(),
                                                json!({ "id": id }),
                                                "Incident dismissed",
                                                true,
                                            );
                                        }),
                                    ],
                                ),
                            ],
                        )
                    })
                    .collect();
                el("stack", rows)
            }),
            el(
                "event-feed",
                vec![dyn_v(move || {
                    if ev_paused.get() {
                        return el(
                            "event-row",
                            vec![span_t("", "Event feed paused.".to_string())],
                        );
                    }
                    let filt = ev_filter.get();
                    let list: Vec<Value> = app
                        .events
                        .get()
                        .into_iter()
                        .filter(|e| {
                            if filt == "all" {
                                return true;
                            }
                            let raw = crate::json_lite::to_string(e)
                                .unwrap_or_default()
                                .to_ascii_lowercase();
                            raw.contains(&filt)
                        })
                        .take(80)
                        .collect();

                    if list.is_empty() {
                        return el(
                            "event-row",
                            vec![span_t(
                                "field-hint",
                                "Waiting for live EventBus events...".to_string(),
                            )],
                        );
                    }
                    let rows: Vec<AnyView> = list
                        .into_iter()
                        .map(|ev| {
                            let (kind, ts, summary) = format_event_summary(&ev);
                            el(
                                "event-row",
                                vec![
                                    el(
                                        "flex mw-0 f-1",
                                        vec![
                                            span_t("badge", kind),
                                            span_t("trunc sensitive-text", summary),
                                        ],
                                    ),
                                    span_t("mono field-hint", ts),
                                ],
                            )
                        })
                        .collect();
                    rows.into_any()
                })],
            ),
        ],
    );

    el(
        "page-wrap",
        vec![
            banners,
            kpi_strip,
            readiness_card,
            plex_card,
            el("two-col", vec![upcoming_card, scorer_card]),
            events_card,
        ],
    )
}
