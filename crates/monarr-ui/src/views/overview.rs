use crate::api::{
    arr_field, b_field, fmt_speed, format_event_summary, get_stored, i_field,
    s_field, set_stored, spawn_req_res,
};
use crate::components::dom::*;
use crate::components::icons::IconKind;
use crate::components::modals::ui_kit::effect;
use crate::components::modals::{incident_has_pr, is_reviewable_pr};
use crate::json_lite::{json, Value};
use crate::state::{AppState, LibraryTab, OpsTab, PipelineTab, Route, SettingsTab};
use leptos::prelude::*;

/// Deep links should open the selected tool, even after a long Overview agenda.
pub(super) fn open_workspace(app:AppState,target:Route){
    let win=crate::api::window();
    if let Some(root)=win.document().and_then(|doc|doc.get_element_by_id("app")) {
        root.set_scroll_top(0);
    }
    win.scroll_to_with_x_and_y(0.,0.);
    app.navigate(target);
}

fn summary_item(
    icon_kind: IconKind,
    label: &'static str,
    value: String,
    description: String,
    action: AnyView,
) -> AnyView {
    el(
        "overview-stat",
        vec![
            el("overview-label", vec![icon(icon_kind, 18), text(label)]),
            strong_cls("overview-value", value),
            div_t("overview-detail", description),
            action,
        ],
    )
}

fn disclosure(label: &'static str, body: AnyView) -> AnyView {
    details_box("work-disclosure", "", text(label), vec![body])
}

fn open_incident(inc: &Value) -> bool {
    !matches!(
        s_field(inc, &["status"]),
        "deployed" | "resolved" | "dismissed_benign" | "pr_closed"
    )
}

#[derive(Clone, Copy, Default)]
struct Activity {
    library: Option<(u64, u64, u64)>,
    transfers: Option<(u64, u64, u64, u64)>,
    guardian: Option<(i64, i64, i64, i64, i64)>,
    indexers: Option<(usize, usize)>,
}

#[inline(never)]
fn load(path: &'static str, done: Box<dyn FnOnce(Option<Value>)>) {
    spawn_req_res(
        "GET",
        path.into(),
        None,
        Box::new(move |result| done(result.ok())),
    );
}

