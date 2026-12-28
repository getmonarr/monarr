mod attention;
mod frames;
pub(crate) use frames::poster;
mod headline;
mod layout;
mod widgets;

use crate::api::{
    arr_field, b_field, fmt_speed, format_event_summary, get_stored, i_field, s_field, set_stored,
    spawn_req_res,
};
use crate::components::dom::*;
use crate::components::icons::IconKind;
use crate::components::modals::ui_kit::effect;
use crate::components::modals::{incident_has_pr, is_reviewable_pr};
use crate::json_lite::{json, Value};
use crate::shell::services::{Indexers, Reports};
use crate::state::{AppState, LibraryTab, OpsTab, PipelineTab, Route, SettingsTab, TransferFocus};
use layout::Widget;
use leptos::prelude::*;
pub(crate) use widgets::pin_action;

/// Keep the release recognizable without trying to infer a catalog title.
/// Only shorten scene-style names with an explicit resolution boundary.
pub(crate) fn transfer_title(name: &str) -> String {
    let name = name.trim();
    if name.is_empty() {
        return "Unnamed transfer".into();
    }
    let mut title = String::new();
    for part in name.split(['.', '_']).filter(|part| !part.is_empty()) {
        if !title.is_empty() {
            if matches!(
                part.to_ascii_lowercase().as_str(),
                "480p" | "576p" | "720p" | "1080p" | "1080i" | "2160p" | "4320p"
            ) {
                return format!("{title} · {part}");
            }
            title.push(' ');
        }
        title.push_str(part);
    }
    name.into()
}

/// Deep links should open the selected tool, even after a long Overview agenda.
pub(crate) fn open_workspace(app: AppState, target: Route) {
    let win = crate::api::window();
    app.navigate(target);
    if let Some(root) = win.document().and_then(|doc| doc.get_element_by_id("app")) {
        root.set_scroll_top(0);
    }
    win.scroll_to_with_x_and_y(0., 0.);
}

pub(crate) fn count(n: u64) -> String {
    let mut value = n.to_string();
    let mut i = value.len();
    while i > 3 {
        i -= 3;
        value.insert(i, ',');
    }
    value
}

/// Lost VPN interfaces, from the header's own client snapshots.
pub(crate) fn vpn_fault_count(app: AppState) -> usize {
    app.qbit_instances
        .with(|list| attention::vpn_faults(list, false).len())
}

