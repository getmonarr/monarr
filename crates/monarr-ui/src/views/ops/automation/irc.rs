use super::{
    format_time_badge, format_tracker_label, merge_networks, open_confirm, sort_transcript_keys,
    stat_strip, IrcState,
};
use crate::api::{
    arr_field, b_field, fmt_bytes, i_field, s_field, short_iso_time, spawn_req_res, url_encode,
};
use crate::components::dom as d;
use crate::json_lite::{json, Value};
use leptos::prelude::*;
use std::collections::{BTreeMap, HashSet};

fn format_channel_chip_label(key: &str, count: usize) -> String {
    if let Some((net, chan)) = key.split_once(':') {
        let net_disp = format_tracker_label(net);
        let chan_disp = if chan.trim_start_matches('#').len() <= 4 {
            chan.to_ascii_uppercase()
        } else {
            chan.to_string()
        };
        crate::api::sbuf!(net_disp, ":", chan_disp, " (", count, ")")
    } else {
        crate::api::sbuf!(key, " (", count, ")")
    }
}

fn format_transcript_lines(lines: &[Value], query: &str) -> (String, usize) {
    if lines.is_empty() {
        return ("No lines captured for this channel yet.".to_string(), 0);
    }
    let q = query.trim().to_ascii_lowercase();
    let mut rendered = Vec::new();
    for line in lines {
        let sender = s_field(line, &["sender"]);
        let text = s_field(line, &["text"]);
        if !q.is_empty()
            && !sender.to_ascii_lowercase().contains(&q)
            && !text.to_ascii_lowercase().contains(&q)
        {
            continue;
        }
        let ts = short_iso_time(s_field(line, &["at"]));
        let kind = s_field(line, &["kind"]);
        let is_self = b_field(line, &["is_self"]);
        let tag = if kind == "kill_switch" {
            " [KILL-SWITCH]"
        } else if is_self {
            " [SELF]"
        } else {
            ""
        };
        if ts.is_empty() {
            rendered.push(crate::api::sbuf!("<", sender, ">", tag, " ", text));
        } else {
            rendered.push(crate::api::sbuf!(
                "[", ts, "] <", sender, ">", tag, " ", text
            ));
        }
    }
    let count = rendered.len();
    if count == 0 {
        return ("No transcript lines match your filter.".to_string(), 0);
    }
    (rendered.join("\n"), count)
}

fn merge_announces(db_rows: &[Value], live_rows: &[Value]) -> Vec<Value> {
    let mut merged = Vec::with_capacity(db_rows.len() + live_rows.len());
    let mut seen: HashSet<(String, String)> = HashSet::new();

    for row in db_rows {
        let tracker = s_field(row, &["tracker_key", "tracker"]).to_ascii_lowercase();
        let title = s_field(row, &["title"]).to_string();
        seen.insert((tracker, title));
        merged.push(row.clone());
    }
    for row in live_rows {
        let tracker = s_field(row, &["tracker", "tracker_key"]).to_ascii_lowercase();
        let title = s_field(row, &["title"]).to_string();
        if seen.insert((tracker, title)) {
            merged.push(row.clone());
        }
    }
    merged
}

fn announce_decision_meta(decision: &str) -> (&'static str, &'static str, bool) {
    match decision.trim().to_ascii_lowercase().as_str() {
        "matched" | "snatched" | "accepted" | "grabbed" => ("ok", "Matched", false),
        "rejected" | "filtered" | "skipped" => ("warn", "Rejected", true),
        "listen_only" | "observed" => ("info", "Observed", false),
        "error" | "failed" => ("danger", "Error", true),
        _ => ("info", "Observed", false),
    }
}

fn filter_announces(all_ann: &[Value], df: &str, q: &str) -> Vec<Value> {
    all_ann
        .iter()
        .filter(|ann| {
            if df != "all" {
                let dec = s_field(ann, &["decision"]).to_ascii_lowercase();
                let ok = match df {
                    "matched" => matches!(
                        dec.as_str(),
                        "matched" | "snatched" | "accepted" | "grabbed"
                    ),
                    "rejected" => matches!(dec.as_str(), "rejected" | "filtered" | "skipped"),
                    "observed" => matches!(dec.as_str(), "" | "listen_only" | "observed"),
                    _ => true,
                };
                if !ok {
                    return false;
                }
            }
            if q.is_empty() {
                return true;
            }
            let title = s_field(ann, &["title"]).to_ascii_lowercase();
            let tracker = s_field(ann, &["tracker_key", "tracker"]).to_ascii_lowercase();
            let cat = s_field(ann, &["category"]).to_ascii_lowercase();
            let reason = s_field(ann, &["rejection_reason"]).to_ascii_lowercase();
            let flt = s_field(ann, &["matched_filter_name"]).to_ascii_lowercase();
            title.contains(q)
                || tracker.contains(q)
                || cat.contains(q)
                || reason.contains(q)
                || flt.contains(q)
        })
        .cloned()
        .collect()
}

