use super::kit;
use super::LiveTvCtx;
use crate::api::{
    arr_field, b_field, f_field, fmt_fixed0, format_event_summary, i_field, s_field,
    short_iso_time, spawn_req_res, url_encode,
};
use crate::components::dom;
use crate::components::modals::ui_kit as k;
use crate::json_lite::{json, Value};
use crate::state::{AppState, LiveTvSubTab, OpsTab, Route};
use leptos::prelude::*;

#[inline(never)]
pub(crate) fn view(ctx: LiveTvCtx) -> AnyView {
    let app = ctx.app;
    let telemetry = dom::sig_null();
    let status_val = dom::sig_null();
    let sessions = dom::sig_vals();
    let sources = dom::sig_vals();

    let loaded_sources = dom::sig_bool(false);
    let err_msg = dom::sig_str("");
    let sync_id = dom::sig_opt_str();
    let kick_target = crate::components::dom::sig_opt_val();
    let kick_busy = dom::sig_bool(false);

    let g_tel = crate::components::dom::sig_u64(0);
    let g_ses = crate::components::dom::sig_u64(0);
    let g_src = crate::components::dom::sig_u64(0);
    let g_sta = crate::components::dom::sig_u64(0);

    k::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        let _ev = app.livetv_event_tick.get();
        err_msg.set(String::new());

        let t1 = g_tel.get_untracked().wrapping_add(1);
        g_tel.set(t1);
        kit::fetch_json_gen(
            g_tel,
            t1,
            "/api/v1/livetv/telemetry".into(),
            Box::new(move |v| {
                let _ = telemetry.try_set(v);
                ctx.mark_loaded();
            }),
            Box::new(move |st, msg| {
                if st != 503 {
                    let _ = err_msg.try_set(crate::api::sbuf!(
                        "Could not load telemetry (HTTP ",
                        st,
                        ": ",
                        msg,
                        ")"
                    ));
                }
            }),
        );

        let t2 = g_ses.get_untracked().wrapping_add(1);
        g_ses.set(t2);
        kit::fetch_json_gen(
            g_ses,
            t2,
            "/api/v1/livetv/sessions".into(),
            Box::new(move |v| {
                let _ = sessions.try_set(arr_field(&v, &["sessions", "items"]).to_vec());
            }),
            Box::new(move |st, msg| {
                if st != 503 {
                    let _ = err_msg.try_set(crate::api::sbuf!(
                        "Could not load sessions (HTTP ",
                        st,
                        ": ",
                        msg,
                        ")"
                    ));
                }
            }),
        );

        let t3 = g_src.get_untracked().wrapping_add(1);
        g_src.set(t3);
        kit::fetch_json_gen(
            g_src,
            t3,
            "/api/v1/livetv/sources".into(),
            Box::new(move |v| {
                let _ = sources.try_set(arr_field(&v, &["sources", "items"]).to_vec());
                let _ = loaded_sources.try_set(true);
            }),
            Box::new(move |st, msg| {
                let _ = loaded_sources.try_set(true);
                if st != 503 {
                    let _ = err_msg.try_set(crate::api::sbuf!(
                        "Could not load providers (HTTP ",
                        st,
                        ": ",
                        msg,
                        ")"
                    ));
                }
            }),
        );

        let t4 = g_sta.get_untracked().wrapping_add(1);
        g_sta.set(t4);
        kit::fetch_json_gen(
            g_sta,
            t4,
            "/api/v1/livetv/status".into(),
            Box::new(move |v| {
                let _ = status_val.try_set(v);
            }),
            Box::new(|_, _| {}),
        );
    }));

    let headline = k::dyn_v(Box::new(move || {
        let srcs = sources.get();
        let live = app.livetv_telemetry.get();
        let snap = telemetry.get();
        let stat = status_val.get();
        let now_s = ctx.clock_secs.get();

        if !loaded_sources.get() && srcs.is_empty() {
            return dom::h2_cls(
                "workspace-title headline",
                vec![dom::text("Checking Live TV status…")],
            );
        }
        if srcs.is_empty() {
            return dom::h2_cls(
                "workspace-title headline",
                vec![
                    dom::text("No TV provider connected yet."),
                    crate::components::dom::span_s(
                        "quiet",
                        " Add an IPTV source to unlock channels, guide, and DVR.",
                    ),
                ],
            );
        }

        let err_srcs = srcs
            .iter()
            .filter(|s| {
                b_field(s, &["enabled"])
                    && (!s_field(s, &["last_error"]).is_empty()
                        || matches!(
                            s_field(s, &["account_status"])
                                .to_ascii_lowercase()
                                .as_str(),
                            "expired" | "banned"
                        ))
            })
            .count();
        let exp_soon = srcs
            .iter()
            .filter(|s| {
                let e = i_field(s, &["account_expires_at"]);
                e > now_s && e - now_s <= 7 * 86_400
            })
            .count();
        let plex_warn = b_field(&stat, &["plex_channel_limit_warning"]);
        let faults = err_srcs + exp_soon + usize::from(plex_warn);

        let active = if !live.is_null() {
            i_field(&live, &["active_channels"])
        } else {
            i_field(&snap, &["active_channels"])
        };
        let viewers = if !live.is_null() {
            i_field(&live, &["active_clients"])
        } else {
            i_field(&snap, &["active_clients", "connected_clients"])
        };
        let ch_cnt = i_field(&stat, &["enabled_channel_count", "channel_count"]);

        let mut parts: Vec<AnyView> = Vec::new();
        if faults > 0 {
            parts.push(dom::span_t(
                "wrong-text",
                crate::api::sbuf!(
                    faults,
                    " item",
                    if faults == 1 { "" } else { "s" },
                    " need",
                    if faults == 1 { "s" } else { "" },
                    " attention."
                ),
            ));
        } else if active > 0 {
            parts.push(dom::text_s(crate::api::sbuf!(
                active,
                " live stream",
                if active == 1 { "" } else { "s" },
                " playing for ",
                viewers,
                " viewer",
                if viewers == 1 { "" } else { "s" },
                "."
            )));
        } else {
            parts.push(dom::text("All quiet."));
        }
        let sub_txt = if ch_cnt > 0 {
            crate::api::sbuf!(
                " ",
                ch_cnt,
                " channels ready across ",
                srcs.len(),
                " provider",
                if srcs.len() == 1 { "" } else { "s" },
                "."
            )
        } else {
            crate::api::sbuf!(
                " ",
                srcs.len(),
                " provider",
                if srcs.len() == 1 { "" } else { "s" },
                " connected."
            )
        };
        parts.push(dom::span_t("quiet", sub_txt));
        dom::h2_cls("workspace-title headline", parts)
    }));

    let heading = kit::view_head(
        headline,
        vec![
            k::btn(
                "btn sm",
                "Open Guide",
                Box::new(move || app.navigate(Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Guide)))),
            ),
            k::btn(
                "btn sm ghost",
                "Sources & Clients",
                Box::new(move || app.navigate(Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Endpoints)))),
            ),
        ],
    );

    let err_view = k::show_if(
        Box::new(move || !err_msg.get().is_empty()),
        Box::new(move || {
            kit::error_banner(
                err_msg.get(),
                Box::new(move || {
                    err_msg.set(String::new());
                    app.trigger_refresh();
                }),
            )
        }),
    );

    let main_body = k::dyn_v(Box::new(move || {
        let srcs = sources.get();
        if !loaded_sources.get() && srcs.is_empty() {
            return kit::loading_box("Loading Live TV status…");
        }
        if srcs.is_empty() {
            return kit::card(vec![crate::components::dom::el2("lt-day0", crate::components::dom::el3("lt-day0-steps", crate::components::dom::el2("", crate::components::dom::strong_s("1 · Connect a provider"), crate::components::dom::p_s("field-hint", "Add an Xtream Codes or M3U playlist URL. Credentials stay sealed in your vault.")), crate::components::dom::el2("", crate::components::dom::strong_s("2 · Pick channels & guide"), crate::components::dom::p_s("field-hint", "Keep your Plex lineup under 480 channels and match EPG listings automatically.")), crate::components::dom::el2("", crate::components::dom::strong_s("3 · Watch or record"), crate::components::dom::p_s("field-hint", "Stream straight from the Guide, share scoped links with TV apps, or schedule DVR."))), k::btn(
                        "btn primary",
                        "Set up a provider",
                        Box::new(move || {
                            app.navigate(Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Endpoints)))
                        }),
                    ))]);
        }

        let snap = telemetry.get();
        let live = app.livetv_telemetry.get();
        let stat = status_val.get();
        let now_s = ctx.clock_secs.get();

        // Fault attention strip (only rendered when there are real faults)
        let mut alerts: Vec<AnyView> = Vec::new();
        for s in &srcs {
            if !b_field(s, &["enabled"]) {
                continue;
            }
            let sid = s_field(s, &["id"]).to_string();
            let sname = s_field(s, &["name"]).to_string();
            let last_err = s_field(s, &["last_error"]).to_string();
            let exp_at = i_field(s, &["account_expires_at"]);
            if !last_err.is_empty() {
                let sid_s = sid.clone();
                alerts.push(dom::el_role(
                    "banner warn lt-alert-row",
                    "alert",
                    String::new(),
                    false,
                    vec![
                        crate::components::dom::el2(
                            "f-1 mw-0",
                            dom::strong_cls("sensitive-text", sname.clone()),
                            dom::span_t(
                                "field-hint sensitive-text",
                                crate::api::fmt_pre(" — ", &last_err),
                            ),
                        ),
                        k::btn(
                            "btn sm",
                            "Sync now",
                            Box::new(move || {
                                kit::run_api(
                                    app,
                                    "POST",
                                    crate::api::fmt_wrap(
                                        "/api/v1/livetv/sources/",
                                        &url_encode(&sid_s),
                                        "/sync",
                                    ),
                                    json!({}),
                                    "Provider sync finished",
                                    "Sync failed",
                                    true,
                                    None,
                                    None,
                                );
                            }),
                        ),
                    ],
                ));
            } else if exp_at > 0 && exp_at - now_s <= 7 * 86_400 {
                let msg = if exp_at <= now_s {
                    crate::api::fmt_wrap(" expired on ", &kit::fmt_epoch_date(exp_at), ".")
                } else {
                    crate::api::fmt_wrap(" expires in ", &((exp_at - now_s) / 86_400).max(1), "d.")
                };
                alerts.push(dom::el_role(
                    "banner warn lt-alert-row",
                    "alert",
                    String::new(),
                    false,
                    vec![
                        crate::components::dom::el2(
                            "f-1 mw-0",
                            dom::strong_cls("sensitive-text", sname),
                            dom::span_t("", msg),
                        ),
                        k::btn(
                            "btn sm",
                            "Manage source",
                            Box::new(move || {
                                app.navigate(Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Endpoints)));
                            }),
                        ),
                    ],
                ));
            }
        }
        if b_field(&stat, &["plex_channel_limit_warning"]) {
            alerts.push(dom::el_role(
                "banner warn lt-alert-row",
                "alert",
                String::new(),
                false,
                vec![
                    crate::components::dom::span_s("f-1", "Your enabled lineup exceeds Plex DVR's 480-channel limit. Trim channels into a dedicated profile."),
                    k::btn(
                        "btn sm",
                        "Open Profiles",
                        Box::new(move || {
                            app.navigate(Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Endpoints)));
                        }),
                    ),
                ],
            ));
        }

        // Hairline Capacity Bar
        let ach = if !live.is_null() {
            i_field(&live, &["active_channels"])
        } else {
            i_field(&snap, &["active_channels"])
        };
        let mch = i_field(&snap, &["max_active_channels"]).max(4);
        let acl = if !live.is_null() {
            i_field(&live, &["active_clients"])
        } else {
            i_field(&snap, &["active_clients", "connected_clients"])
        };
        let mcl = i_field(&snap, &["max_total_clients"]).max(16);
        let bps = if !live.is_null() {
            i_field(&live, &["total_bitrate_bps"]).max(0) as u64
        } else {
            i_field(&snap, &["total_bitrate_bps"]).max(0) as u64
        };
        let tslots: i64 = {
            let from_snap = i_field(&snap, &["total_provider_slots", "provider_slots_total"]);
            if from_snap > 0 {
                from_snap
            } else {
                srcs.iter()
                    .filter(|s| b_field(s, &["enabled"]))
                    .map(|s| i_field(s, &["max_connections"]).max(0))
                    .sum()
            }
        };
        let uslots = i_field(&snap, &["used_provider_slots", "provider_slots_used"]).max(ach);

        let ch_cls = if ach >= mch {
            "lt-metric-val wrong-text"
        } else {
            "lt-metric-val"
        };
        let slot_cls = if tslots > 0 && uslots >= tslots {
            "lt-metric-val wrong-text"
        } else {
            "lt-metric-val"
        };
        let metric_cell =
            |lbl: &'static str, vcls: &'static str, val: String, hint: &'static str| {
                crate::components::dom::el3(
                    "lt-metric",
                    dom::span_t("lt-metric-label", lbl.into()),
                    dom::strong_cls(vcls, val),
                    dom::span_t("field-hint", hint.into()),
                )
            };
        let metrics_bar = dom::el_role(
            "lt-metrics-bar",
            "",
            "Live capacity".into(),
            false,
            vec![
                metric_cell(
                    "Live channels",
                    ch_cls,
                    crate::api::sbuf!(ach, " / ", mch),
                    "Concurrent streams",
                ),
                metric_cell(
                    "Watching",
                    "lt-metric-val",
                    crate::api::sbuf!(acl, " / ", mcl),
                    "Connected players",
                ),
                metric_cell(
                    "Bitrate",
                    "lt-metric-val",
                    kit::fmt_bitrate(bps),
                    "Shared stream output",
                ),
                metric_cell(
                    "Provider slots",
                    slot_cls,
                    crate::api::sbuf!(uslots, " / ", tslots),
                    "Upstream connections",
                ),
            ],
        );

        // Active Broadcasts
        let incog = app.incognito.get();
        let sess_list: Vec<Value> = sessions
            .get()
            .into_iter()
            .filter(|s| !(incog && b_field(s, &["is_adult", "adult"])))
            .collect();
        let broadcasts_card = kit::card(vec![
            kit::section_head(
                "Active Broadcasts",
                if sess_list.is_empty() {
                    String::new()
                } else {
                    sess_list.len().to_string()
                },
                vec![],
            ),
            if sess_list.is_empty() {
                kit::empty_box(
                    "Nothing is streaming right now",
                    "Active channels, connected viewers, bitrates, and quick controls appear here when playback begins.",
                    Some(k::btn(
                        "btn sm",
                        "Browse Guide",
                        Box::new(move || app.navigate(Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Guide)))),
                    )),
                )
            } else {
                let rows = sess_list
                    .into_iter()
                    .map(|sess| render_session_row(ctx, sess, kick_target))
                    .collect();
                dom::table_view(
                    &[
                        "Channel", "State", "Viewers", "Bitrate", "Buffer", "Actions",
                    ],
                    rows,
                )
            },
        ]);

        // Providers Health
        let slot_map = arr_field(&snap, &["provider_slots", "sources"]);
        let provider_cards: Vec<AnyView> = srcs
            .into_iter()
            .map(|src| render_provider_card(app, src, slot_map, sync_id))
            .collect();
        let providers_card = kit::card(vec![
            kit::section_head(
                "Providers",
                provider_cards.len().to_string(),
                vec![k::btn(
                    "btn sm",
                    "Manage",
                    Box::new(move || {
                        app.navigate(Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Endpoints)))
                    }),
                )],
            ),
            dom::el("lt-providers-grid", provider_cards),
        ]);

        // Collapsible Live Activity Rail
        let evs: Vec<Value> = app
            .events
            .get()
            .into_iter()
            .filter(|e| s_field(e, &["type", "event_type", "kind"]).starts_with("live_tv_"))
            .take(20)
            .collect();
        let activity = dom::details_box(
            "work-disclosure lt-disclosure",
            "",
            dom::text("Recent Live TV activity"),
            vec![if evs.is_empty() {
                crate::components::dom::div_s(
                    "field-hint",
                    "No Live TV events yet in this session.",
                )
            } else {
                let rows = evs
                    .into_iter()
                    .map(|e| {
                        let (kind, ts, msg) = format_event_summary(&e);
                        let tone = if kind.contains("unavailable") || kind.contains("alert") {
                            "warn"
                        } else if kind.contains("failover") {
                            "accent"
                        } else {
                            "info"
                        };
                        crate::components::dom::el2(
                            "event-row",
                            crate::components::dom::el2(
                                "flex g-6 mw-0",
                                dom::status_badge(tone, kind.replace("live_tv_", "")),
                                dom::span_t("sensitive-text trunc", msg),
                            ),
                            dom::span_t("mono field-hint", ts),
                        )
                    })
                    .collect();
                dom::el("event-feed", rows)
            }],
        );

        let mut stack_kids = Vec::new();
        if !alerts.is_empty() {
            stack_kids.push(dom::el("stack g-8", alerts));
        }
        stack_kids.push(metrics_bar);
        stack_kids.push(broadcasts_card);
        stack_kids.push(providers_card);
        stack_kids.push(activity);
        dom::el("stack lt-view-stack", stack_kids)
    }));

    let kick_modal = k::show_if(
        Box::new(move || kick_target.get().is_some()),
        Box::new(move || {
            let kt = kick_target.get().unwrap_or(Value::Null);
            let ch_id = s_field(&kt, &["channel_id"]).to_string();
            let ch_name = s_field(&kt, &["channel_name"]).to_string();
            let cid_run = ch_id.clone();
            kit::dialog_modal(
                kick_target,
                "modal-card narrow",
                "Stop all viewers on this channel?".to_string(),
                vec![
                    kit::strong_sens(if ch_name.is_empty() {
                        ch_id.clone()
                    } else {
                        ch_name
                    }),
                    crate::components::dom::p_s(
                        "field-hint",
                        "Disconnects every active player tuned to this channel immediately.",
                    ),
                ],
                vec![
                    k::btn(
                        "btn sm ghost",
                        "Cancel",
                        Box::new(move || kick_target.set(None)),
                    ),
                    kit::btn_d(
                        "btn sm danger",
                        "Disconnect viewers".to_string(),
                        Box::new(move || kick_busy.get()),
                        Box::new(move || {
                            if kick_busy.get_untracked() || cid_run.is_empty() {
                                return;
                            }
                            kick_busy.set(true);
                            spawn_req_res(
                                "POST",
                                crate::api::fmt_wrap(
                                    "/api/v1/livetv/channels/",
                                    &url_encode(&cid_run),
                                    "/kick",
                                ),
                                Some(json!({})),
                                Box::new(move |res| {
                                    let _ = kick_busy.try_set(false);
                                    let _ = kick_target.try_set(None);
                                    match res {
                                        Ok(v) => {
                                            let cnt = i_field(&v, &["kicked_count"]);
                                            if cnt == 0 {
                                                app.toast(
                                                    "warn",
                                                    "No active viewers were connected to that channel.",
                                                );
                                            } else {
                                                app.toast(
                                                    "ok",
                                                    crate::api::fmt_wrap(
                                                        "Disconnected ",
                                                        &cnt,
                                                        " viewer(s)",
                                                    ),
                                                );
                                            }
                                            app.trigger_refresh();
                                        }
                                        Err(e) => app.toast(
                                            "danger",
                                            crate::api::fmt_pre("Could not stop viewers: ", &e),
                                        ),
                                    }
                                }),
                            );
                        }),
                    ),
                ],
            )
        }),
    );

    crate::components::dom::el4(
        "stack lt-view-stack",
        heading,
        err_view,
        main_body,
        kick_modal,
    )
}