fn summary_item(
    icon_kind: IconKind,
    label: &'static str,
    value: String,
    description: AnyView,
    action: &'static str,
    on_click: Box<dyn Fn()>,
) -> AnyView {
    btn_kids(
        "overview-stat",
        action.into(),
        String::new(),
        on_click,
        vec![
            span_kids("overview-symbol", vec![icon(icon_kind, 20)]),
            span_t("overview-label", label.into()),
            strong_cls("overview-value", value),
            span_kids("overview-detail", vec![description]),
            span_t("sr-only", action.into()),
            icon(IconKind::ChevronRight, 16),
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

#[inline(never)]
fn load_res(path: &'static str, done: Box<dyn FnOnce(Result<Value, String>)>) {
    spawn_req_res(
        "GET",
        path.into(),
        None,
        Box::new(move |result| done(result.map_err(|e| e.to_string()))),
    );
}

#[inline(never)]
fn load(path: &'static str, done: Box<dyn FnOnce(Option<Value>)>) {
    load_res(path, Box::new(move |res| done(res.ok())));
}

#[inline(never)]
pub fn overview_view() -> AnyView {
    let app = expect_context::<AppState>();
    let top = app.home_top.get_untracked();
    if top > 0.0 {
        // Allow the asynchronous cards to settle. A user scroll takes
        // precedence over a delayed restore.
        let last = RwSignal::new(crate::api::window().scroll_y().unwrap_or_default());
        for ms in [0, 150, 500] {
            set_timeout(
                move || {
                    let Some(previous) = last.try_get_untracked() else {
                        return;
                    };
                    let win = crate::api::window();
                    if app.route.get_untracked() == Route::Overview
                        && (win.scroll_y().unwrap_or_default() - previous).abs() < 2.0
                    {
                        win.scroll_to_with_x_and_y(0., top);
                        last.set(win.scroll_y().unwrap_or_default());
                    }
                },
                std::time::Duration::from_millis(ms),
            );
        }
    }
    let transition_status = sig_null();
    let tx_seq = RwSignal::new(0u64);
    let tx_banner_dismissed =
        RwSignal::new(get_stored("monarr_tx_banner_dismissed").as_deref() == Some("true"));
    let incidents = RwSignal::new(None::<Result<Vec<Value>, String>>);
    let inc_seq = RwSignal::new(0u64);
    let dismissing = RwSignal::new(std::collections::BTreeSet::<String>::new());
    let dashboard = widgets::Dashboard::new();
    let admin = expect_context::<crate::AdminViews>();
    let queue = expect_context::<crate::shell::nav::Queue>();
    let attention = queue.report;
    let transfers = Memo::new(move |_| {
        attention.with(|v| match v {
            Value::Null => None,
            v => Some(
                v.get("total")
                    .and_then(Value::as_u64)
                    .zip(v.get("active").and_then(Value::as_u64))
                    .ok_or(()),
            ),
        })
    });
    let reports = expect_context::<RwSignal<Reports>>();
    let readiness = sig_null();
    let peer_requests = super::pipeline::inspection::PeerRequests::new(app, Some(readiness));
    let inspector = super::pipeline::inspection::Inspector::new(peer_requests);
    provide_context(inspector);

    effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        let t_ep = tx_seq.get_untracked().wrapping_add(1);
        tx_seq.set(t_ep);
        load(
            "/api/v1/transition/status",
            Box::new(move |v| {
                if tx_seq.try_get_untracked() == Some(t_ep) {
                    let _ = transition_status.try_set(v.unwrap_or_default());
                }
            }),
        );
        let i_ep = inc_seq.get_untracked().wrapping_add(1);
        inc_seq.set(i_ep);
        load_res(
            "/api/v1/assistant/incidents",
            Box::new(move |res| {
                if inc_seq.try_get_untracked() != Some(i_ep) {
                    return;
                }
                let _ = incidents.try_set(Some(res.map(|v| {
                    arr_field(&v, &["incidents", "items"])
                        .iter()
                        .filter(|i| open_incident(i))
                        .cloned()
                        .collect()
                })));
            }),
        );
    }));

    effect(Box::new(move || {
        peer_requests.refresh.track();
        queue.refresh();
    }));
    effect(Box::new(move || {
        attention.with(|v| {
            if v.get("total").is_some() {
                peer_requests.reconcile(arr_field(v, &["attention"]));
            }
        });
    }));

    // The header's own snapshots. Redraw the list only when a fault changes,
    // not each time the header polls.
    let vpn_faults = Memo::new(move |_| {
        let poll_failed = app.qbit_fleet_error.with(Option::is_some);
        app.qbit_instances
            .with(|list| attention::vpn_faults(list, poll_failed))
    });

    // Every check brings new numbers. Only a change in what is listed draws the
    // list again, so an open release name or a focused button stays put.
    let listed = Memo::new(move |_| {
        attention.with(|report| {
            (
                report.as_bool() == Some(false),
                arr_field(report, &["attention"]).to_vec(),
                i_field(report, &["blocked"]),
            )
        })
    });
    let first_run = Memo::new(move |_| {
        !tx_banner_dismissed.get()
            && transition_status.with(|v| b_field(v, &["first_boot_recommended"]))
    });
    let welcome = Memo::new(move |_| {
        first_run.get()
            && queue.needs.get() == 0
            && attention.with(|r| r.as_bool() != Some(false) && i_field(r, &["total"]) == 0)
    });
    let banners = dyn_v(move || {
        let st = app.status.get();
        let read_only = (!st.is_null() && super::settings_setup::runtime_locked(&st))
            || readiness.with(|v| b_field(v, &["lock_runtime_mutations"]));
        let pending_prunes = reports.get().guardian.map_or(0, |audit| audit.pending);
        let pending_prunes = pending_prunes.max(i_field(
            &st,
            &["pending_prune_proposals", "guardian_pending"],
        ));
        let tx = transition_status.get();
        let tx_phase = s_field(&tx, &["phase"]).to_string();
        let tx_first_boot = first_run.get();
        let tx_in_progress = matches!(
            tx_phase.as_str(),
            "discovered" | "shadow_synced" | "parity_verified" | "cutover_ready"
        );
        // Hiding the initial invitation must never hide a subsequent migration.
        let show_tx_banner = tx_first_boot || tx_in_progress;
        let tx_score = tx
            .get("parity")
            .map(|p| i_field(p, &["overall_score"]))
            .unwrap_or(0);

        let mut list = Vec::<AnyView>::new();
        if show_tx_banner {
            let msg = if tx_first_boot {
                el(
                    "",
                    vec![
                        strong_t("Start with your library".to_string()),
                        p_s("workspace-description","Choose what you want to do. You can browse files you already own without connecting a downloader."),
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
                        strong_t("Migration in progress".to_string()),
                        status_badge("accent", lbl),
                    ],
                )
            };
            let mut actions = if tx_first_boot {
                vec![
                    btn("btn sm primary", "Set up Monarr", move || {
                        app.navigate(Route::Settings(SettingsTab::Setup))
                    }),
                    btn("btn sm", "Move from another app", move || {
                        app.navigate(Route::Settings(SettingsTab::Transition))
                    }),
                ]
            } else {
                vec![btn("btn sm primary", "Continue migration", move || {
                    app.navigate(Route::Settings(SettingsTab::Transition))
                })]
            };
            if tx_first_boot {
                actions.push(btn("btn sm ghost", "Set up later", move || {
                    set_stored("monarr_tx_banner_dismissed", "true", true);
                    tx_banner_dismissed.set(true);
                    app.toast("info", "You can return to setup from Manage.");
                }));
            }
            list.push(el(
                if tx_first_boot {
                    "card stack home-welcome"
                } else {
                    "banner info"
                },
                vec![msg, el("flex wrap", actions)],
            ));
        }
        let setup = list;
        let mut list: Vec<AnyView> = vpn_faults.with(|faults| {
            faults
                .iter()
                .map(|fault| attention::vpn_card(app, fault))
                .collect()
        });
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
                    strong_t(crate::api::fmt_suf(
                        &issues,
                        if issues == 1 {
                            " module degraded or failed"
                        } else {
                            " modules degraded or failed"
                        },
                    )),
                    btn("btn", "Check modules", move || app.open_modules("")),
                ],
            ));
        }
        if let Some(Indexers {
            issues: failures,
            enabled,
        }) = reports.get().indexers
        {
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
                                    strong_t(crate::api::fmt_suf(
                                        &(pending_prunes),
                                        if pending_prunes == 1 {
                                            " transfer"
                                        } else {
                                            " transfers"
                                        },
                                    )),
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
        if let Some(swarm) = reports.get().swarm.filter(|s| s.urgent_count > 0) {
            list.push(attention::swarm_card(app, swarm));
        }
        let (unread, mut rows, blocked) = listed.get();
        let offline = queue.offline.get();
        let blocked = crate::shell::nav::ungrouped(blocked.max(0) as usize, &offline) as i64;
        rows.retain(|row| !offline.iter().any(|client| client.owns(row)));
        rows.sort_by_key(|row| {
            (
                s_field(row, &["state"]) != "Error",
                !b_field(row, &["missing_files"]),
            )
        });
        for client in offline {
            list.push(attention::offline_card(app, client));
        }
        if unread {
            let time = queue.checked.get_untracked();
            list.push(el(
                "banner warn",
                vec![
                    div_t(
                        "f-1",
                        if time.is_empty() {
                            "Transfer status unavailable".into()
                        } else {
                            format!("Transfer status unavailable · Last checked at {time}")
                        },
                    ),
                    btn("btn sm", "Retry", move || app.trigger_refresh()),
                ],
            ));
        }
        let can_request = peer_requests.writable.get();
        for row in &rows {
            list.push(attention::card(
                app,
                row,
                frames::fault(row),
                can_request,
                peer_requests,
            ));
        }
        let setup_only = list.is_empty() && !setup.is_empty();
        list.extend(setup);
        let current = incidents.get();
        if let Some(Err(ref err)) = current {
            list.push(el(
                "banner warn",
                vec![
                    div_t(
                        "f-1",
                        if err.is_empty() {
                            "Incident reports unavailable.".to_string()
                        } else {
                            format!("Incident reports unavailable: {err}")
                        },
                    ),
                    btn("btn sm", "Retry", move || app.trigger_refresh()),
                ],
            ));
        }
        // Offline clients can account for the entire preview while more
        // blocked transfers are still available in the filtered queue.
        if rows.is_empty() && blocked > 0 && !unread {
            list.push(el(
                "banner warn",
                vec![
                    strong_t(if blocked == 1 {
                        "One transfer needs attention.".into()
                    } else {
                        format!("{blocked} transfers need attention.")
                    }),
                    btn("btn sm", "Review queue", move || attention::open_queue(app)),
                ],
            ));
        }
        if list.is_empty() && matches!(current, None | Some(Ok(_))) {
            return empty();
        }
        if setup_only && list.len() == 1 && queue.needs.get() == 0 {
            return el("overview-alerts", list);
        }
        let name = if queue.needs.get() > 0 {
            "Needs you"
        } else {
            "Worth a look"
        };
        let mut heading = vec![h3_t("", name.into())];
        if !rows.is_empty() {
            heading.push(span_dyn(
                "field-hint",
                Box::new(move || format!("Checked at {}", queue.checked.get())),
            ));
            if blocked > rows.len() as i64 {
                heading.push(btn_aria(
                    "btn sm",
                    format!("View all {blocked}"),
                    format!("View all {blocked} transfers needing attention"),
                    String::new(),
                    false,
                    move || attention::open_queue(app),
                ));
            }
        }
        list.insert(0, el("sheet-head", heading));
        el("overview-alerts", list)
    });

    // Keep the readiness probe alive for the write restrictions banner even
    // when the user removes every optional widget.
    let fallback_rss = RwSignal::new(None::<u64>);
    effect(Box::new(move || {
        let rd = readiness.get();
        if rd
            .pointer("/memory/rss_bytes")
            .and_then(Value::as_u64)
            .is_some()
            || arr_field(&rd, &["checks"]).is_empty()
        {
            let _ = fallback_rss.try_set(None);
            return;
        }
        load(
            "/api/v1/web/telemetry",
            Box::new(move |res| {
                let _ = fallback_rss
                    .try_set(res.and_then(|v| v.get("process_rss_bytes").and_then(Value::as_u64)));
            }),
        );
    }));
    let readiness_card = super::readiness::panel(app, false, readiness, Some(fallback_rss.into()));

    let incident_rows = dyn_v(move || {
        let list = match incidents.get() {
            Some(Ok(rows)) => rows,
            _ => return empty(),
        };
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
                let id_btn = id.clone();
                let id_act = id.clone();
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
                                btn_busy_lbl(
                                    "btn xs",
                                    "Dismiss",
                                    "Dismissing…",
                                    Box::new(move || dismissing.with(|s| s.contains(&id_btn))),
                                    Box::new(move || {
                                        if dismissing.with_untracked(|s| s.contains(&id_act)) {
                                            return;
                                        }
                                        let key = id_act.clone();
                                        dismissing.update(|s| {
                                            s.insert(key.clone());
                                        });
                                        spawn_req_res(
                                            "POST",
                                            "/api/v1/assistant/incidents/dismiss".to_string(),
                                            Some(json!({ "id": key.clone() })),
                                            Box::new(move |res| {
                                                let _ = dismissing.try_update(|s| {
                                                    s.remove(&key);
                                                });
                                                match res {
                                                    Ok(_) => {
                                                        app.toast("ok", "Incident dismissed");
                                                        app.trigger_refresh();
                                                    }
                                                    Err(e) => app.toast(
                                                        "danger",
                                                        format!("Dismiss failed: {e}"),
                                                    ),
                                                }
                                            }),
                                        );
                                    }),
                                ),
                            ],
                        ),
                    ],
                )
            })
            .collect();
        el("stack", rows)
    });

    el(
        "page-wrap overview-page",
        vec![
            el(
                "workspace-heading",
                vec![
                    dyn_v(move || {
                        if welcome.get() {
                            h2_cls("workspace-title headline", vec![text("Welcome to Monarr")])
                        } else {
                            headline::view(app, queue)
                        }
                    }),
                    el(
                        "flex wrap",
                        vec![
                            dashboard.customize(),
                            btn_icon(
                                "btn home-find",
                                IconKind::Search,
                                16,
                                "Find & Add",
                                move || app.open_find_add(""),
                            ),
                        ],
                    ),
                ],
            ),
            dashboard.editor(app, welcome),
            el(
                "home-now",
                vec![
                    el("overview-attention", vec![banners, incident_rows]),
                    frames::arriving(app, attention),
                    show_if(
                        move || !welcome.get() && dashboard.shows(Widget::Calendar),
                        move || {
                            dyn_v(move || {
                                admin
                                    .pending()
                                    .unwrap_or_else(|| super::schedule::week_shelf(app))
                            })
                        },
                    ),
                ],
            ),
            inspector.on_home(app),
            dashboard.grid(move |widget| match widget {
                Widget::Resume => continue_watching(app),
                Widget::Library => library_card(app),
                Widget::Transfers => dyn_v(move || {
                    if !app.has_transfer_client() {
                        return empty();
                    }
                    let snapshot = transfers.get();
                    let (active, detail) = match snapshot {
                        None => loading_stat(),
                        Some(Err(())) => unavailable(),
                        Some(Ok((n, a))) => (count(a), format!("{} total", count(n))),
                    };
                    let mut details = vec![text_s(detail)];
                    if matches!(snapshot, Some(Ok(_))) {
                        details.push(span_dyn(
                            "home-rates",
                            Box::new(move || {
                                format!(
                                    "↓ {} · ↑ {}",
                                    fmt_speed(app.dl_rate_bps.get()),
                                    fmt_speed(app.ul_rate_bps.get())
                                )
                            }),
                        ));
                    }
                    summary_item(
                        IconKind::Pipeline,
                        widget.label(),
                        active,
                        details.into_any(),
                        "View transfers",
                        Box::new(move || {
                            open_workspace(app, Route::Pipeline(PipelineTab::Transfers))
                        }),
                    )
                }),
                Widget::Playing => show_if(move || !welcome.get(), move || now_playing(app)),
                // Shown beside what needs you, not as a tile.
                Widget::Calendar => empty(),
                Widget::Find => find_and_add(app),
                Widget::Services => el(
                    "card",
                    vec![
                        h3_t("card-title", widget.label().into()),
                        crate::shell::services::details(app),
                    ],
                ),
                Widget::Events => event_viewer(app),
            }),
            show_if(
                move || app.has_transfer_client() && attention.with(|v| i_field(v, &["total"]) > 0),
                move || {
                    dyn_v(move || {
                        admin
                            .pending()
                            .unwrap_or_else(|| super::pipeline::wall::home_wall(app))
                    })
                },
            ),
            el(
                "overview-tools",
                vec![disclosure(
                    "System health and migration checks",
                    readiness_card,
                )],
            ),
        ],
    )
}

