use super::kit::{self, CreateIntent};
use super::LiveTvCtx;
use crate::api::{arr_field, b_field, fmt_bytes, i_field, s_field, url_encode};
use crate::components::dom;
use crate::components::modals::ui_kit as k;
use crate::json_lite::{json, Value};
use crate::state::{LiveTvSubTab, OpsTab, Route};
use leptos::prelude::*;

// Both entry points receive the actual DVR row, including failures to start.
pub(super) fn schedule(
    ctx: LiveTvCtx,
    body: Value,
    busy: RwSignal<bool>,
    on_success: Option<Box<dyn FnOnce()>>,
) {
    if busy.get_untracked() {
        return;
    }
    busy.set(true);
    let app = ctx.app;
    kit::run_api(
        app,
        "POST",
        "/api/v1/livetv/dvr/recordings".into(),
        body,
        "",
        "Could not schedule recording",
        true,
        Some(Box::new(move |row| {
            let message = match s_field(&row, &["status"]) {
                "scheduled" => "Recording scheduled",
                "recording" => "Recording in progress",
                "remuxing" => "Finishing recording",
                "completed" => "Recording saved",
                _ => {
                    app.toast(
                        "warn",
                        "Check the recording in DVR. It may not have started.",
                    );
                    return;
                }
            };
            app.toast("ok", message);
            if let Some(done) = on_success {
                done();
            }
        })),
        Some(Box::new(move || {
            let _ = busy.try_set(false);
        })),
    );
}

pub(super) fn bounded_number(text: &str, min: i64, max: i64) -> Option<i64> {
    text.trim()
        .parse()
        .ok()
        .filter(|value| (min..=max).contains(value))
}

#[cfg(test)]
#[test]
fn dvr_rejects_invalid_duration_instead_of_defaulting_or_clipping() {
    for text in ["", "0", "1.5", "721"] {
        assert_eq!(bounded_number(text, 1, 720), None);
    }
    assert_eq!(bounded_number("720", 1, 720), Some(720));
    assert_eq!(bounded_number("0", 0, 500), Some(0));
}