fn render_provider_card(
    app: AppState,
    src: Value,
    slot_map: &[Value],
    sync_id: RwSignal<Option<String>>,
) -> AnyView {
    let id = s_field(&src, &["id"]).to_string();
    let id_sync = id.clone();
    let id_cmp = id.clone();
    let name = s_field(&src, &["name"]).to_string();
    let kind = s_field(&src, &["kind"]).to_ascii_uppercase();
    let host = s_field(&src, &["host_hint"]).to_string();
    let enabled = b_field(&src, &["enabled"]);
    let max_conn = i_field(&src, &["max_connections"]).max(1);
    let up_max = i_field(&src, &["upstream_max_conns"]);
    let streams = i_field(&src, &["last_sync_streams"]);
    let exp_at = i_field(&src, &["account_expires_at"]);
    let acc_status = s_field(&src, &["account_status"]).to_string();
    let last_err = s_field(&src, &["last_error"]).to_string();
    let last_sync = short_iso_time(s_field(&src, &["last_sync_at"]));

    let used = slot_map
        .iter()
        .find(|s| s_field(s, &["source_id", "id"]) == id)
        .map(|s| i_field(s, &["active", "used", "in_use"]).max(0))
        .unwrap_or(0);
    let pct = ((used as f64 / max_conn as f64) * 100.0).clamp(0.0, 100.0);
    let bar_tone = if pct >= 95.0 {
        "danger"
    } else if pct >= 75.0 {
        "warn"
    } else {
        "accent"
    };
    let (exp_tone, exp_lbl) = kit::expiry_badge(exp_at);
    let health_tone = if !enabled {
        "info"
    } else if !last_err.is_empty()
        || matches!(
            acc_status.to_ascii_lowercase().as_str(),
            "expired" | "banned"
        )
    {
        "danger"
    } else {
        "ok"
    };
    let health_lbl = if !enabled {
        "Disabled".to_string()
    } else if !last_err.is_empty() {
        "Error".to_string()
    } else if !acc_status.is_empty() {
        acc_status
    } else {
        "Ready".to_string()
    };

    let slot_txt = if up_max > 0 {
        crate::api::sbuf!(used, " / ", max_conn, " (max ", up_max, ")")
    } else {
        crate::api::sbuf!(used, " / ", max_conn)
    };
    let sync_txt = if last_sync.is_empty() {
        crate::api::fmt_suf(&streams, " streams · not synced yet")
    } else {
        crate::api::sbuf!(streams, " streams · synced ", last_sync)
    };

    let mut kids = vec![
        crate::components::dom::el2(
            "lt-provider-head",
            crate::components::dom::el2(
                "flex g-6 mw-0",
                dom::strong_cls("trunc sensitive-text", name),
                dom::span_t("badge mono", kind),
            ),
            dom::status_badge(health_tone, health_lbl),
        ),
        crate::components::dom::el2(
            "lt-provider-head",
            dom::span_t(
                "sensitive-text field-hint mono trunc",
                if host.is_empty() {
                    "Vault sealed".to_string()
                } else {
                    host
                },
            ),
            dom::status_badge(exp_tone, exp_lbl),
        ),
        crate::components::dom::el2(
            "stack g-4",
            crate::components::dom::el2(
                "lt-provider-head",
                crate::components::dom::span_s("field-hint", "Connections"),
                dom::span_t("mono field-hint", slot_txt),
            ),
            kit::progress_meter(pct, bar_tone, "Provider connection usage"),
        ),
        crate::components::dom::el2(
            "lt-provider-head",
            dom::span_t("field-hint lt-tabular", sync_txt),
            kit::btn_d(
                "btn xs",
                "Sync".to_string(),
                Box::new(move || sync_id.get().as_deref() == Some(id_cmp.as_str())),
                Box::new(move || {
                    let sid = id_sync.clone();
                    sync_id.set(Some(sid.clone()));
                    kit::run_api(
                        app,
                        "POST",
                        crate::api::fmt_wrap("/api/v1/livetv/sources/", &url_encode(&sid), "/sync"),
                        json!({}),
                        "Provider synced",
                        "Sync failed",
                        true,
                        None,
                        Some(Box::new(move || {
                            let _ = sync_id.try_set(None);
                        })),
                    );
                }),
            ),
        ),
    ];
    if !last_err.is_empty() {
        kids.push(dom::div_t("lt-err-text sensitive-text", last_err));
    }
    dom::el("lt-provider-tile", kids)
}