fn loading_stat() -> (String, String) {
    ("…".into(), "Loading…".into())
}

fn unavailable() -> (String, String) {
    ("—".into(), "Data unavailable".into())
}

fn library_card(app: AppState) -> AnyView {
    let library = RwSignal::new(None::<Result<(u64, u64, u64), ()>>);
    let lib_seq = RwSignal::new(0u64);
    effect(Box::new(move || {
        let _ = app.refresh_tick.get();
        let ep = lib_seq.get_untracked().wrapping_add(1);
        lib_seq.set(ep);
        load(
            "/api/v1/library?summary=true",
            Box::new(move |res| {
                if lib_seq.try_get_untracked() != Some(ep) {
                    return;
                }
                let counts = res.and_then(|v| {
                    let total = v.get("total")?.as_u64()?;
                    if total == 0 {
                        return Some((0, 0, 0));
                    }
                    Some((total, v.get("tv")?.as_u64()?, v.get("movies")?.as_u64()?))
                });
                let _ = library.try_set(Some(counts.ok_or(())));
            }),
        );
    }));
    dyn_v(move || {
        let (titles, detail) = match library.get() {
            None => loading_stat(),
            Some(Err(())) => unavailable(),
            Some(Ok((n, t, m))) => (
                count(n),
                crate::api::sbuf!(count(t), " series · ", count(m), " movies"),
            ),
        };
        summary_item(
            IconKind::Library,
            Widget::Library.label(),
            titles,
            text_s(detail),
            "Browse library",
            Box::new(move || open_workspace(app, Route::Library(LibraryTab::All))),
        )
    })
}