pub(super) fn render(s: IrcState) -> AnyView {
    let IrcState {
        app,
        racer_st,
        racer_announces,
        racer_stats,
        racer_networks,
        networks_loaded,
        racer_filters,
        irc_search,
        irc_decision_filter,
        selected_announce_id,
        selected_channel,
        transcript_filter,
        replaying_id,
        reconnecting_net,
        toggling_mode,
        filter_form_open,
        filter_test_open,
        busy_filter_id,
    } = s;

    let edit = d::sig_opt_val();
    let tools_open = d::sig_bool(false);
    let module_banner = d::dyn_v_boxed(Box::new(move || {
        let modules = app.modules.get();
        if modules.is_empty() || app.module_active("racer") {
            return d::empty();
        }
        if !app.is_module_compiled("racer") {
            return d::el_role(
                "ops-callout warn",
                "alert",
                String::new(),
                false,
                vec![d::el2(
                    "stack g-4 f-280 mw-0",
                    d::strong_s("IRC Announcer is unavailable in this build"),
                    d::div_s(
                        "field-hint",
                        "To watch for new releases in your tracker’s IRC chat, install a Monarr build with the racer feature.",
                    ),
                )],
            );
        }
        let module = modules
            .iter()
            .find(|m| s_field(m, &["id", "name"]).eq_ignore_ascii_case("racer"));
        let name = module
            .map(|m| s_field(m, &["display_name"]))
            .filter(|s| !s.is_empty())
            .unwrap_or("racer");
        let action = if module.is_some_and(|m| m["enabled"].as_bool() == Some(false)) {
            "Enable “"
        } else {
            "Check “"
        };
        d::el_role(
            "ops-callout info",
            "status",
            String::new(),
            false,
            vec![
                d::el3(
                    "stack g-4 f-280 mw-0",
                    d::strong_s("Watch for new releases"),
                    d::div_s(
                        "field-hint",
                        "If your tracker announces releases in IRC chat, Monarr can match them to your download filters.",
                    ),
                    d::div_t("field-hint", crate::api::fmt_wrap(action, name, "” in Setup.")),
                ),
                d::btn("btn sm primary", "Open module in Setup", move || {
                    app.open_modules("racer")
                }),
            ],
        )
    }));

    // Compact Mode & Telemetry Control Bar (blue reserved for interactive toggle)
    let mode_bar = d::dyn_v_boxed(Box::new(move || {
        let st = racer_st.get();
        let mod_on = st
            .get("module_enabled")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| app.module_active("racer"));
        let listen_only = b_field(&st, &["listen_only"]);
        let global_ks = b_field(&st, &["kill_switched"]);
        let net_ks = st
            .get("network_kill_switches")
            .and_then(Value::as_object)
            .map_or(0, |m| m.len());
        let filter_err = !s_field(&st, &["filter_error"]).trim().is_empty();
        let filter_cnt = {
            let fc = i_field(&st, &["filter_count"]);
            if fc > 0 {
                fc as usize
            } else {
                racer_filters.get().len()
            }
        };
        let merged = merge_networks(&st, &racer_networks.get());
        let enabled_nets = merged.iter().filter(|n| n.enabled).count();
        let connected_nets = merged.iter().filter(|n| n.enabled && n.connected).count();
        let total_24h = i_field(&racer_stats.get(), &["total_24h"]).max(0);
        let offline = enabled_nets.saturating_sub(connected_nets);

        let st_loaded = !st.is_null();
        let disabled_mode = !mod_on || !st_loaded || toggling_mode.get();

        let mode_switch = d::el_role(
            "segmented",
            "group",
            "IRC download mode".to_string(),
            false,
            vec![
                d::btn_dyn_boxed(
                    Box::new(move || {
                        if listen_only {
                            "seg-btn active"
                        } else {
                            "seg-btn"
                        }
                    }),
                    Box::new(move || disabled_mode || listen_only),
                    Box::new(|| "Listen only".to_string()),
                    Box::new(move || {
                        let _ = toggling_mode.try_set(true);
                        spawn_req_res(
                            "PATCH",
                            "/api/v1/racer/settings".to_string(),
                            Some(json!({ "listen_only": true })),
                            Box::new(move |res| {
                                let _ = toggling_mode.try_set(false);
                                match res {
                                    Ok(_) => {
                                        app.toast("ok", "Switched IRC announcer to Listen only");
                                        app.trigger_refresh();
                                    }
                                    Err(e) => app.toast(
                                        "danger",
                                        crate::api::fmt_pre("Mode change failed: ", &e),
                                    ),
                                }
                            }),
                        );
                    }),
                ),
                d::btn_dyn_boxed(
                    Box::new(move || {
                        if !listen_only && mod_on && st_loaded {
                            "seg-btn active"
                        } else {
                            "seg-btn"
                        }
                    }),
                    Box::new(move || disabled_mode || !listen_only),
                    Box::new(|| "Auto-download".to_string()),
                    Box::new(move || {
                        let scope_desc = if filter_cnt == 0 {
                            "Without custom filters, matching releases for monitored titles in your library can start downloading automatically."
                                .to_string()
                        } else {
                            crate::api::fmt_suf(
                                &filter_cnt,
                                " custom filters will process new announcements and may start downloads.",
                            )
                        };
                        open_confirm(
                            app,
                            (
                                "Enable IRC Auto-download?",
                                "This changes how Monarr handles releases on all connected IRC networks.",
                                &scope_desc,
                                "Enable Auto-download",
                            ),
                            Some(
                                "I understand matching announcements can start downloads.",
                            ),
                            (
                                "PATCH",
                                "/api/v1/racer/settings".to_string(),
                                json!({ "listen_only": false }),
                            ),
                            "IRC Auto-download enabled",
                        );
                    }),
                ),
            ],
        );

        let guard_txt = if global_ks {
            "Blocked"
        } else if net_ks > 0 {
            "Network blocked"
        } else if !mod_on || !st_loaded {
            "Standby"
        } else {
            "On"
        };
        let matching_txt = if filter_err {
            "Compile error".to_string()
        } else if filter_cnt == 0 {
            "Monitored titles".to_string()
        } else {
            crate::api::fmt_suf(
                &filter_cnt,
                if filter_cnt == 1 {
                    " filter"
                } else {
                    " filters"
                },
            )
        };

        let mut stats = vec![];
        if enabled_nets > 0 {
            stats.push((
                "Networks",
                crate::api::sbuf!(connected_nets, "/", enabled_nets),
                offline > 0,
            ));
        }
        stats.push(("Matching", matching_txt, filter_err));
        if total_24h > 0 {
            stats.push(("Last 24 hours", total_24h.to_string(), false));
        }
        if enabled_nets > 0 || global_ks || net_ks > 0 {
            stats.push((
                "Message safety",
                guard_txt.to_string(),
                global_ks || net_ks > 0,
            ));
        }
        crate::components::dom::el2(
            "auto-irc-bar",
            crate::components::dom::el2(
                "flex wrap g-8",
                crate::components::dom::span_s("field-label", "Mode"),
                mode_switch,
            ),
            stat_strip(stats),
        )
    }));

    // Left Column: Hairline-divided Live Announce Ledger
    let announces_head = d::dyn_v_boxed(Box::new(move || {
        let st = racer_st.get();
        let all_ann = merge_announces(
            &racer_announces.get(),
            arr_field(&st, &["recent_announces"]),
        );
        let q = irc_search.get().trim().to_ascii_lowercase();
        let df = irc_decision_filter.get();
        let filtered_len = filter_announces(&all_ann, &df, &q).len();
        let stats = racer_stats.get();
        let by_dec = stats.get("by_decision");
        let m24 = by_dec.map_or(0, |d| i_field(d, &["matched", "snatched"]));
        let r24 = by_dec.map_or(0, |d| i_field(d, &["rejected", "filtered"]));
        let sub = if m24 > 0 || r24 > 0 {
            crate::api::sbuf!(
                "Showing ",
                filtered_len,
                " of ",
                all_ann.len(),
                " · 24h: ",
                m24,
                " matched, ",
                r24,
                " rejected"
            )
        } else {
            crate::api::sbuf!("Showing ", filtered_len, " of ", all_ann.len())
        };

        crate::components::dom::el1(
            "auto-ledger-head",
            crate::components::dom::el2(
                "mw-0 f-1",
                crate::components::dom::h3_s("card-title", "Release announcements"),
                if all_ann.is_empty() {
                    d::empty()
                } else {
                    d::div_t("card-sub", sub)
                },
            ),
        )
    }));

    let decision_chips: Vec<AnyView> = [
        ("all", "All"),
        ("matched", "Matched"),
        ("rejected", "Rejected"),
        ("observed", "Observed"),
    ]
    .into_iter()
    .map(|(key, lbl)| {
        d::chip_btn_dyn(
            Box::new(move || irc_decision_filter.get() == key),
            Box::new(move || lbl.to_string()),
            Box::new(move || irc_decision_filter.set(key.to_string())),
        )
    })
    .collect();

    let announces_filter_bar = crate::components::dom::el2(
        "auto-filter-bar",
        d::el("chip-bar", decision_chips),
        crate::components::dom::el2(
            "flex g-6 auto-search-wrap",
            d::input_aria(
                "search",
                "f-1 mw-0",
                "Filter release, tracker, reason…",
                "Filter announces",
                irc_search,
                None,
            ),
            d::show_if_boxed(
                Box::new(move || !irc_search.get().is_empty()),
                Box::new(move || {
                    d::btn("btn xs ghost", "Clear", move || {
                        irc_search.set(String::new())
                    })
                }),
            ),
        ),
    );

    let announces_list = d::dyn_v_boxed(Box::new(move || {
        let st = racer_st.get();
        let all_ann = merge_announces(
            &racer_announces.get(),
            arr_field(&st, &["recent_announces"]),
        );
        let q = irc_search.get().trim().to_ascii_lowercase();
        let df = irc_decision_filter.get();
        let filtered = filter_announces(&all_ann, &df, &q);

        if all_ann.is_empty() {
            return crate::components::dom::el1("auto-ledger-empty", d::empty_state(
                    "No release announcements yet",
                    "Incoming releases from joined announce channels will appear here automatically.",
                ));
        }
        if filtered.is_empty() {
            return crate::components::dom::el1(
                "auto-ledger-empty",
                d::empty_state(
                    "No announcements match your filter",
                    "Clear the search query or switch back to All.",
                ),
            );
        }

        let rows: Vec<AnyView> = filtered
            .into_iter()
            .enumerate()
            .map(|(idx, ann)| {
                let id = s_field(&ann, &["id"]).to_string();
                let row_key = if id.is_empty() {
                    crate::api::sbuf!("live-", idx, "-", s_field(&ann, &["title"]))
                } else {
                    id.clone()
                };
                let rk_open = row_key.clone();
                let rk_clk = row_key;
                let tracker = s_field(&ann, &["tracker_key", "tracker"]).to_string();
                let title = s_field(&ann, &["title"]).to_string();
                let channel = s_field(&ann, &["channel"]).to_string();
                let sender = s_field(&ann, &["sender"]).to_string();
                let category = s_field(&ann, &["category"]).to_string();
                let decision = s_field(&ann, &["decision"]).to_string();
                let rej = s_field(&ann, &["rejection_reason"]).to_string();
                let filter_name = s_field(&ann, &["matched_filter_name"]).to_string();
                let locator = s_field(&ann, &["download_locator", "download_url"]).to_string();
                let actions = arr_field(&ann, &["action_summary"]).to_vec();
                let raw_at = s_field(&ann, &["created_at", "at"]).to_string();
                let (time_lbl, time_tip) = format_time_badge(&raw_at);
                let size_bytes = i_field(&ann, &["size_bytes"]).max(0) as u64;
                let is_fl = b_field(&ann, &["is_freeleech"]);
                let (dec_tone, dec_lbl, is_fault) = announce_decision_meta(&decision);
                let is_open = selected_announce_id.get().as_deref() == Some(rk_open.as_str());

                let mut right_items = Vec::new();
                if !time_lbl.is_empty() {
                    right_items.push(super::super::span_safe_title(
                        app,
                        "mono field-hint auto-row-time",
                        time_tip,
                        time_lbl,
                    ));
                }
                if !id.is_empty() {
                    let id_d = id.clone();
                    let id_c = id;
                    right_items.push(d::btn_busy_lbl(
                        "btn xs",
                        "Replay",
                        "Replaying…",
                        Box::new(move || replaying_id.get().as_deref() == Some(id_d.as_str())),
                        Box::new(move || {
                            let rid = id_c.clone();
                            let _ = replaying_id.try_set(Some(rid.clone()));
                            spawn_req_res(
                                "POST",
                                crate::api::fmt_wrap(
                                    "/api/v1/racer/announces/",
                                    &url_encode(&rid),
                                    "/replay",
                                ),
                                Some(json!({})),
                                Box::new(move |res| {
                                    let _ = replaying_id.try_set(None);
                                    match res {
                                        Ok(v) => {
                                            let matched = b_field(&v, &["matched"]);
                                            app.toast(
                                                if matched { "ok" } else { "info" },
                                                if matched {
                                                    "Announce replayed — filter matched"
                                                } else {
                                                    "Announce replayed — no filter matched"
                                                },
                                            );
                                            app.trigger_refresh();
                                        }
                                        Err(e) => app.toast(
                                            "danger",
                                            crate::api::fmt_pre("Replay failed: ", &e),
                                        ),
                                    }
                                }),
                            );
                        }),
                    ));
                }

                let mut meta_parts: Vec<AnyView> = vec![
                    d::status_badge(dec_tone, dec_lbl.to_string()),
                    d::span_t("mono sensitive-text", format_tracker_label(&tracker)),
                ];
                if size_bytes > 0 {
                    meta_parts.push(d::span_t("mono", fmt_bytes(size_bytes)));
                }
                if is_fl {
                    meta_parts.push(crate::components::dom::span_s("auto-meta-tag", "Freeleech"));
                }
                if !category.is_empty() {
                    meta_parts.push(d::span_t("sensitive-text", category));
                }
                if !channel.is_empty() {
                    meta_parts.push(d::span_t("mono sensitive-text", channel.clone()));
                }
                if !filter_name.is_empty() {
                    meta_parts.push(d::span_t(
                        "sensitive-text",
                        crate::api::fmt_pre("Filter: ", &filter_name),
                    ));
                } else if dec_tone == "ok" {
                    meta_parts.push(crate::components::dom::span_s("", "Catalog match"));
                }
                if !rej.is_empty() {
                    meta_parts.push(d::span_t(
                        if is_fault {
                            "sensitive-text wrong-text"
                        } else {
                            "sensitive-text"
                        },
                        rej.clone(),
                    ));
                }

                let title_disp = title.clone();
                let title_btn = view! {
                    <button
                        type="button"
                        class="auto-row-title sensitive-text"
                        aria-expanded=if is_open { "true" } else { "false" }
                        on:click=move |_| {
                            let cur = selected_announce_id.get_untracked();
                            if cur.as_deref() == Some(rk_clk.as_str()) {
                                selected_announce_id.set(None);
                            } else {
                                selected_announce_id.set(Some(rk_clk.clone()));
                            }
                        }
                    >{title_disp}</button>
                }
                .into_any();

                let mut row_kids = vec![
                    crate::components::dom::el2(
                        "auto-row-top",
                        title_btn,
                        d::el("auto-row-actions", right_items),
                    ),
                    d::el("auto-row-meta", meta_parts),
                ];

                if is_open {
                    let mut detail_kids = vec![d::div_t("mono sensitive-text fs-12", title)];
                    let mut kv = Vec::new();
                    if !sender.is_empty() {
                        kv.push(crate::api::fmt_pre("Sender: ", &sender));
                    }
                    if !channel.is_empty() {
                        kv.push(crate::api::fmt_pre("Channel: ", &channel));
                    }
                    if !locator.is_empty() {
                        kv.push(crate::api::fmt_pre("Locator: ", &locator));
                    }
                    if !kv.is_empty() {
                        detail_kids
                            .push(d::div_t("field-hint mono sensitive-text", kv.join(" · ")));
                    }
                    if !rej.is_empty() {
                        detail_kids.push(d::div_t(
                            "field-hint sensitive-text wrong-text",
                            crate::api::fmt_pre("Reason: ", &rej),
                        ));
                    }
                    if !actions.is_empty() {
                        let act_views: Vec<AnyView> = actions
                            .into_iter()
                            .map(|a| {
                                let at = s_field(&a, &["action_type"]).to_string();
                                let st_a = s_field(&a, &["status"]).to_string();
                                let ms = i_field(&a, &["latency_ms"]);
                                let det = s_field(&a, &["detail"]).to_string();
                                let line = if det.is_empty() {
                                    crate::api::sbuf!(at, ": ", st_a, " (", ms, " ms)")
                                } else {
                                    crate::api::sbuf!(at, ": ", st_a, " (", ms, " ms) — ", det)
                                };
                                d::div_t("mono fs-12 sensitive-text", line)
                            })
                            .collect();
                        detail_kids.push(d::el("stack g-4", act_views));
                    }
                    row_kids.push(d::el("auto-row-detail", detail_kids));
                }

                d::el(
                    if is_fault {
                        "auto-announce-row fault"
                    } else {
                        "auto-announce-row"
                    },
                    row_kids,
                )
            })
            .collect();

        d::el("auto-ledger-list", rows)
    }));

    let left_card = crate::components::dom::el3(
        "card auto-ledger",
        announces_head,
        d::hide_when(
            Box::new(move || {
                racer_announces.with(Vec::is_empty)
                    && racer_st.with(|st| arr_field(st, &["recent_announces"]).is_empty())
                    && irc_search.get().is_empty()
            }),
            announces_filter_bar,
        ),
        announces_list,
    );

    // Right Rail #1 (TOP): IRC Networks
    let networks_card = d::dyn_v_boxed(Box::new(move || {
        let rows = merge_networks(&racer_st.get(), &racer_networks.get());
        let connected = rows.iter().filter(|n| n.enabled && n.connected).count();
        let enabled = rows.iter().filter(|n| n.enabled).count();

        let body = if rows.is_empty() {
            crate::components::dom::div_s(
                "field-hint",
                "Add a network here to receive release announcements.",
            )
        } else {
            let items: Vec<AnyView> = rows
                .into_iter()
                .map(|net| {
                    let ks = net.kill_switched;
                    let en = net.enabled;
                    let conn = net.connected;
                    let is_fault = ks || (en && !conn);
                    let (tone, st_lbl) = if ks {
                        ("danger", "Safety stop")
                    } else if !en {
                        ("info", "Paused")
                    } else if conn {
                        ("ok", "Connected")
                    } else {
                        ("warn", "Disconnected")
                    };

                    let target_id = if net.id.is_empty() {
                        net.name.clone()
                    } else {
                        net.id
                    };
                    let editable = racer_networks.with(|ns| ns.iter().find(|n| s_field(n,&["id"])==target_id && super::network::editable(n)).cloned());
                    let tid_btn = target_id.clone();
                    let tid_dis = target_id.clone();
                    let tid_txt = target_id;
                    let name_modal = net.name.clone();

                    let reconnect_btn = d::btn_busy_dis(
                        if ks {
                            "btn xs warning"
                        } else if is_fault {
                            "btn xs primary"
                        } else {
                            "btn xs"
                        },
                        if ks { "Review and reconnect" } else { "Reconnect" },
                        "Reconnecting…",
                        Box::new(move || {
                            reconnecting_net.get().as_deref() == Some(tid_txt.as_str())
                        }),
                        Box::new(move || {
                            !en || reconnecting_net.get().as_deref() == Some(tid_dis.as_str())
                        }),
                        Box::new(move || {
                            let nid = tid_btn.clone();
                            if ks {
                                open_confirm(
                                    app,
                                    (
                                        &crate::api::fmt_pre(
                                            "Acknowledge kill-switch & reconnect — ",
                                            &name_modal,
                                        ),
                                        "Clears per-network kill-switch and reconnects IRC supervisor",
                                        "Only reconnect after verifying outbound guard rules are safe.",
                                        "Review and reconnect",
                                    ),
                                    None,
                                    (
                                        "POST",
                                        crate::api::fmt_wrap(
                                            "/api/v1/racer/networks/",
                                            &url_encode(&nid),
                                            "/reconnect",
                                        ),
                                        json!({ "ack_kill_switch": true }),
                                    ),
                                    &crate::api::fmt_pre("Reconnected ", &name_modal),
                                );
                                return;
                            }
                            let _ = reconnecting_net.try_set(Some(nid.clone()));
                            spawn_req_res(
                                "POST",
                                crate::api::fmt_wrap(
                                    "/api/v1/racer/networks/",
                                    &url_encode(&nid),
                                    "/reconnect",
                                ),
                                Some(json!({ "ack_kill_switch": false })),
                                Box::new(move |res| {
                                    let _ = reconnecting_net.try_set(None);
                                    match res {
                                        Ok(_) => {
                                            app.toast("ok", "Network reconnect queued");
                                            app.trigger_refresh();
                                        }
                                        Err(e) => app.toast(
                                            "danger",
                                            crate::api::fmt_pre("Reconnect failed: ", &e),
                                        ),
                                    }
                                }),
                            );
                        }),
                    );

                    let tls_lbl = if net.use_tls { "TLS" } else { "Plain" };
                    let endpoint =
                        crate::api::sbuf!(net.nick, "@", net.server, ":", net.port, " (", tls_lbl, ")");
                    let mut stats_parts = vec![crate::api::fmt_suf(&net.announces_seen, " seen")];
                    if !net.joined.is_empty() {
                        stats_parts.push(net.joined.join(", "));
                    } else if !net.configured_channels.is_empty() {
                        stats_parts.push(crate::api::fmt_wrap("0/", &net.configured_channels.len(), " joined"));
                    }
                    if net.reconnect_count > 0 {
                        stats_parts.push(crate::api::fmt_suf(&net.reconnect_count, " reconnects"));
                    }
                    if !net.last_announce_at.is_empty() {
                        let (rel, _) = format_time_badge(&net.last_announce_at);
                        if !rel.is_empty() {
                            stats_parts.push(crate::api::fmt_pre("last ", &rel));
                        }
                    }

                    let mut kids = vec![
                        crate::components::dom::el2("row", crate::components::dom::el2("flex wrap g-6", d::strong_cls("sensitive-text", net.name), d::status_badge(tone, st_lbl.to_string())), if en || ks {reconnect_btn}else{d::empty()}),
                        d::div_t("field-hint mono sensitive-text", endpoint),
                        if en {d::div_t("field-hint mono sensitive-text", stats_parts.join(" · "))}else{d::empty()},
                    ];
                    if let Some(original) = editable {
                        let id=s_field(&original,&["id"]).to_string();
                        let target=s_field(&original,&["name"]).to_string();
                        kids.push(d::el2("flex wrap g-6",
                            d::btn("btn sm","Edit network",move ||edit.set(Some(original.clone()))),
                            d::btn("btn sm","Remove network",move ||open_confirm(
                                app,("Remove IRC network?",&if app.incognito.get_untracked() {"Disconnect this server and remove its saved settings.".to_string()}else{crate::api::fmt_wrap("Disconnect ",&target," and remove its saved settings.")},
                                "Passwords used only by this network will be deleted. Your filters and downloaded files will stay.",
                                "Remove network"),None,("DELETE",crate::api::sbuf!("/api/v1/racer/networks/",url_encode(&id)),Value::Null),"IRC network removed"))));
                    }
                    if !net.last_error.is_empty() {
                        kids.push(d::div_t(
                            "field-hint sensitive-text wrong-text",
                            net.last_error,
                        ));
                    }

                    d::el(
                        if is_fault {
                            "auto-net-row fault"
                        } else {
                            "auto-net-row"
                        },
                        kids,
                    )
                })
                .collect();
            d::el("stack g-6", items)
        };

        d::el3(
            "card",
            crate::components::dom::el2(
                "row",
                crate::components::dom::h3_s("card-title", "IRC Networks"),
                d::span_t(
                    "field-hint num",
                    if enabled == 0 {
                        String::new()
                    } else {
                        crate::api::sbuf!(connected, "/", enabled, " connected")
                    },
                ),
            ),
            body,
            d::btn("btn sm", "Add IRC network", move || {
                edit.set(Some(Value::Null))
            }),
        )
    }));

    // Right Rail #2: Announce Filters & Dry-Run Sandbox
    let f_name = d::sig_str("");
    let f_tracker = d::sig_str("");
    let f_regex = d::sig_str("");
    let f_exclude = d::sig_str("");
    let f_min_mb = d::sig_str("");
    let f_max_mb = d::sig_str("");
    let f_prio = d::sig_str("0");
    let f_fl = d::sig_bool(false);
    let f_enabled = d::sig_bool(true);
    let f_err = d::sig_opt_str();
    let f_saving = d::sig_bool(false);

    let t_tracker = d::sig_str("btn");
    let t_line = d::sig_str("");
    let t_busy = d::sig_bool(false);
    let t_out = crate::components::dom::sig_opt_val();
    let t_err = d::sig_opt_str();

    let filters_card = d::dyn_v_boxed(Box::new(move || {
        let st = racer_st.get();
        let compile_err = s_field(&st, &["filter_error"]).trim().to_string();
        let flts = racer_filters.get();
        let flts_len = flts.len();

        let mut card_kids = vec![crate::components::dom::el2(
            "row",
            d::h3_t(
                "card-title",
                if flts_len == 0 {
                    "Release filters".to_string()
                } else {
                    crate::api::fmt_wrap("Release filters (", &flts_len, ")")
                },
            ),
            crate::components::dom::el2(
                "flex wrap g-6",
                d::btn_dyn(
                    move || "btn xs",
                    || false,
                    move || {
                        if filter_test_open.get() {
                            "Close tester".to_string()
                        } else {
                            "Test line".to_string()
                        }
                    },
                    move || filter_test_open.update(|v| *v = !*v),
                ),
                d::btn_dyn(
                    move || "btn xs primary",
                    || false,
                    move || {
                        if filter_form_open.get() {
                            "Cancel".to_string()
                        } else {
                            "+ New filter".to_string()
                        }
                    },
                    move || {
                        f_err.set(None);
                        filter_form_open.update(|v| *v = !*v);
                    },
                ),
            ),
        )];

        if !compile_err.is_empty() {
            card_kids.push(d::el_role(
                "ops-callout danger",
                "alert",
                String::new(),
                false,
                vec![crate::components::dom::el2(
                    "stack g-4",
                    crate::components::dom::strong_s("Filter compile error — matching halted"),
                    d::div_t("field-hint sensitive-text", compile_err),
                )],
            ));
        }

        if filter_form_open.get() {
            card_kids.push(d::el(
                "auto-inline-form",
                vec![
                    d::label_field(
                        "auto-f-name",
                        "Filter name",
                        d::input_aria(
                            "text",
                            "",
                            "e.g. BTN 1080p Freeleech",
                            "Filter name",
                            f_name,
                            None,
                        ),
                    ),
                    crate::components::dom::el2(
                        "auto-form-pair",
                        d::label_field(
                            "auto-f-tracker",
                            "Tracker (optional)",
                            d::input_aria("text", "mono", "btn", "Tracker", f_tracker, None),
                        ),
                        d::label_field(
                            "auto-f-prio",
                            "Priority",
                            d::input_aria("number", "mono", "0", "Priority", f_prio, None),
                        ),
                    ),
                    d::label_field(
                        "auto-f-regex",
                        "Title regex (optional)",
                        d::input_aria("text", "mono", "1080p|2160p", "Title regex", f_regex, None),
                    ),
                    d::label_field(
                        "auto-f-excl",
                        "Exclude regex (optional)",
                        d::input_aria("text", "mono", "CAM|TS", "Exclude regex", f_exclude, None),
                    ),
                    crate::components::dom::el2(
                        "auto-form-pair",
                        d::label_field(
                            "auto-f-min",
                            "Min MiB",
                            d::input_aria(
                                "number",
                                "mono",
                                "optional",
                                "Min size MiB",
                                f_min_mb,
                                None,
                            ),
                        ),
                        d::label_field(
                            "auto-f-max",
                            "Max MiB",
                            d::input_aria(
                                "number",
                                "mono",
                                "optional",
                                "Max size MiB",
                                f_max_mb,
                                None,
                            ),
                        ),
                    ),
                    crate::components::dom::el2(
                        "flex wrap g-10",
                        d::checkbox_row("check-row", "Freeleech only", f_fl),
                        d::checkbox_row("check-row", "Enabled", f_enabled),
                    ),
                    d::dyn_v_boxed(Box::new(move || {
                        if let Some(err) = f_err.get() {
                            d::div_t("field-hint wrong-text", err)
                        } else {
                            d::empty()
                        }
                    })),
                    crate::components::dom::el1(
                        "flex g-6",
                        d::btn_busy_lbl(
                            "btn sm primary",
                            "Save filter",
                            "Saving…",
                            Box::new(move || f_saving.get()),
                            Box::new(move || {
                                let name = f_name.get_untracked().trim().to_string();
                                if name.is_empty() {
                                    f_err.set(Some("Filter name is required.".to_string()));
                                    return;
                                }
                                let prio = match super::super::parse_req_i64(
                                    &f_prio.get_untracked(),
                                    "Priority",
                                    Some(-10_000),
                                    Some(10_000),
                                ) {
                                    Ok(v) => v,
                                    Err(e) => {
                                        f_err.set(Some(e));
                                        return;
                                    }
                                };
                                let min_mb = match super::super::parse_opt_u64(
                                    &f_min_mb.get_untracked(),
                                    "Min MiB",
                                    true,
                                ) {
                                    Ok(v) => v,
                                    Err(e) => {
                                        f_err.set(Some(e));
                                        return;
                                    }
                                };
                                let max_mb = match super::super::parse_opt_u64(
                                    &f_max_mb.get_untracked(),
                                    "Max MiB",
                                    false,
                                ) {
                                    Ok(v) => v,
                                    Err(e) => {
                                        f_err.set(Some(e));
                                        return;
                                    }
                                };
                                if let (Some(lo), Some(hi)) = (min_mb, max_mb) {
                                    if lo > hi {
                                        f_err.set(Some(
                                            "Min MiB cannot exceed Max MiB.".to_string(),
                                        ));
                                        return;
                                    }
                                }
                                let mut obj = crate::json_lite::Map::new();
                                obj.insert("name".into(), json!(name));
                                obj.insert("enabled".into(), json!(f_enabled.get_untracked()));
                                obj.insert("priority".into(), json!(prio));
                                obj.insert("freeleech_only".into(), json!(f_fl.get_untracked()));
                                let tr = f_tracker.get_untracked().trim().to_string();
                                if !tr.is_empty() {
                                    obj.insert("tracker".into(), json!(tr));
                                }
                                let rx = f_regex.get_untracked().trim().to_string();
                                if !rx.is_empty() {
                                    obj.insert("title_regex".into(), json!(rx));
                                }
                                let ex = f_exclude.get_untracked().trim().to_string();
                                if !ex.is_empty() {
                                    obj.insert("exclude_regex".into(), json!(ex));
                                }
                                if let Some(v) = min_mb {
                                    obj.insert("min_size_mb".into(), json!(v));
                                }
                                if let Some(v) = max_mb {
                                    obj.insert("max_size_mb".into(), json!(v));
                                }

                                f_err.set(None);
                                let _ = f_saving.try_set(true);
                                spawn_req_res(
                                    "POST",
                                    "/api/v1/racer/filters".to_string(),
                                    Some(Value::Object(obj)),
                                    Box::new(move |res| {
                                        let _ = f_saving.try_set(false);
                                        match res {
                                            Ok(_) => {
                                                let _ = f_name.try_set(String::new());
                                                let _ = f_tracker.try_set(String::new());
                                                let _ = f_regex.try_set(String::new());
                                                let _ = f_exclude.try_set(String::new());
                                                let _ = f_min_mb.try_set(String::new());
                                                let _ = f_max_mb.try_set(String::new());
                                                let _ = f_prio.try_set("0".to_string());
                                                let _ = f_fl.try_set(false);
                                                let _ = f_enabled.try_set(true);
                                                let _ = filter_form_open.try_set(false);
                                                app.toast("ok", "Filter saved");
                                                app.trigger_refresh();
                                            }
                                            Err(e) => {
                                                let _ = f_err.try_set(Some(e.to_string()));
                                            }
                                        }
                                    }),
                                );
                            }),
                        ),
                    ),
                ],
            ));
        }

        if filter_test_open.get() {
            card_kids.push(crate::components::dom::el4(
                "auto-inline-form",
                crate::components::dom::div_s(
                    "field-hint",
                    "Paste a sample announcement to see which filters match. This won’t start a download.",
                ),
                crate::components::dom::el2(
                    "auto-form-pair",
                    d::label_field(
                        "auto-t-tracker",
                        "Tracker preset",
                        d::input_aria(
                            "text",
                            "mono",
                            "btn",
                            "Test tracker preset",
                            t_tracker,
                            None,
                        ),
                    ),
                    d::label_field(
                        "auto-t-line",
                        "Raw announce line",
                        d::input_aria(
                            "text",
                            "mono",
                            "Paste IRC announce text…",
                            "Test announce line",
                            t_line,
                            None,
                        ),
                    ),
                ),
                d::btn_busy_lbl(
                    "btn sm",
                    "Check filters",
                    "Testing…",
                    Box::new(move || t_busy.get()),
                    Box::new(move || {
                        let line = t_line.get_untracked().trim().to_string();
                        if line.is_empty() {
                            t_err.set(Some("Enter a raw announce line to test.".to_string()));
                            return;
                        }
                        let tr = t_tracker.get_untracked().trim().to_string();
                        t_err.set(None);
                        let _ = t_busy.try_set(true);
                        spawn_req_res(
                            "POST",
                            "/api/v1/racer/filters/test".to_string(),
                            Some(json!({
                                "tracker": if tr.is_empty() { "generic".to_string() } else { tr },
                                "raw_line": line,
                            })),
                            Box::new(move |res| {
                                let _ = t_busy.try_set(false);
                                match res {
                                    Ok(v) => {
                                        let _ = t_out.try_set(Some(v));
                                    }
                                    Err(e) => {
                                        let _ = t_out.try_set(None);
                                        let _ = t_err.try_set(Some(e.to_string()));
                                    }
                                }
                            }),
                        );
                    }),
                ),
                d::dyn_v_boxed(Box::new(move || {
                    if let Some(err) = t_err.get() {
                        return d::div_t("field-hint wrong-text", err);
                    }
                    let Some(res) = t_out.get() else {
                        return d::empty();
                    };
                    let matched = b_field(&res, &["matched"]);
                    let fname = s_field(&res, &["matched_filter_name", "filter_name"]);
                    let rej_list: Vec<AnyView> = arr_field(&res, &["rejections"])
                        .iter()
                        .take(6)
                        .map(|r| {
                            d::div_t(
                                "field-hint mono sensitive-text",
                                crate::api::sbuf!(
                                    s_field(r, &["filter_name", "name"]),
                                    ": ",
                                    s_field(r, &["reason"])
                                ),
                            )
                        })
                        .collect();
                    let mut out_kids = vec![d::status_badge(
                        if matched { "ok" } else { "warn" },
                        if matched {
                            if fname.is_empty() {
                                "Matched".to_string()
                            } else {
                                crate::api::fmt_pre("Matched: ", fname)
                            }
                        } else {
                            "No filter matched".to_string()
                        },
                    )];
                    out_kids.extend(rej_list);
                    d::el("stack g-4", out_kids)
                })),
            ));
        }

        if flts.is_empty() {
            card_kids.push(crate::components::dom::div_s("field-hint", "Monarr checks releases against monitored titles in your library. Add a filter to choose specific releases."));
        } else {
            let rows: Vec<AnyView> = flts
                .into_iter()
                .map(|f| {
                    let id = s_field(&f, &["id"]).to_string();
                    let name = s_field(&f, &["name"]).to_string();
                    let enabled = b_field(&f, &["enabled"]);
                    let prio = i_field(&f, &["priority"]);
                    let fjson = f.get("filter_json").cloned().unwrap_or_else(|| f.clone());
                    let tracker = s_field(&fjson, &["tracker"]).to_string();
                    let freeleech_only = b_field(&fjson, &["freeleech_only"]);
                    let regex = s_field(&fjson, &["title_regex"]).to_string();
                    let act_cnt = arr_field(&f, &["actions"]).len();
                    let mut meta = Vec::new();
                    if !tracker.is_empty() {
                        meta.push(format_tracker_label(&tracker));
                    }
                    if freeleech_only {
                        meta.push("FL only".to_string());
                    }
                    if !regex.is_empty() {
                        meta.push(regex);
                    }
                    if prio != 0 {
                        meta.push(crate::api::fmt_pre("prio ", &prio));
                    }
                    if act_cnt > 0 {
                        meta.push(crate::api::fmt_suf(&act_cnt, " action(s)"));
                    }

                    let mut actions = vec![d::status_badge(
                        if enabled { "ok" } else { "info" },
                        if enabled { "On" } else { "Paused" }.to_string(),
                    )];
                    if !id.is_empty() {
                        let id_tog = id.clone();
                        let id_busy = id.clone();
                        let id_del = id;
                        let name_tog = name.clone();
                        let name_del = name.clone();
                        let mut toggled_json = fjson;
                        if let Some(obj) = toggled_json.as_object_mut() {
                            obj.insert("id".into(), json!(id_tog.clone()));
                            obj.insert("name".into(), json!(name_tog));
                            obj.insert("enabled".into(), json!(!enabled));
                            obj.insert("priority".into(), json!(prio));
                        }
                        actions.push(d::btn_busy_lbl(
                            "btn xs",
                            if enabled { "Pause" } else { "Enable" },
                            "Saving…",
                            Box::new(move || {
                                busy_filter_id.get().as_deref() == Some(id_busy.as_str())
                            }),
                            Box::new(move || {
                                let _ = busy_filter_id.try_set(Some(id_tog.clone()));
                                spawn_req_res(
                                    "POST",
                                    "/api/v1/racer/filters".to_string(),
                                    Some(toggled_json.clone()),
                                    Box::new(move |res| {
                                        let _ = busy_filter_id.try_set(None);
                                        match res {
                                            Ok(_) => {
                                                app.toast("ok", "Filter updated");
                                                app.trigger_refresh();
                                            }
                                            Err(e) => app.toast("danger", e.to_string()),
                                        }
                                    }),
                                );
                            }),
                        ));
                        actions.push(d::btn_aria_boxed(
                            "btn xs ghost",
                            "Delete".to_string(),
                            crate::api::fmt_pre("Delete filter ", &name_del),
                            String::new(),
                            false,
                            Box::new(move || {
                                app.confirm_delete(
                                    "Delete IRC announce filter?",
                                    name_del.clone(),
                                    "Removes this filter and stops matching future IRC announces against it."
                                        .to_string(),
                                    "Delete filter",
                                    crate::api::fmt_pre(
                                        "/api/v1/racer/filters/",
                                        &url_encode(&id_del),
                                    ),
                                    "Filter deleted",
                                );
                            }),
                        ));
                    }

                    crate::components::dom::el2("auto-list-row", crate::components::dom::el2("mw-0 f-1", d::div_t("fw-600 sensitive-text", name), if !meta.is_empty() {
                                        d::div_t(
                                            "field-hint mono sensitive-text",
                                            meta.join(" · "),
                                        )
                                    } else {
                                        d::empty()
                                    }), d::el("flex wrap g-6", actions))
                })
                .collect();
            card_kids.push(d::el("stack g-6", rows));
        }

        d::el("card", card_kids)
    }));

    // Right Rail #3 (COLLAPSED BY DEFAULT): Channel Transcripts (announce channels first)
    let transcripts_disclosure = d::dyn_v_boxed(Box::new(move || {
        let st = racer_st.get();
        let transcripts: BTreeMap<String, Vec<Value>> = st
            .get("channel_transcripts")
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .map(|(k, v)| (k.clone(), v.as_array().cloned().unwrap_or_default()))
                    .collect()
            })
            .unwrap_or_default();

        let keys = sort_transcript_keys(transcripts.keys().cloned().collect());
        let total_lines: usize = transcripts.values().map(Vec::len).sum();
        let sum_lbl = if keys.is_empty() {
            "Channel transcripts (none recorded)".to_string()
        } else {
            crate::api::sbuf!(
                "Channel transcripts (",
                keys.len(),
                " channels · ",
                total_lines,
                " lines)"
            )
        };

        let body = if keys.is_empty() {
            vec![crate::components::dom::div_s(
                "field-hint",
                "No IRC channel transcripts recorded yet.",
            )]
        } else {
            let active_key = match selected_channel.get() {
                Some(cur) if transcripts.contains_key(&cur) => cur,
                _ => keys.first().cloned().unwrap_or_default(),
            };
            let active_lines = transcripts.get(&active_key).cloned().unwrap_or_default();
            let q = transcript_filter.get();
            let (active_text, shown_cnt) = format_transcript_lines(&active_lines, &q);

            let chips: Vec<AnyView> = keys
                .iter()
                .map(|key| {
                    let count = transcripts.get(key).map_or(0, Vec::len);
                    let lbl = format_channel_chip_label(key, count);
                    let is_act = *key == active_key;
                    let k_click = key.clone();
                    d::btn_s(
                        if is_act {
                            "chip active sensitive-text"
                        } else {
                            "chip sensitive-text"
                        },
                        lbl,
                        move || selected_channel.set(Some(k_click.clone())),
                    )
                })
                .collect();

            vec![crate::components::dom::el3(
                "stack g-8",
                d::el("chip-bar", chips),
                crate::components::dom::el2(
                    "flex wrap g-6",
                    d::input_aria(
                        "search",
                        "f-1 mw-0",
                        "Filter lines in channel…",
                        "Filter channel transcript",
                        transcript_filter,
                        None,
                    ),
                    d::span_t(
                        "field-hint mono",
                        crate::api::sbuf!(shown_cnt, "/", active_lines.len(), " line(s)"),
                    ),
                ),
                d::pre_dyn(
                    "ops-detail-pre sensitive-text",
                    Box::new(move || active_text.clone()),
                ),
            )]
        };

        d::details_box(
            "card work-disclosure auto-disclosure",
            "",
            d::span_t("", sum_lbl),
            body,
        )
    }));

    // Right Rail #4 (COLLAPSED BY DEFAULT): Diagnostics, Outbound Audit & Raw JSON
    let diag_disclosure = d::dyn_v_boxed(Box::new(move || {
        let st = racer_st.get();
        let outbound_sent = i_field(&st, &["outbound_messages_sent"]);
        let staged_secrets = i_field(&st, &["staged_secrets_count"]);
        let defs_count = i_field(&st, &["definitions_count"]);
        let audit = arr_field(&st, &["outbound_audit"]).to_vec();
        let audit_len = audit.len();

        let audit_view = if audit.is_empty() {
            crate::components::dom::div_s("field-hint", "0 email-authorized IRC replies sent.")
        } else {
            let rows: Vec<AnyView> = audit
                .into_iter()
                .take(10)
                .map(|a| {
                    let at = short_iso_time(s_field(&a, &["at"]));
                    let net = s_field(&a, &["network"]).to_string();
                    let target = s_field(&a, &["target"]).to_string();
                    let sender = s_field(&a, &["sender_email"]).to_string();
                    let preview = s_field(&a, &["preview"]).to_string();
                    let mut kids = vec![
                        crate::components::dom::el2(
                            "row",
                            d::span_t(
                                "mono sensitive-text fs-12 fw-600",
                                crate::api::sbuf!(net, " → ", target),
                            ),
                            d::span_t("mono field-hint", at),
                        ),
                        d::div_t(
                            "field-hint sensitive-text",
                            crate::api::fmt_pre("Auth: ", &sender),
                        ),
                    ];
                    if !preview.is_empty() {
                        kids.push(d::div_t("mono sensitive-text fs-12", preview));
                    }
                    d::el("auto-list-row stack", kids)
                })
                .collect();
            d::el("stack g-6", rows)
        };

        d::details_box(
            "card work-disclosure auto-disclosure",
            "",
            d::span_t(
                "",
                crate::api::sbuf!(
                    "Diagnostics & audit (",
                    outbound_sent,
                    " outbound · ",
                    defs_count,
                    " tracker defs)"
                ),
            ),
            vec![crate::components::dom::el4(
                "stack g-8",
                stat_strip(vec![
                    ("Outbound sent", outbound_sent.to_string(), false),
                    ("Staged secrets", staged_secrets.to_string(), false),
                    ("Tracker definitions", defs_count.to_string(), false),
                ]),
                d::div_t(
                    "field-label",
                    crate::api::fmt_wrap("Outbound Reply Audit (", &audit_len, ")"),
                ),
                audit_view,
                d::raw_json(st, "Inspect raw IRC announcer JSON"),
            )],
        )
    }));

    let right_rail = crate::components::dom::el4(
        "auto-irc-rail",
        networks_card,
        filters_card,
        transcripts_disclosure,
        diag_disclosure,
    );

    let active = move || app.modules.with(|v| !v.is_empty()) && app.module_active("racer");
    let empty = Memo::new(move |_| {
        if !active()
            || tools_open.get()
            || !networks_loaded.get()
            || !racer_networks.with(Vec::is_empty)
            || !racer_announces.with(Vec::is_empty)
            || !racer_filters.with(Vec::is_empty)
        {
            return false;
        }
        racer_st.with(|st| {
            st.is_object()
                && arr_field(st, &["networks"]).is_empty()
                && arr_field(st, &["recent_announces"]).is_empty()
                && !b_field(st, &["kill_switched"])
                && !st
                    .get("network_kill_switches")
                    .and_then(Value::as_object)
                    .is_some_and(|m| !m.is_empty())
                && s_field(st, &["filter_error"]).trim().is_empty()
                && i_field(st, &["filter_count"]) == 0
        })
    });
    d::el(
        "stack",
        vec![
            module_banner,
            d::show_if(active, move || super::network::editor(s, edit)),
            d::show_if(
                move || empty.get() && edit.with(Option::is_none),
                move || {
                    d::empty_state_actions(
            "Listen for new releases",
            "If your tracker announces releases on IRC, add its network here. You can save it paused and choose when to connect.",
            vec![d::btn("btn primary","Add IRC network",move ||edit.set(Some(Value::Null))),
                 d::btn("btn","Review filters and download mode",move ||tools_open.set(true))]
        )
                },
            ),
            d::hide_when(
                Box::new(move || !active() || empty.get() || edit.with(Option::is_some)),
                d::el2(
                    "stack",
                    mode_bar,
                    d::el2("auto-irc-grid", left_card, right_rail),
                ),
            ),
        ],
    )
}