fn render_session_row(
    ctx: LiveTvCtx,
    sess: Value,
    kick_target: RwSignal<Option<Value>>,
) -> AnyView {
    let app = ctx.app;
    let ch_id = s_field(&sess, &["channel_id", "id"]).to_string();
    let ch_name = s_field(&sess, &["channel_name", "name"]).to_string();
    let display_name = if ch_name.is_empty() {
        ch_id.clone()
    } else {
        ch_name
    };
    let logo = s_field(&sess, &["logo_signed_path"]);
    let stream_lbl = s_field(&sess, &["stream_name", "active_stream_id", "stream_id"]).to_string();
    let state_lbl = s_field(&sess, &["state", "status"]).to_string();
    let viewers = i_field(&sess, &["client_count", "viewers"]);
    let bps = i_field(&sess, &["bitrate_bps"]).max(0) as u64;
    let buf_pct = f_field(&sess, &["buffer_fill_pct", "buffer_pct"]).clamp(0.0, 100.0);
    let failovers = i_field(&sess, &["failover_count", "failovers"]);
    let clients = arr_field(&sess, &["clients"]).to_vec();

    let ch_watch = ch_id.clone();
    let title_watch = display_name.clone();
    let ch_failover = ch_id.clone();
    let ch_reconnect = ch_id.clone();
    let ch_kick = ch_id;
    let name_kick = display_name.clone();

    let (state_tone, state_text) = match state_lbl.to_ascii_lowercase().as_str() {
        "streaming" | "active" | "" => ("ok", "Live"),
        "failing_over" => ("warn", "Switching"),
        "connecting" | "draining" => ("warn", "Connecting"),
        "exhausted" | "error" => ("danger", "Error"),
        _ => ("info", state_lbl.as_str()),
    };

    let mut ch_cell = vec![crate::components::dom::el2(
        "lt-ch-cell",
        kit::channel_avatar(&display_name, logo, "sm"),
        crate::components::dom::el2(
            "mw-0",
            kit::strong_sens(display_name),
            if failovers > 0 {
                dom::span_t(
                    "field-hint",
                    crate::api::fmt_suf(&failovers, " failover(s)"),
                )
            } else {
                dom::empty()
            },
        ),
    )];
    if !clients.is_empty() {
        let chips: Vec<AnyView> = clients
            .into_iter()
            .map(|cl| {
                let cid = s_field(&cl, &["session_id", "client_session_id", "id"]).to_string();
                let cip = s_field(&cl, &["client_ip", "ip", "remote_ip"]).to_string();
                let cname = s_field(&cl, &["client_name", "username", "token_prefix"]).to_string();
                let lbl = if !cname.is_empty() && !cip.is_empty() {
                    crate::api::sbuf!(cname, " (", cip, ")")
                } else if !cname.is_empty() {
                    cname
                } else if !cip.is_empty() {
                    cip
                } else {
                    cid.clone()
                };
                let cid_k = cid;
                let lbl_k = lbl.clone();
                dom::btn_kids(
                    "chip",
                    "Disconnect this viewer".into(),
                    String::new(),
                    Box::new(move || {
                        kit::ask_danger(
                            app,
                            "Disconnect viewer?",
                            lbl_k.clone(),
                            "Disconnects this player immediately without stopping other viewers."
                                .to_string(),
                            "Disconnect",
                            crate::api::fmt_wrap(
                                "/api/v1/livetv/sessions/",
                                &url_encode(&cid_k),
                                "/kick",
                            ),
                            "POST",
                            json!({}),
                            "Viewer disconnected",
                        );
                    }),
                    vec![
                        dom::span_t("sensitive-text", lbl),
                        crate::components::dom::span_s("", " ×"),
                    ],
                )
            })
            .collect();
        ch_cell.push(dom::el("flex wrap g-4 lt-client-chips", chips));
    }

    dom::tr_cells(vec![
        dom::td_v("", dom::el("stack g-4", ch_cell)),
        dom::td_v(
            "",
            crate::components::dom::el2(
                "stack g-2",
                dom::status_badge(state_tone, state_text.to_string()),
                dom::span_t("sensitive-text field-hint mono trunc", stream_lbl),
            ),
        ),
        dom::td_t("mono", viewers.to_string()),
        dom::td_t("mono", kit::fmt_bitrate(bps)),
        dom::td_v(
            "",
            crate::components::dom::el2(
                "lt-buf-cell",
                kit::progress_meter(buf_pct, "accent", "Stream buffer"),
                dom::span_t(
                    "field-hint mono",
                    crate::api::fmt_suf(&fmt_fixed0(buf_pct), "%"),
                ),
            ),
        ),
        dom::td_v(
            "",
            crate::components::dom::el4(
                "flex wrap g-4",
                k::btn(
                    "btn xs",
                    "Play live",
                    Box::new(move || {
                        ctx.watch_target.set(Some(json!({
                            "scope": "channel",
                            "id": ch_watch,
                            "title": title_watch,
                        })));
                    }),
                ),
                k::btn(
                    "btn xs",
                    "Failover",
                    Box::new(move || {
                        kit::run_api(
                            app,
                            "POST",
                            crate::api::fmt_wrap(
                                "/api/v1/livetv/channels/",
                                &url_encode(&ch_failover),
                                "/failover",
                            ),
                            json!({}),
                            "Switched to backup stream",
                            "Failover failed",
                            true,
                            None,
                            None,
                        );
                    }),
                ),
                k::btn(
                    "btn xs",
                    "Reconnect",
                    Box::new(move || {
                        kit::run_api(
                            app,
                            "POST",
                            crate::api::fmt_wrap(
                                "/api/v1/livetv/channels/",
                                &url_encode(&ch_reconnect),
                                "/reconnect",
                            ),
                            json!({}),
                            "Reconnecting stream",
                            "Reconnect failed",
                            true,
                            None,
                            None,
                        );
                    }),
                ),
                k::btn(
                    "btn xs danger",
                    "Stop",
                    Box::new(move || {
                        kick_target.set(Some(json!({
                            "channel_id": ch_kick,
                            "channel_name": name_kick,
                        })));
                    }),
                ),
            ),
        ),
    ])
}