fn continue_watching(app: AppState) -> AnyView {
    let resume = sig_null();
    let resume_read = RwSignal::new(0u64);
    let saved = RwSignal::new(());
    let handle = window_event_listener(
        leptos::ev::Custom::<web_sys::Event>::new("monarr-progress-saved"),
        move |_| {
            let _ = saved.try_set(());
        },
    );
    on_cleanup(move || handle.remove());

    effect(Box::new(move || {
        let _ = app.refresh_tick.get();
        saved.track();
        resume_read.update(|n| *n = n.wrapping_add(1));
        let epoch = resume_read.get_untracked();
        if !app.module_active("media-server") {
            resume.set(Value::Null);
            return;
        }
        load(
            "/media/resume",
            Box::new(move |res| {
                if resume_read.try_get_untracked() == Some(epoch) {
                    resume.set(res.unwrap_or_default());
                }
            }),
        );
    }));
    dyn_v(move || {
        if app.incognito.get() {
            return empty();
        }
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
            entries.push(
                view! {
                    <div class="resume-item">
                        <button type="button" class="resume-title" data-play="" data-file=file.clone()>
                            {icon(IconKind::Play, 18)}
                            <span><strong class="sensitive-text">{name.clone()}</strong>
                            <span class="field-hint">{format!("Resume at {position}")}</span></span>
                        </button>
                        <button type="button" class="btn sm ghost" data-play="" data-file=file data-start="beginning" aria-label=format!("Start over · {name}")>"Start over"</button>
                    </div>
                }
                .into_any(),
            );
        }
        if entries.is_empty() {
            return empty();
        }
        section(
            "home-shelf",
            vec![
                h3_t("card-title", "Continue watching".into()),
                el("resume-grid", entries),
            ],
        )
    })
}