#[inline(never)]
pub(crate) fn view(ctx: LiveTvCtx) -> AnyView {
    let app = ctx.app;
    let recordings = dom::sig_vals();
    let rules = dom::sig_vals();
    let channels = dom::sig_vals();
    let channels_checked = dom::sig_bool(false);

    let rec_loading = dom::sig_bool(true);
    let rules_loading = dom::sig_bool(true);
    let err_msg = dom::sig_str("");
    let rec_gen = crate::components::dom::sig_u64(0);
    let rule_gen = crate::components::dom::sig_u64(0);
    let ch_gen = crate::components::dom::sig_u64(0);

    let filter = dom::sig_str("all");
    let show_rec_form = dom::sig_bool(false);
    let show_rule_form = dom::sig_bool(false);

    // Quick record form signals
    let rec_ch = dom::sig_str("");
    let rec_title = dom::sig_str("");
    let rec_mins = dom::sig_str("60");
    let rec_busy = dom::sig_bool(false);

    // Rule create/edit form signals
    let r_intent = CreateIntent::new();
    let r_edit_id = dom::sig_str("");
    let r_name = dom::sig_str("");
    let r_match_mode = dom::sig_str("contains");
    let r_query = dom::sig_str("");
    let r_ch = dom::sig_str("");
    let r_cat = dom::sig_str("");
    let r_kind = dom::sig_str("tv");
    let r_pre_pad = dom::sig_str("2");
    let r_post_pad = dom::sig_str("5");
    let r_keep_n = dom::sig_str("0");
    let r_enabled = dom::sig_bool(true);

    let dvr_del_target = crate::components::dom::sig_opt_val();
    let dvr_del_busy = dom::sig_bool(false);

    let reset_rule_form = move || {
        r_edit_id.set(String::new());
        r_name.set(String::new());
        r_match_mode.set("contains".into());
        r_query.set(String::new());
        r_ch.set(String::new());
        r_cat.set(String::new());
        r_kind.set("tv".into());
        r_pre_pad.set("2".into());
        r_post_pad.set("5".into());
        r_keep_n.set("0".into());
        r_enabled.set(true);
        r_intent.retry.set(None);
    };

    k::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        let _ev = app.livetv_event_tick.get();
        let inc_adult = if app.incognito.get() { "false" } else { "true" };
        err_msg.set(String::new());

        let g1 = rec_gen.get_untracked().wrapping_add(1);
        rec_gen.set(g1);
        kit::fetch_json_gen(
            rec_gen,
            g1,
            "/api/v1/livetv/dvr/recordings".into(),
            Box::new(move |v| {
                let _ = recordings.try_set(arr_field(&v, &["items"]).to_vec());
                let _ = rec_loading.try_set(false);
                ctx.mark_loaded();
            }),
            Box::new(move |st, msg| {
                let _ = rec_loading.try_set(false);
                if st != 503 {
                    let _ = err_msg.try_set(crate::api::sbuf!(
                        "Could not load recordings (HTTP ",
                        st,
                        ": ",
                        msg,
                        ")"
                    ));
                }
            }),
        );

        let g2 = rule_gen.get_untracked().wrapping_add(1);
        rule_gen.set(g2);
        kit::fetch_json_gen(
            rule_gen,
            g2,
            "/api/v1/livetv/dvr/rules".into(),
            Box::new(move |v| {
                let _ = rules.try_set(arr_field(&v, &["items"]).to_vec());
                let _ = rules_loading.try_set(false);
            }),
            Box::new(move |st, msg| {
                let _ = rules_loading.try_set(false);
                if st != 503 {
                    let _ = err_msg.try_set(crate::api::sbuf!(
                        "Could not load DVR rules (HTTP ",
                        st,
                        ": ",
                        msg,
                        ")"
                    ));
                }
            }),
        );

        let g3 = ch_gen.get_untracked().wrapping_add(1);
        ch_gen.set(g3);
        kit::fetch_json_gen(
            ch_gen,
            g3,
            crate::api::fmt_pre(
                "/api/v1/livetv/channels/page?limit=500&offset=0&enabled_only=true&include_adult=",
                inc_adult,
            ),
            Box::new(move |v| {
                let rows = arr_field(&v, &["channels", "items"]);
                if let Some(id) = rec_ch.try_get_untracked() {
                    if !id.is_empty() && !rows.iter().any(|ch| s_field(ch, &["id"]) == id) {
                        let _ = rec_ch.try_set(String::new());
                    }
                }
                let _ = channels.try_set(rows.to_vec());
                let _ = channels_checked.try_set(true);
            }),
            Box::new(move |st, msg| {
                if st != 503 {
                    let _ = err_msg.try_set(crate::api::sbuf!(
                        "Could not load channels (HTTP ",
                        st,
                        ": ",
                        msg,
                        ")"
                    ));
                }
            }),
        );
    }));

    let new_dvr = Memo::new(move |_| {
        !rec_loading.get()
            && !rules_loading.get()
            && err_msg.with(String::is_empty)
            && recordings.with(Vec::is_empty)
            && rules.with(Vec::is_empty)
    });
    let needs_channel = Memo::new(move |_| channels_checked.get() && channels.with(Vec::is_empty));
    let headline = k::dyn_v(Box::new(move || {
        let recs = recordings.get();
        let rl_cnt = rules.with(|l| l.len());
        if rec_loading.get() && recs.is_empty() {
            return dom::h2_cls(
                "workspace-title headline",
                vec![dom::text("Checking DVR recordings…")],
            );
        }
        if new_dvr.get() {
            return dom::h2_cls("workspace-title headline", vec![dom::text("Record a show")]);
        }
        let mut live_n = 0usize;
        let mut sched_n = 0usize;
        let mut done_n = 0usize;
        let mut fail_n = 0usize;
        for r in &recs {
            match s_field(r, &["status"]) {
                "recording" | "remuxing" => live_n += 1,
                "scheduled" => sched_n += 1,
                "completed" => done_n += 1,
                "failed" => fail_n += 1,
                _ => {}
            }
        }
        let mut parts: Vec<AnyView> = Vec::new();
        if fail_n > 0 {
            parts.push(dom::span_t(
                "wrong-text",
                crate::api::sbuf!(
                    fail_n,
                    " recording",
                    if fail_n == 1 { "" } else { "s" },
                    " need",
                    if fail_n == 1 { "s" } else { "" },
                    " attention."
                ),
            ));
        } else if live_n > 0 {
            parts.push(dom::text_s(crate::api::sbuf!(
                "Recording ",
                live_n,
                " show",
                if live_n == 1 { "" } else { "s" },
                " now."
            )));
        } else {
            parts.push(dom::text("Nothing recording right now."));
        }
        parts.push(dom::span_t(
            "quiet",
            crate::api::sbuf!(
                " ",
                sched_n,
                " scheduled · ",
                done_n,
                " saved · ",
                rl_cnt,
                " rules."
            ),
        ));
        dom::h2_cls("workspace-title headline", parts)
    }));

    let heading_bar = kit::view_head(
        headline,
        vec![
            dom::hide_when(
                Box::new(move || needs_channel.get() && !show_rec_form.get()),
                dom::btn_expanded_kids(
                    "btn sm",
                    Box::new(move || show_rec_form.get()),
                    Box::new(move || {
                        let next = !show_rec_form.get_untracked();
                        show_rec_form.set(next);
                        if next {
                            show_rule_form.set(false);
                        }
                    }),
                    vec![dom::span_dyn(
                        "",
                        Box::new(move || {
                            if show_rec_form.get() {
                                "Close Quick Record"
                            } else {
                                "+ Quick Record"
                            }
                            .to_string()
                        }),
                    )],
                ),
            ),
            dom::btn_expanded_kids(
                "btn sm",
                Box::new(move || show_rule_form.get()),
                Box::new(move || {
                    if show_rule_form.get_untracked() && r_edit_id.get_untracked().is_empty() {
                        show_rule_form.set(false);
                    } else {
                        reset_rule_form();
                        show_rule_form.set(true);
                        show_rec_form.set(false);
                    }
                }),
                vec![dom::text("+ New Rule")],
            ),
            k::btn(
                "btn sm ghost",
                "Browse Guide",
                Box::new(move || app.navigate(Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Guide)))),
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

    let rec_composer = k::show_if(
        Box::new(move || show_rec_form.get()),
        Box::new(move || {
            let presets: Vec<AnyView> = [30i64, 60, 120, 180]
                .into_iter()
                .map(|m| {
                    let ms = m.to_string();
                    let label = match m {
                        30 => "30m",
                        60 => "1h",
                        120 => "2h",
                        _ => "3h",
                    };
                    let ms_chk = ms.clone();
                    dom::btn_pressed_dyn(
                        "lt-preset",
                        "lt-preset active",
                        Box::new(move || rec_mins.get() == ms_chk),
                        label.to_string(),
                        Box::new(move || rec_mins.set(ms.clone())),
                    )
                })
                .collect();

            kit::card(vec![
                kit::section_head(
                    "Quick Record",
                    "Captures immediately and adds the finished file to your library".to_string(),
                    vec![k::btn(
                        "btn sm ghost",
                        "Cancel",
                        Box::new(move || show_rec_form.set(false)),
                    )],
                ),
                crate::components::dom::el2(
                    "lt-form-grid",
                    kit::field(
                        "Channel",
                        kit::select_aria(
                            "",
                            "Select channel",
                            rec_ch,
                            None,
                            kit::channel_options(channels, "Choose a channel…"),
                        ),
                    ),
                    kit::field(
                        "Title (optional)",
                        kit::text_inp("", "e.g. Evening News", rec_title),
                    ),
                ),
                crate::components::dom::el2(
                    "lt-composer-foot",
                    crate::components::dom::el3(
                        "lt-duration-group",
                        crate::components::dom::span_s("field-label", "Duration"),
                        dom::el("lt-preset-chips", presets),
                        crate::components::dom::el2(
                            "lt-mins-field",
                            kit::num_inp("input-sm", "60", "1", "720", "1", rec_mins),
                            crate::components::dom::span_s("field-hint", "min"),
                        ),
                    ),
                    dom::btn_busy("btn primary", "Start Recording", rec_busy, move || {
                        let cid = rec_ch.get_untracked();
                        if cid.is_empty() {
                            app.toast("warn", "Choose a channel to record.");
                            return;
                        }
                        let t = rec_title.get_untracked().trim().to_string();
                        let Some(mins) = bounded_number(&rec_mins.get_untracked(), 1, 720) else {
                            app.toast("warn", "Enter a whole number from 1 to 720 minutes.");
                            return;
                        };
                        schedule(
                            ctx,
                            json!({
                                "channel_id": cid,
                                "title": if t.is_empty() { Value::Null } else { json!(t) },
                                "record_now": true,
                                "duration_mins": mins,
                            }),
                            rec_busy,
                            Some(Box::new(move || {
                                if rec_ch.try_get_untracked() != Some(cid) {
                                    return;
                                }
                                let _ = rec_title.try_set(String::new());
                                let _ = show_rec_form.try_set(false);
                            })),
                        );
                    }),
                ),
            ])
        }),
    );

    let rule_composer = k::show_if(
        Box::new(move || show_rule_form.get()),
        Box::new(move || {
            let is_edit = move || !r_edit_id.get().is_empty();
            kit::card(vec![
                k::dyn_v(Box::new(move || {
                    kit::section_head(
                        if is_edit() {
                            "Edit Recurring Rule"
                        } else {
                            "New Recurring Rule"
                        },
                        "Automatically records matching shows as the guide updates".to_string(),
                        vec![k::btn(
                            "btn sm ghost",
                            "Cancel",
                            Box::new(move || {
                                reset_rule_form();
                                show_rule_form.set(false);
                            }),
                        )],
                    )
                })),
                crate::components::dom::el2(
                    "lt-form-grid",
                    kit::field("Rule Name", kit::text_inp("", "e.g. Formula 1", r_name)),
                    crate::components::dom::el3(
                        "field",
                        crate::components::dom::el2(
                            "lt-label-row",
                            crate::components::dom::span_s("field-label", "Match show titles"),
                            crate::components::dom::el2(
                                "segmented lt-seg-xs",
                                kit::seg_tab(
                                    Box::new(move || r_match_mode.get() == "contains"),
                                    "Contains",
                                    Box::new(move || r_match_mode.set("contains".into())),
                                ),
                                kit::seg_tab(
                                    Box::new(move || r_match_mode.get() == "regex"),
                                    "Regex",
                                    Box::new(move || r_match_mode.set("regex".into())),
                                ),
                            ),
                        ),
                        k::dyn_v(Box::new(move || {
                            let is_rx = r_match_mode.get() == "regex";
                            let ph = if is_rx {
                                "(Formula 1|F1).*Race"
                            } else {
                                "e.g. Formula 1"
                            };
                            let cls = if is_rx { "mono" } else { "" };
                            kit::text_inp(cls, ph, r_query)
                        })),
                        dom::span_s("field-hint", "Matches anywhere in the title, ignoring capitalization."),
                    ),
                ),
                crate::components::dom::el3(
                    "lt-form-grid three",
                    kit::field(
                        "Channel (optional)",
                        kit::select_aria(
                            "",
                            "Filter by channel",
                            r_ch,
                            None,
                            Box::new(move || {
                                let mut options = kit::channel_options(channels, "Any channel")();
                                let selected = r_ch.get();
                                if !selected.is_empty() && !options.iter().any(|(id, _)| id == &selected) {
                                    options.push((selected, "Current channel unavailable".into()));
                                }
                                options
                            }),
                        ),
                    ),
                    k::select(
                        "Library type",
                        r_kind,
                        &[("tv", "TV Shows"), ("movie", "Movies"), ("dvr", "Other (TV library)")],
                    ),
                    kit::field(
                        "Category (optional)",
                        kit::text_inp("", "e.g. Sports", r_cat),
                    ),
                ),
                dom::details_box(
                    "work-disclosure lt-disclosure",
                    "",
                    dom::text("Extra recording time and file limits"),
                    vec![dom::span_s("field-hint", "Keep 0 to save every recording. A limit deletes older files from this rule as new recordings finish."), crate::components::dom::el3(
                        "lt-form-grid three",
                        kit::field(
                            "Start early (min)",
                            kit::num_inp("", "2", "0", "60", "1", r_pre_pad),
                        ),
                        kit::field(
                            "Run late (min)",
                            kit::num_inp("", "5", "0", "60", "1", r_post_pad),
                        ),
                        kit::field(
                            "Keep latest (0 = all)",
                            kit::num_inp("", "0", "0", "500", "1", r_keep_n),
                        ),
                    )],
                ),
                crate::components::dom::el2(
                    "lt-composer-foot",
                    k::check("Rule active", r_enabled),
                    dom::btn_busy("btn primary", "Save Rule", r_intent.busy, move || {
                        if r_intent.busy.get_untracked() {
                            return;
                        }
                        let nm = r_name.get_untracked().trim().to_string();
                        let raw_q = r_query.get_untracked().trim().to_string();
                        if nm.is_empty() || raw_q.is_empty() {
                            app.toast("warn", "Enter a rule name and title match.");
                            return;
                        }
                        let title_regex = if r_match_mode.get_untracked() == "contains" {
                            kit::escape_regex_literal(&raw_q)
                        } else {
                            raw_q
                        };
                        let ch = r_ch.get_untracked();
                        let cat = r_cat.get_untracked().trim().to_string();
                        let (Some(pre), Some(post), Some(keep)) = (
                            bounded_number(&r_pre_pad.get_untracked(), 0, 60),
                            bounded_number(&r_post_pad.get_untracked(), 0, 60),
                            bounded_number(&r_keep_n.get_untracked(), 0, 500),
                        ) else {
                            app.toast("warn", "Enter 0–60 whole minutes and a file limit of 0–500.");
                            return;
                        };
                        let edit_id = r_edit_id.get_untracked();
                        let base_body = json!({
                            "name": nm,
                            "title_regex": title_regex,
                            "channel_id": if ch.is_empty() { Value::Null } else { json!(ch) },
                            "category_filter": if cat.is_empty() { Value::Null } else { json!(cat) },
                            "target_kind": r_kind.get_untracked(),
                            "pre_pad_mins": pre,
                            "post_pad_mins": post,
                            "keep_latest_n": keep,
                            "enabled": r_enabled.get_untracked(),
                        });
                        let payload = if edit_id.is_empty() {
                            r_intent.identify("dvrr-", base_body)
                        } else {
                            let mut p = base_body;
                            if let Some(obj) = p.as_object_mut() {
                                obj.set_val("id", Value::from(edit_id));
                            }
                            p
                        };
                        let ok_msg = if r_edit_id.get_untracked().is_empty() {
                            "DVR rule saved"
                        } else {
                            "DVR rule updated"
                        };
                        r_intent.busy.set(true);
                        kit::run_api(
                            app,
                            "POST",
                            "/api/v1/livetv/dvr/rules".into(),
                            payload,
                            ok_msg,
                            "Could not save rule",
                            true,
                            Some(Box::new(move |_| {
                                let _ = r_intent.retry.try_set(None);
                                reset_rule_form();
                                let _ = show_rule_form.try_set(false);
                            })),
                            Some(Box::new(move || {
                                let _ = r_intent.busy.try_set(false);
                            })),
                        );
                    }),
                ),
            ])
        }),
    );

    let recordings_card = kit::card(vec![
        k::dyn_v(Box::new(move || {
            let list = recordings.get();
            kit::section_head(
                "Recordings",
                if list.is_empty() {
                    String::new()
                } else if list.len() == 500 {
                    "Latest 500 by start time".into()
                } else {
                    list.len().to_string()
                },
                vec![],
            )
        })),
        k::dyn_v(Box::new(move || {
            let list = recordings.get();
            if rec_loading.get() && list.is_empty() {
                return kit::loading_box("Loading recordings…");
            }
            let c_all = list.len();
            let c_active = list
                .iter()
                .filter(|r| {
                    matches!(
                        s_field(r, &["status"]),
                        "scheduled" | "recording" | "remuxing"
                    )
                })
                .count();
            let c_done = list
                .iter()
                .filter(|r| s_field(r, &["status"]) == "completed")
                .count();
            let c_fail = list
                .iter()
                .filter(|r| s_field(r, &["status"]) == "failed")
                .count();

            let cur_f = filter.get();
            let pills: Vec<AnyView> = [
                ("all", crate::api::fmt_wrap("All (", &c_all, ")")),
                (
                    "active",
                    crate::api::fmt_wrap("Active & Upcoming (", &c_active, ")"),
                ),
                ("completed", crate::api::fmt_wrap("Saved (", &c_done, ")")),
                ("issues", crate::api::fmt_wrap("Issues (", &c_fail, ")")),
            ]
            .into_iter()
            .map(|(key, lbl)| {
                let is_on = cur_f == key;
                dom::btn_pressed_dyn(
                    if is_on { "chip active" } else { "chip" },
                    "",
                    Box::new(move || is_on),
                    lbl,
                    Box::new(move || filter.set(key.into())),
                )
            })
            .collect();

            let now_s = ctx.clock_secs.get();
            let visible: Vec<Value> = list
                .into_iter()
                .filter(|r| {
                    let st = s_field(r, &["status"]);
                    match cur_f.as_str() {
                        "active" => matches!(st, "scheduled" | "recording" | "remuxing"),
                        "completed" => st == "completed",
                        "issues" => st == "failed",
                        _ => true,
                    }
                })
                .collect();

            let body = if visible.is_empty() && c_all == 0 {
                kit::empty_box(
                    "No recordings yet",
                    "Start a quick recording, or pick any show from the Guide.",
                    Some(crate::components::dom::el2(
                        "flex wrap g-8",
                        k::btn(
                            "btn sm primary",
                            "+ Quick Record",
                            Box::new(move || {
                                show_rec_form.set(true);
                                show_rule_form.set(false);
                            }),
                        ),
                        k::btn(
                            "btn sm",
                            "Browse Guide",
                            Box::new(move || {
                                app.navigate(Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Guide)))
                            }),
                        ),
                    )),
                )
            } else if visible.is_empty() {
                kit::empty_box(
                    "No recordings match this filter",
                    "Switch to All to see every recording.",
                    Some(k::btn(
                        "btn sm",
                        "Show all",
                        Box::new(move || filter.set("all".into())),
                    )),
                )
            } else {
                let rows: Vec<AnyView> = visible
                    .into_iter()
                    .map(|r| {
                        let id = s_field(&r, &["id"]).to_string();
                        let id_stop = id.clone();
                        let id_del = id;
                        let title = s_field(&r, &["title"]).to_string();
                        let disp_title = if title.is_empty() {
                            "Untitled recording".to_string()
                        } else {
                            title
                        };
                        let t_stop = disp_title.clone();
                        let t_del = disp_title.clone();
                        let subtitle = s_field(&r, &["subtitle"]).to_string();
                        let ch_name = s_field(&r, &["channel_name"]).to_string();
                        let st = s_field(&r, &["status"]).to_string();
                        let bytes = i_field(&r, &["bytes_written"]).max(0) as u64;
                        let start = i_field(&r, &["start_utc"]);
                        let stop = i_field(&r, &["stop_utc"]);
                        let outp = s_field(&r, &["output_path", "temp_ts_path"]).to_string();
                        let note = s_field(&r, &["error_msg"]).to_string();
                        let has_temp_ts = !s_field(&r, &["temp_ts_path"]).is_empty();

                        let (tone, st_label) = match st.as_str() {
                            "completed" => ("ok", "Saved"),
                            "recording" => ("accent", "Recording"),
                            "remuxing" => ("accent", "Finishing"),
                            "scheduled" => ("info", "Scheduled"),
                            "failed" => ("danger", "Failed"),
                            "cancelled" => ("info", "Cancelled"),
                            _ => ("info", st.as_str()),
                        };
                        let capture_start = start - i_field(&r, &["pre_pad_mins"]) * 60;
                        let capture_stop = stop + i_field(&r, &["post_pad_mins"]) * 60;
                        let countdown = kit::dvr_countdown_label(&st, capture_start, capture_stop, now_s);
                        let time_txt = if start > 0 && stop > start {
                            crate::api::sbuf!(
                                kit::fmt_epoch_day_label(start, now_s),
                                " · ",
                                kit::fmt_epoch_hm(start),
                                " – ",
                                kit::fmt_epoch_hm(stop)
                            )
                        } else if start > 0 {
                            crate::api::sbuf!(
                                kit::fmt_epoch_day_label(start, now_s),
                                " · ",
                                kit::fmt_epoch_hm(start)
                            )
                        } else {
                            String::new()
                        };

                        let mut meta_line: Vec<AnyView> = Vec::new();
                        if !ch_name.is_empty() {
                            meta_line.push(dom::span_t("badge sensitive-text", ch_name));
                        }
                        if !time_txt.is_empty() {
                            meta_line.push(dom::span_t("field-hint lt-tabular", time_txt));
                        }
                        if !countdown.is_empty() {
                            meta_line.push(dom::span_t("badge accent lt-tabular", countdown));
                        }
                        if bytes > 0 {
                            meta_line.push(dom::span_t("field-hint mono", fmt_bytes(bytes)));
                        }

                        let mut info_kids = vec![
                            crate::components::dom::el2("flex wrap g-6", kit::strong_sens(disp_title), dom::status_badge(tone, st_label.to_string())),
                            dom::el("flex wrap g-6", meta_line),
                        ];
                        if !subtitle.is_empty() {
                            info_kids.push(dom::div_t("field-hint sensitive-text", subtitle));
                        }
                        if st == "recording" || st == "remuxing" {
                            let pct = kit::dvr_progress_pct(capture_start, capture_stop, now_s);
                            info_kids.push(kit::progress_meter(
                                pct,
                                "accent",
                                "Recording progress",
                            ));
                        }
                        if !note.is_empty() {
                            info_kids.push(dom::div_t("lt-err-text sensitive-text", note));
                        }
                        if !outp.is_empty() {
                            info_kids.push(dom::div_t(
                                "field-hint mono trunc sensitive-text",
                                outp,
                            ));
                        }

                        let mut btns = Vec::new();
                        let scheduled = st == "scheduled";
                        if scheduled || st == "recording" {
                            btns.push(k::btn(
                                "btn xs",
                                if scheduled { "Cancel recording" } else { "Stop" },
                                Box::new(move || {
                                    kit::ask_danger(
                                        app,
                                        if scheduled { "Cancel this recording?" } else { "Stop recording now?" },
                                        t_stop.clone(),
                                        if scheduled {
                                            "Cancels this recording only. Recurring rules stay active."
                                        } else {
                                            "Stops recording now. Monarr will try to save what it captured."
                                        }.to_string(),
                                        if scheduled { "Cancel recording" } else { "Stop recording" },
                                        crate::api::sbuf!(
                                            "/api/v1/livetv/dvr/recordings/",
                                            url_encode(&id_stop),
                                            "/stop"
                                        ),
                                        "POST",
                                        json!({}),
                                        if scheduled { "Cancellation requested" } else { "Stop requested" },
                                    );
                                }),
                            ));
                        }
                        if !matches!(st.as_str(), "recording" | "remuxing" | "scheduled") {
                            let has_file = !s_field(&r, &["output_path"]).is_empty() || st == "completed";
                            btns.push(k::btn(
                                "btn xs danger",
                                "Delete",
                                Box::new(move || {
                                    dvr_del_target.set(Some(json!({
                                        "id": id_del,
                                        "title": t_del,
                                        "has_temp_ts": has_temp_ts,
                                        "has_file": has_file,
                                    })));
                                }),
                            ));
                        }

                        crate::components::dom::el2("lt-list-row", dom::el("lt-list-main", info_kids), dom::el("lt-list-actions", btns))
                    })
                    .collect();
                dom::el("lt-list", rows)
            };

            crate::components::dom::el2(
                "stack g-12",
                if c_all > 0 {
                    dom::el("chip-bar", pills)
                } else {
                    dom::empty()
                },
                body,
            )
        })),
    ]);

    let rules_card = kit::card(vec![
        k::dyn_v(Box::new(move || {
            let list = rules.get();
            kit::section_head(
                "Recurring Rules",
                if list.is_empty() {
                    String::new()
                } else {
                    list.len().to_string()
                },
                vec![k::btn(
                    "btn xs",
                    "+ Add",
                    Box::new(move || {
                        reset_rule_form();
                        show_rule_form.set(true);
                        show_rec_form.set(false);
                    }),
                )],
            )
        })),
        k::dyn_v(Box::new(move || {
            let list = rules.get();
            if rules_loading.get() && list.is_empty() {
                return kit::loading_box("Loading rules…");
            }
            if list.is_empty() {
                return kit::empty_box(
                    "No recurring rules",
                    "Create a rule to automatically record shows like Formula 1 or nightly news.",
                    Some(k::btn(
                        "btn sm",
                        "+ New Rule",
                        Box::new(move || {
                            reset_rule_form();
                            show_rule_form.set(true);
                            show_rec_form.set(false);
                        }),
                    )),
                );
            }
            let ch_list = channels.get();
            let rows: Vec<AnyView> = list
                .into_iter()
                .map(|rl| {
                    let id = s_field(&rl, &["id"]).to_string();
                    let id_edit = id.clone();
                    let id_toggle = id.clone();
                    let nm = s_field(&rl, &["name"]).to_string();
                    let nm_del = nm.clone();
                    let nm_edit = nm.clone();
                    let rx = s_field(&rl, &["title_regex"]).to_string();
                    let rx_edit = rx.clone();
                    let ch_id = s_field(&rl, &["channel_id"]).to_string();
                    let ch_id_edit = ch_id.clone();
                    let cat = s_field(&rl, &["category_filter"]).to_string();
                    let cat_edit = cat.clone();
                    let tgt = s_field(&rl, &["target_kind"]).to_string();
                    let tgt_edit = tgt.clone();
                    let pre = i_field(&rl, &["pre_pad_mins"]);
                    let post = i_field(&rl, &["post_pad_mins"]);
                    let keep = i_field(&rl, &["keep_latest_n"]);
                    let enabled = rl.get("enabled").and_then(Value::as_bool).unwrap_or(true);

                    let ch_label = if ch_id.is_empty() {
                        "Any channel".to_string()
                    } else {
                        ch_list
                            .iter()
                            .find(|c| s_field(c, &["id"]) == ch_id)
                            .map(|c| s_field(c, &["name"]).to_string())
                            .unwrap_or_else(|| ch_id.clone())
                    };
                    let tgt_lbl = match tgt.as_str() {
                        "movie" => "Movies",
                        "dvr" | "other" => "Other (TV library)",
                        _ => "TV Shows",
                    };
                    let pat_badge = match kit::unescape_regex_literal(&rx) {
                        Some(plain) => dom::span_t(
                            "badge trunc sensitive-text",
                            crate::api::fmt_pre("Contains: ", &plain),
                        ),
                        None => dom::span_t("badge mono trunc sensitive-text", rx),
                    };
                    let chips = vec![
                        pat_badge,
                        dom::span_t("badge sensitive-text", ch_label),
                        dom::span_t("badge", tgt_lbl.to_string()),
                    ];
                    let mut meta = Vec::new();
                    if pre > 0 || post > 0 {
                        meta.push(dom::span_t(
                            "field-hint lt-tabular",
                            crate::api::sbuf!("-", pre, "m / +", post, "m"),
                        ));
                    }
                    if keep > 0 {
                        meta.push(dom::span_t(
                            "field-hint lt-tabular",
                            crate::api::fmt_pre("Keep ", &keep),
                        ));
                    }
                    if !cat.is_empty() {
                        meta.push(dom::span_t("field-hint sensitive-text", cat));
                    }

                    let toggle_body = rl.clone();
                    let next_en = !enabled;
                    let mut main_kids = vec![
                        crate::components::dom::el2("flex wrap g-6", kit::strong_sens(nm), dom::status_badge(
                                    if enabled { "ok" } else { "info" },
                                    if enabled { "Active" } else { "Paused" }.to_string(),
                                )),
                        dom::el("flex wrap g-6", chips),
                    ];
                    if !meta.is_empty() {
                        main_kids.push(dom::el("flex wrap g-8 lt-rule-meta", meta));
                    }
                    crate::components::dom::el2("lt-list-row", dom::el("lt-list-main", main_kids), crate::components::dom::el3("lt-list-actions", k::btn(
                                        "btn xs",
                                        "Edit",
                                        Box::new(move || {
                                            r_edit_id.set(id_edit.clone());
                                            r_name.set(nm_edit.clone());
                                            if let Some(plain) =
                                                kit::unescape_regex_literal(&rx_edit)
                                            {
                                                r_match_mode.set("contains".into());
                                                r_query.set(plain);
                                            } else {
                                                r_match_mode.set("regex".into());
                                                r_query.set(rx_edit.clone());
                                            }
                                            r_ch.set(ch_id_edit.clone());
                                            r_cat.set(cat_edit.clone());
                                            r_kind.set(match tgt_edit.as_str() {
                                                "movie" => "movie",
                                                "dvr" | "other" => "dvr",
                                                _ => "tv",
                                            }.into());
                                            r_pre_pad.set(pre.to_string());
                                            r_post_pad.set(post.to_string());
                                            r_keep_n.set(keep.to_string());
                                            r_enabled.set(enabled);
                                            show_rule_form.set(true);
                                            show_rec_form.set(false);
                                        }),
                                    ), k::btn(
                                        "btn xs",
                                        if enabled { "Pause" } else { "Resume" },
                                        Box::new(move || {
                                            let mut p = toggle_body.clone();
                                            if let Some(obj) = p.as_object_mut() {
                                                obj.set_val("id", Value::from(id_toggle.clone()));
                                                obj.set_val("enabled", Value::Bool(next_en));
                                            }
                                            kit::run_api(
                                                app,
                                                "POST",
                                                "/api/v1/livetv/dvr/rules".into(),
                                                p,
                                                if next_en { "Rule resumed" } else { "Rule paused. Existing schedules stay in place." },
                                                "Could not update rule",
                                                true,
                                                None,
                                                None,
                                            );
                                        }),
                                    ), k::btn(
                                        "btn xs danger",
                                        "Delete",
                                        Box::new(move || {
                                            app.confirm_delete(
                                                "Delete DVR rule?",
                                                nm_del.clone(),
                                                "No new recordings will be scheduled. Already scheduled and saved recordings stay in place.".to_string(),
                                                "Delete rule",
                                                crate::api::fmt_pre(
                                                    "/api/v1/livetv/dvr/rules/",
                                                    &url_encode(&id),
                                                ),
                                                "Rule deleted",
                                            );
                                        }),
                                    )))
                })
                .collect();
            dom::el("lt-list", rows)
        })),
    ]);

    let dvr_del_modal = k::show_if(
        Box::new(move || dvr_del_target.get().is_some()),
        Box::new(move || {
            let Some(tgt) = dvr_del_target.get() else {
                return dom::empty();
            };
            let id_rec = s_field(&tgt, &["id"]).to_string();
            let id_both = id_rec.clone();
            let title = s_field(&tgt, &["title"]).to_string();
            let has_temp_ts = b_field(&tgt, &["has_temp_ts"]);
            let has_file = b_field(&tgt, &["has_file"]);

            let body = vec![
                kit::strong_sens(if title.is_empty() {
                    "Untitled recording".to_string()
                } else {
                    title
                }),
                dom::p_t(
                    "field-hint",
                    if has_temp_ts {
                        "Removing this entry leaves the recovery file on disk. DVR will no longer list it for recovery.".to_string()
                    } else if !has_file {
                        "Remove this entry from DVR. No file will be deleted.".to_string()
                    } else {
                        "Choose whether to remove only the DVR entry or also delete the recorded file from disk.".to_string()
                    },
                ),
            ];
            let mut foot = vec![
                k::btn(
                    "btn sm ghost",
                    "Cancel",
                    Box::new(move || dvr_del_target.set(None)),
                ),
                dom::btn_busy(
                    "btn sm warning",
                    "Remove DVR entry only",
                    dvr_del_busy,
                    move || {
                        if dvr_del_busy.get_untracked() || id_rec.is_empty() {
                            return;
                        }
                        dvr_del_busy.set(true);
                        kit::run_api(
                            app,
                            "DELETE",
                            crate::api::sbuf!(
                                "/api/v1/livetv/dvr/recordings/",
                                url_encode(&id_rec),
                                "?delete_file=false"
                            ),
                            json!({}),
                            "Recording entry deleted",
                            "Delete failed",
                            true,
                            Some(Box::new(move |_| {
                                let _ = dvr_del_target.try_set(None);
                            })),
                            Some(Box::new(move || {
                                let _ = dvr_del_busy.try_set(false);
                            })),
                        );
                    },
                ),
            ];
            if !has_temp_ts && has_file {
                foot.push(dom::btn_busy(
                    "btn sm danger",
                    "Delete record & file",
                    dvr_del_busy,
                    move || {
                        if dvr_del_busy.get_untracked() || id_both.is_empty() {
                            return;
                        }
                        dvr_del_busy.set(true);
                        kit::run_api(
                            app,
                            "DELETE",
                            crate::api::sbuf!(
                                "/api/v1/livetv/dvr/recordings/",
                                url_encode(&id_both),
                                "?delete_file=true"
                            ),
                            json!({}),
                            "",
                            "Delete failed",
                            true,
                            Some(Box::new(move |outcome| {
                                if b_field(&outcome, &["deleted_file"]) {
                                    app.toast("ok", "Recording and file deleted");
                                } else {
                                    app.toast("warn", "DVR entry removed. No file was deleted.");
                                }
                                let _ = dvr_del_target.try_set(None);
                            })),
                            Some(Box::new(move || {
                                let _ = dvr_del_busy.try_set(false);
                            })),
                        );
                    },
                ));
            }
            kit::dialog_modal(
                dvr_del_target,
                "modal-card narrow",
                "Delete DVR recording?".to_string(),
                vec![dom::el("stack g-10", body)],
                foot,
            )
        }),
    );

    dom::el(
        "stack lt-view-stack",
        vec![
            dom::hide_when(
                Box::new(move || {
                    new_dvr.get()
                        && needs_channel.get()
                        && !show_rule_form.get()
                        && !show_rec_form.get()
                }),
                heading_bar,
            ),
            err_view,
            rec_composer,
            rule_composer,
            dom::show_if(
                move || new_dvr.get() && !show_rec_form.get() && !show_rule_form.get(),
                move || {
                    if needs_channel.get() {
                        return dom::empty_state_actions("Add channels to start recording",
                        "Connect a provider and sync your channels. You can also create a rule for when guide listings arrive.",
                        vec![dom::btn("btn primary", "Open Sources & Clients", move || app.navigate(Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Endpoints)))),
                            dom::btn("btn", "Create recurring rule", move || { reset_rule_form(); show_rule_form.set(true); })]);
                    }
                    kit::empty_box("No recordings yet",
                    "Pick a show in the guide, use Quick Record for a channel and duration, or set a recurring rule for future episodes.", None)
                },
            ),
            dom::hide_when(
                Box::new(move || new_dvr.get()),
                crate::components::dom::el2("lt-dvr-grid", recordings_card, rules_card),
            ),
            dvr_del_modal,
        ],
    )
}