#[inline(never)]
pub fn overview_view() -> AnyView {
    let app = expect_context::<AppState>();
    let transition_status = sig_null();
    let tx_banner_dismissed =
        RwSignal::new(get_stored("monarr_tx_banner_dismissed").as_deref() == Some("true"));
    let plex_sessions = RwSignal::new(None::<Vec<Value>>);
    let incidents = RwSignal::new(None::<Vec<Value>>);
    let activity = RwSignal::new(Activity::default());
    let readiness = sig_null();
    let attention = sig_null();
    let queue_read = RwSignal::new(0u64);
    let queue_time = sig_str("");
    let resume = sig_null();
    let resume_read = RwSignal::new(0u64);

    effect(Box::new(move || {
        let _ = app.refresh_tick.get();
        resume_read.update(|n| *n = n.wrapping_add(1));
        let epoch = resume_read.get_untracked();
        if !app.module_active("media-server") {
            resume.set(Value::Null);
            return;
        }
        load("/media/resume", Box::new(move |res| {
            if resume_read.try_get_untracked() == Some(epoch) {
                resume.set(res.unwrap_or_default());
            }
        }));
    }));

    effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        load("/api/v1/transition/status", Box::new(move |v| {
            let _ = transition_status.try_set(v.unwrap_or_default());
        }));
        load(
            "/api/v1/assistant/incidents",
            Box::new(move |res| {
                let _ = incidents.try_set(res.map(|v| {
                    arr_field(&v, &["incidents", "items"])
                        .iter()
                        .filter(|i| open_incident(i))
                        .cloned()
                        .collect()
                }));
            }),
        );
        load(
            "/api/v1/library?summary=true",
            Box::new(move |res| {
                let counts = res.and_then(|v| {
                    let total = v.get("total")?.as_u64()?;
                    if total == 0 {
                        return Some((0, 0, 0));
                    }
                    Some((total, v.get("tv")?.as_u64()?, v.get("movies")?.as_u64()?))
                });
                let _ = activity.try_update(|a| a.library = counts);
            }),
        );
    }));

    effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        queue_read.update(|n| *n = n.wrapping_add(1));
        let epoch = queue_read.get_untracked();
        if !app.module_active("bt-external") && !app.module_active("usenet") {
            attention.set(Value::Null);
            queue_time.set(String::new());
            activity.update(|a| a.transfers = None);
            return;
        }
        load(
            "/api/v1/transfers?summary=true&attention=true",
            Box::new(move |res| {
                if queue_read.try_get_untracked() != Some(epoch) {
                    return;
                }
                let counts = res.as_ref().and_then(|v| {
                    let total = v.get("total")?.as_u64()?;
                    let active = v.get("active")?.as_u64()?;
                    let dl = v.get("download_rate_bps")?.as_u64()?;
                    let ul = v.get("upload_rate_bps")?.as_u64()?;
                    let _ = app.dl_rate_bps.try_set(dl);
                    let _ = app.ul_rate_bps.try_set(ul);
                    Some((total, active, dl, ul))
                });
                if counts.is_some() {
                    let now = js_sys::Date::new_0();
                    queue_time.set(format!("{:02}:{:02}", now.get_hours(), now.get_minutes()));
                }
                attention.set(res.unwrap_or(Value::Bool(false)));
                let _ = activity.try_update(|a| a.transfers = counts);
            }),
        );
    }));

    effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        if !app.module_active("guardian") {
            activity.update(|a| a.guardian = None);
            return;
        }
        load(
            "/api/v1/guardian/audit",
            Box::new(move |res| {
                let counts = res.and_then(|v| {
                    if s_field(&v, &["generated_at"]).is_empty()
                        || v.get("hydration_degraded")?.as_bool()?
                        || v.get("total_transfers")?.as_u64()? == 0
                    {
                        return None;
                    }
                    Some((
                        v.get("protected_hnr_count")?.as_i64()?,
                        v.get("protected_bonus_count")?.as_i64()?,
                        v.get("protected_tag_count")?.as_i64()?,
                        v.get("protected_hardlink_count")?.as_i64()?,
                        v.get("eligible_prune_count")?.as_i64()?
                            + v.get("unregistered_count")?.as_i64()?,
                    ))
                });
                let _ = activity.try_update(|a| a.guardian = counts);
            }),
        );
    }));

    effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        if !app.module_active("indexers") {
            activity.update(|a| a.indexers = None);
            return;
        }
        load(
            "/api/v1/indexers",
            Box::new(move |res| {
                let counts = res.map(|v| {
                    let items = arr_field(&v, &["indexers", "items"]);
                    let enabled = items.iter().filter(|i| b_field(i, &["enabled"]));
                    let issues = enabled
                        .clone()
                        .filter(|i| {
                            !s_field(i, &["circuit_open_until"]).is_empty()
                                || i_field(i, &["consecutive_failures"]) > 0
                        })
                        .count();
                    (issues, enabled.count())
                });
                let _ = activity.try_update(|a| a.indexers = counts);
            }),
        );
    }));

    effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        if !app.module_active("plex") {
            plex_sessions.set(None);
            return;
        }
        load(
            "/api/v1/plex/sessions",
            Box::new(move |res| {
                let _ = plex_sessions
                    .try_set(res.map(|v| arr_field(&v, &["sessions", "items"]).to_vec()));
            }),
        );
    }));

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
        let pending_prunes = activity.get().guardian.map_or(0, |s| s.4);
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
                        strong_t("Set up your library".to_string()),
                        text(" · Connect existing services or add your first title."),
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
                        strong_t("Transition in progress".to_string()),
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
                            btn("btn sm primary", if tx_first_boot { "Connect services" } else { "Continue migration" }, move || {
                                app.navigate(Route::Settings(SettingsTab::Transition))
                            }),
                            btn("btn sm ghost", "Dismiss", move || {
                                set_stored("monarr_tx_banner_dismissed", "true", true);
                                tx_banner_dismissed.set(true);
                            }),
                        ],
                    ),
                ],
            ));
        }
        let setup = list;
        let mut list = Vec::new();
        if read_only || b_field(&readiness.get(), &["lock_runtime_mutations"]) {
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
                                    strong_t("Write restrictions active".to_string()),
                                    text(" · Check permitted changes before taking action."),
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
        let (_, _, issues, _) = app.module_counts();
        if issues > 0 {
            list.push(el(
                "banner warn",
                vec![
                    strong_t(crate::api::fmt_suf(&issues, " modules degraded or failed")),
                    btn("btn", "Check modules", move || {
                        app.navigate(Route::Settings(SettingsTab::Setup))
                    }),
                ],
            ));
        }
        if let Some((failures, enabled)) = activity.get().indexers {
            if failures > 0 {
                list.push(el(
                    "banner warn",
                    vec![
                        strong_t(crate::api::sbuf!(
                            failures,
                            " of ",
                            enabled,
                            " enabled indexers report problems"
                        )),
                        btn("btn", "Check indexers", move || {
                            app.navigate(Route::Settings(SettingsTab::Indexers))
                        }),
                    ],
                ));
            }
        }
        if pending_prunes > 0 && app.module_active("guardian") {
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
                                    strong_t(crate::api::fmt_suf(&(pending_prunes), " transfers")),
                                    text(" eligible for review."),
                                ],
                            ),
                        ],
                    ),
                    btn("btn sm primary", "Review transfers", move || {
                        app.navigate(Route::Ops(OpsTab::Guardian))
                    }),
                ],
            ));
        }
        let queue = attention.get();
        if queue.as_bool() == Some(false) {
            let time = queue_time.get();
            list.push(el("banner warn", vec![
                div_t("f-1", if time.is_empty() {
                    "Transfer status unavailable".into()
                } else {
                    format!("Transfer status unavailable · Last checked at {time}")
                }),
                btn("btn sm", "Retry", move || app.trigger_refresh()),
            ]));
        }
        for row in arr_field(&queue, &["attention"]) {
            let hash = s_field(row, &["info_hash"]).to_string();
            let state = s_field(row, &["state"]);
            let name = s_field(row, &["name"]).to_string();
            list.push(el("banner warn", vec![
                el("mw-0 f-1", vec![
                    div_t("fw-600 sensitive-text", name),
                    div_t("field-hint", format!("{state} · Checked at {}", queue_time.get())),
                ]),
                btn("btn sm", "Inspect transfer", move || {
                    app.focus_transfer_hash.set(Some(hash.clone()));
                    open_workspace(app, Route::Pipeline(PipelineTab::Transfers));
                }),
            ]));
        }
        let blocked = i_field(&queue, &["blocked"]);
        if blocked > 3 {
            list.push(btn_s("btn sm", format!("View queue · {blocked} need attention"), move || {
                open_workspace(app, Route::Pipeline(PipelineTab::Transfers));
            }));
        }
        list.extend(setup);
        let current = incidents.get();
        if current.is_none() {
            list.push(div_t(
                "overview-detail",
                "Incident reports unavailable.".to_string(),
            ));
        }
        if list.is_empty() && current.is_some_and(|rows| rows.is_empty()) {
            return empty();
        }
        list.insert(0, h3_t("card-title", "Needs attention".into()));
        el("overview-alerts", list)
    });

    let kpi_strip = dyn_v(move || {
        let unavailable = || ("—".to_string(), "Data unavailable".to_string());
        let (titles, library) = activity
            .get()
            .library
            .map_or_else(unavailable, |(n, t, m)| {
                (
                    n.to_string(),
                    crate::api::sbuf!(t, " series · ", m, " movies"),
                )
            });
        let mut stats = vec![summary_item(
            IconKind::Library, "Library", titles, library,
            btn("btn ghost", "Browse library", move || open_workspace(app, Route::Library(LibraryTab::All))),
        )];
        if app.module_active("bt-external") || app.module_active("usenet") {
            let (active, transfers) = activity.get().transfers.map_or_else(unavailable, |(n, a, d, u)| (
                format!("{a} / {n}"),
                format!("↓ {} · ↑ {}", fmt_speed(d), fmt_speed(u)),
            ));
            stats.push(summary_item(
                IconKind::Pipeline, "Active transfers", active, transfers,
                btn("btn ghost", "View transfers", move || open_workspace(app, Route::Pipeline(PipelineTab::Transfers))),
            ));
        }
        if app.module_active("plex") {
            let (playing, users) = plex_sessions.get().map_or_else(unavailable, |sessions| {
                (sessions.len().to_string(), "Plex sessions".to_string())
            });
            stats.push(summary_item(
                IconKind::Play, "Now playing", playing, users,
                btn("btn ghost", "Open Plex", move || open_workspace(app, Route::Ops(OpsTab::Plex))),
            ));
        }
        el("card overview-stats", stats)
    });

    let shelf = dyn_v(move || {
        let data = resume.get();
        let mut entries = Vec::new();
        for row in arr_field(&data, &["Items"]) {
            let file = s_field(row, &["Id"]).to_string();
            let name = s_field(row, &["Name"]).to_string();
            let secs = crate::api::f_field(row, &["PositionSecs"]) as i64;
            if file.is_empty() || name.is_empty() || secs <= 0 || b_field(row, &["Completed"]) {
                continue;
            }
            let position = crate::api::fmt_duration(secs);
            entries.push(view! {
                <button type="button" class="resume-title" data-play="" data-file=file>
                    {icon(IconKind::Play, 18)}
                    <span><strong class="sensitive-text">{name}</strong>
                    <span class="field-hint">{format!("Resume at {position}")}</span></span>
                </button>
            }.into_any());
        }
        if entries.is_empty() { return empty(); }
        section("home-shelf", vec![
            h3_t("card-title", "Continue watching".into()),
            el("resume-grid", entries),
        ])
    });

    let readiness_card = super::readiness::panel(app, false, readiness);

    let plex_card = dyn_v(move || {
        let sessions = plex_sessions.get().unwrap_or_default();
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

    let incident_rows = dyn_v(move || {
        let list = incidents.get().unwrap_or_default();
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
                    "pr_merged" | "queued" | "researching" | "remediating" | "verifying" => {
                        "banner info"
                    }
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
                    ("btn sm primary", "Review pull request")
                } else {
                    ("btn xs", "Inspect")
                };
                let inc_c = inc.clone();
                el(
                    banner_cls,
                    vec![
                        el("mw-0 f-1 sensitive-text", info_kids),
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
    });

    let health = dyn_v(move || {
        let (running, _, degraded, _) = app.module_counts();
        let modules = if app.modules.get().is_empty() {
            "Status unavailable".to_string()
        } else {
            crate::api::sbuf!(running, " running · ", degraded, " degraded or failed")
        };
        let guardian = if !app.module_active("guardian") {
            if app.modules.get().is_empty() {
                "Status unavailable"
            } else {
                app.module_status("guardian").label()
            }
            .to_string()
        } else {
            activity.get().guardian.map_or_else(
                || "No complete transfer audit".to_string(),
                |(h, b, t, l, _)| {
                    crate::api::sbuf!(
                        h + b + t + l,
                        " protected · ",
                        h,
                        " HnR · ",
                        b,
                        " bonus · ",
                        t,
                        " tag · ",
                        l,
                        " hardlink"
                    )
                },
            )
        };
        let indexers = if !app.module_active("indexers") {
            if app.modules.get().is_empty() {
                "Status unavailable"
            } else {
                app.module_status("indexers").label()
            }
            .to_string()
        } else {
            activity.get().indexers.map_or_else(
                || "Report unavailable".to_string(),
                |(n, t)| crate::api::sbuf!(t, " enabled · ", n, " reporting issues"),
            )
        };
        el(
            "overview-health",
            vec![
                subbox_row(
                    strong_t("Modules".into()),
                    modules,
                    btn("btn sm", "Open setup", move || {
                        app.navigate(Route::Settings(SettingsTab::Setup))
                    }),
                ),
                subbox_row(
                    strong_t("Indexer access".into()),
                    indexers,
                    btn("btn sm", "Indexers", move || {
                        app.navigate(Route::Settings(SettingsTab::Indexers))
                    }),
                ),
                subbox_row(
                    strong_t("Seeding protection".into()),
                    guardian,
                    btn("btn sm", "Guardian", move || {
                        app.navigate(Route::Ops(OpsTab::Guardian))
                    }),
                ),
            ],
        )
    });

    el(
        "page-wrap overview-page",
        vec![
            el("workspace-heading", vec![
                h2_cls("workspace-title", vec![text("Media overview")]),
                el("flex wrap", vec![
                    btn_icon("btn", IconKind::Schedule, 16, "Calendar", move || {
                        open_workspace(app, Route::Library(LibraryTab::Schedule))
                    }),
                    btn_icon("btn primary", IconKind::Search, 16, "Find & Add", move || {
                        app.open_find_add("")
                    }),
                ]),
            ]),
            el("overview-attention", vec![banners, incident_rows]),
            shelf,
            kpi_strip,
            plex_card,
            super::schedule::overview_calendar(app),
            el("overview-tools", vec![
                disclosure("Service status", health),
                disclosure("System health and migration checks", readiness_card),
            ]),
        ],
    )
}

pub(super) fn event_viewer(app: AppState) -> AnyView {
    let ev_filter = sig_str("all");
    let frozen = RwSignal::new(None::<Vec<Value>>);
    el(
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
                                    if frozen.with(Option::is_some) {
                                        "Resume Feed".to_string()
                                    } else {
                                        "Pause Feed".to_string()
                                    }
                                },
                                move || frozen.update(|snapshot| *snapshot=if snapshot.is_some(){None}else{Some(app.events.get_untracked().into_iter().take(80).collect())}),
                            ),
                        ],
                    ),
                ],
            ),
            el(
                "event-feed",
                vec![dyn_v(move || {
                    let filt = ev_filter.get();
                    let list: Vec<Value> = frozen.get().unwrap_or_else(||app.events.get().into_iter().take(80).collect())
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
    )
}