fn now_playing(app: AppState) -> AnyView {
    let plex_sessions = RwSignal::new(None::<Result<Vec<Value>, ()>>);
    let plex_seq = RwSignal::new(0u64);
    effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        let ep = plex_seq.get_untracked().wrapping_add(1);
        plex_seq.set(ep);
        if !app.module_active("plex") {
            plex_sessions.set(None);
            return;
        }
        load(
            "/api/v1/plex/sessions",
            Box::new(move |res| {
                if plex_seq.try_get_untracked() != Some(ep) {
                    return;
                }
                let _ = plex_sessions.try_set(Some(
                    res.map(|v| arr_field(&v, &["sessions", "items"]).to_vec())
                        .ok_or(()),
                ));
            }),
        );
    }));
    dyn_v(move || {
        if !app.module_active("plex") {
            return empty();
        }
        let sessions = plex_sessions.get();
        let (playing, detail) = match sessions.as_ref() {
            None => loading_stat(),
            Some(Err(())) => unavailable(),
            Some(Ok(s)) => (s.len().to_string(), "Plex sessions".to_string()),
        };
        let mut card_kids = vec![summary_item(
            IconKind::Play,
            Widget::Playing.label(),
            playing,
            text_s(detail),
            "Open Plex",
            Box::new(move || open_workspace(app, Route::Ops(OpsTab::Plex))),
        )];
        let active = match sessions {
            Some(Ok(rows)) => rows,
            _ => Vec::new(),
        };
        if !active.is_empty() {
            let private = app.incognito.get();
            let mut list = Vec::new();
            for session in active.iter().take(3) {
                let user = s_field(session, &["user", "username"]);
                let state = match s_field(session, &["state", "player_state"]) {
                    "paused" => "Paused",
                    "playing" => "Playing",
                    "buffering" => "Buffering",
                    _ => "Active",
                };
                let label = if user.is_empty() || private {
                    state.into()
                } else {
                    format!("{user} · {state}")
                };
                list.push(div_t("subbox", label));
            }
            if active.len() > 3 {
                list.push(div_t(
                    "field-hint",
                    format!("{} more in Plex", active.len() - 3),
                ));
            }
            card_kids.push(el("stack overview-sessions", list));
        }
        card_kids.into_any()
    })
}

fn find_and_add(app: AppState) -> AnyView {
    let query = sig_str("");
    view! {
        <form class="card" on:submit=move |ev| {
            ev.prevent_default();
            app.open_find_add(query.get_untracked().trim());
        }>
            <h3 class="card-title">{Widget::Find.label()}</h3>
            <div class="flex wrap">
                <input type="search" class="f-1 sensitive-text" aria-label="Search for a title"
                    placeholder="Search for a title" on:input=move |ev| query.set(event_target_value(&ev)) />
                <button type="submit" class="btn primary">{icon(IconKind::Search, 16)} "Search"</button>
            </div>
        </form>
    }.into_any()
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
                                move || {
                                    frozen.update(|snapshot| {
                                        *snapshot = if snapshot.is_some() {
                                            None
                                        } else {
                                            Some(
                                                app.events
                                                    .get_untracked()
                                                    .into_iter()
                                                    .take(80)
                                                    .collect(),
                                            )
                                        }
                                    })
                                },
                            ),
                        ],
                    ),
                ],
            ),
            el(
                "event-feed",
                vec![dyn_v(move || {
                    let filt = ev_filter.get();
                    let list: Vec<Value> = frozen
                        .get()
                        .unwrap_or_else(|| app.events.get().into_iter().take(80).collect())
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
