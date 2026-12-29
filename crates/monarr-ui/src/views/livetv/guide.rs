use super::kit;
use super::LiveTvCtx;
use crate::api::{
    arr_field, f_field, fmt_fixed0, fmt_fixed2, fmt_trimmed2, i_field, s_field, url_encode,
};
use crate::components::dom;
use crate::components::modals::ui_kit as k;
use crate::components::primitives::calc_virtual_window;
use crate::json_lite::{json, Value};
use leptos::prelude::*;
use std::collections::BTreeSet;

// The guide has already applied any channel time offset. Generated time blocks
// have no stored programme ID, but still represent a specific time interval.
fn programme_request(channel: &str, programme: &Value, now: i64) -> Option<Value> {
    let start = i_field(programme, &["start_utc"]);
    let stop = i_field(programme, &["stop_utc"]);
    if channel.is_empty() || stop <= now || stop <= start {
        return None;
    }
    let id = i_field(programme, &["id"]);
    Some(json!({
        "channel_id": channel,
        "title": s_field(programme, &["title"]),
        "start_utc": start,
        "stop_utc": stop,
        "programme_id": (id > 0).then_some(id),
    }))
}

#[cfg(test)]
#[test]
fn guide_recording_uses_shown_times_even_without_a_stored_programme() {
    for id in [0_i64, 42] {
        let p = json!({"id": id, "title": "News", "start_utc": 3600, "stop_utc": 7200});
        let body = programme_request("ch1", &p, 100).unwrap();
        assert_eq!(
            body.get("programme_id").and_then(Value::as_i64),
            (id > 0).then_some(id)
        );
        assert_eq!(i_field(&body, &["start_utc"]), 3600);
        assert_eq!(i_field(&body, &["stop_utc"]), 7200);
        assert!(body.get("record_now").is_none());
        assert!(programme_request("ch1", &p, 7200).is_none());
    }
}

#[inline(never)]
pub(crate) fn view(ctx: LiveTvCtx) -> AnyView {
    let app = ctx.app;
    let window_hours = RwSignal::new(6i64);
    let start_utc = RwSignal::new({
        let now = kit::now_epoch_secs();
        now - (now % 1800)
    });
    let groups = dom::sig_vals();
    let filter_group = dom::sig_str("");
    let search_q = dom::sig_str("");
    let guide_rows = dom::sig_vals();
    let loading = dom::sig_bool(true);
    let guide_checked = dom::sig_bool(false);
    let err_msg = dom::sig_str("");
    let guide_gen = crate::components::dom::sig_u64(0);
    let scroll_top = RwSignal::new(0.0f64);

    let selected_prog = crate::components::dom::sig_opt_val();
    let prog_ch_id = dom::sig_str("");
    let prog_ch_name = dom::sig_str("");
    let is_playout = dom::sig_bool(false);
    let recording = dom::sig_bool(false);

    // Channel EPG Editor state (contextual sheet)
    let edit_ch_id = dom::sig_str("");
    let edit_ch_name = dom::sig_str("");
    let edit_epg_mode = dom::sig_str("auto");
    let edit_epg_ch_id = dom::sig_str("");
    let edit_epg_display = dom::sig_str("");
    let edit_timeshift = dom::sig_str("0");
    let edit_dummy_mins = dom::sig_str("240");
    let epg_pick_q = dom::sig_str("");
    let epg_pick_results = dom::sig_vals();
    let epg_pick_note = dom::sig_str("");
    let epg_pick_available = dom::sig_bool(true);
    let epg_pick_gen = crate::components::dom::sig_u64(0);

    // Auto-match panel state
    let show_automatch = dom::sig_bool(false);
    let automatch_busy = dom::sig_bool(false);
    let automatch_val = dom::sig_null();
    let approved_ids = crate::components::dom::sig_set_str();

    let esc_initial = app.escape_tick.get_untracked();
    k::effect(Box::new(move || {
        if app.escape_tick.get() != esc_initial {
            let _ = selected_prog.try_set(None);
            let _ = edit_ch_id.try_set(String::new());
        }
    }));

    k::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        let inc_adult = if app.incognito.get() { "false" } else { "true" };
        kit::fetch_json(
            crate::api::fmt_wrap(
                "/api/v1/livetv/groups?include_adult=",
                inc_adult,
                "&include_hidden=true",
            ),
            Box::new(move |v| {
                let _ = groups.try_set(arr_field(&v, &["groups", "items"]).to_vec());
            }),
            None,
        );
    }));

    let mut shown_query = String::new();
    k::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        let s = start_utc.get();
        let hrs = window_hours.get();
        let gid = filter_group.get();
        let inc_adult = if app.incognito.get() { "false" } else { "true" };
        let mut url = crate::api::sbuf!(
            "/api/v1/livetv/epg/guide?start=",
            s,
            "&hours=",
            hrs,
            "&limit=5000&include_adult=",
            inc_adult
        );
        if !gid.is_empty() {
            url.push_str(&crate::api::fmt_pre("&group_id=", &url_encode(&gid)));
        }
        if url != shown_query {
            shown_query.clone_from(&url);
            loading.set(true);
            guide_rows.set(Vec::new());
            selected_prog.set(None);
            edit_ch_id.set(String::new());
        }
        let my_gen = guide_gen.get_untracked().wrapping_add(1);
        guide_gen.set(my_gen);
        if !guide_checked.get_untracked() || !err_msg.with_untracked(String::is_empty) {
            loading.set(true);
        }
        err_msg.set(String::new());
        kit::fetch_rows_gen(
            guide_gen,
            my_gen,
            url,
            &["channels", "items", "guide"],
            Box::new(move |_, rows| {
                guide_rows.set(rows);
                guide_checked.set(true);
                loading.set(false);
                ctx.mark_loaded();
            }),
            Box::new(move |_, _| {
                if guide_rows.with_untracked(Vec::is_empty)
                    && filter_group.with_untracked(String::is_empty)
                    && search_q.with_untracked(String::is_empty)
                {
                    guide_checked.set(false);
                }
                loading.set(false);
                err_msg.set("Could not load TV guide. Try again.".into());
            }),
        );
    }));

    // Optional searchable EPG channel picker (gracefully falls back when endpoint is 404).
    k::effect(Box::new(move || {
        let cid = edit_ch_id.get();
        let q = epg_pick_q.get();
        let my_gen = epg_pick_gen.get_untracked().wrapping_add(1);
        epg_pick_gen.set(my_gen);
        epg_pick_results.set(Vec::new());
        epg_pick_note.set(String::new());
        if cid.is_empty() || !epg_pick_available.get_untracked() {
            return;
        }
        let trimmed = q.trim();
        if trimmed.chars().count() < 2 {
            return;
        }
        epg_pick_note.set("Looking for listings…".into());
        kit::fetch_json_gen(
            epg_pick_gen,
            my_gen,
            crate::api::fmt_wrap(
                "/api/v1/livetv/epg/channels?q=",
                &url_encode(trimmed),
                "&limit=30",
            ),
            Box::new(move |v| {
                let results = arr_field(&v, &["epg_channels", "items"]);
                let _ = epg_pick_note.try_set(if results.is_empty() {
                    "No listings found. Try another name or enter the guide ID.".into()
                } else {
                    String::new()
                });
                let _ = epg_pick_results.try_set(results.to_vec());
            }),
            Box::new(move |st, _| {
                if st == 404 {
                    let _ = epg_pick_available.try_set(false);
                }
                let _ = epg_pick_note.try_set("Could not load listings. Try again.".into());
                let _ = epg_pick_results.try_set(Vec::new());
            }),
        );
    }));

    // Restrict both the guide and its detail sheet to the channels in view.

    let filtered_rows = Memo::new(move |_| {
        let incog = app.incognito.get();
        let adult_ids = kit::adult_group_ids(&groups.get());
        let q = search_q.get().trim().to_ascii_lowercase();
        guide_rows
            .get()
            .into_iter()
            .filter(|r| {
                let ch = r.get("channel").unwrap_or(r);
                if incog && kit::is_channel_adult(ch, &adult_ids) {
                    return false;
                }
                if !q.is_empty() {
                    let cname = s_field(ch, &["name", "channel_name"]).to_ascii_lowercase();
                    let num = f_field(ch, &["channel_number"]);
                    let num_s = if num > 0.0 {
                        fmt_trimmed2(num)
                    } else {
                        String::new()
                    };
                    if !cname.contains(&q) && !num_s.contains(&q) {
                        return false;
                    }
                }
                true
            })
            .collect::<Vec<Value>>()
    });

    k::effect(Box::new(move || {
        filtered_rows.with(|rows| {
            let editor = edit_ch_id.get_untracked();
            let channel = prog_ch_id.get_untracked();
            let selected = selected_prog.get_untracked();
            let matches = |row: &Value, id: &str| {
                s_field(row.get("channel").unwrap_or(row), &["id", "channel_id"]) == id
                    && (i_field(row, &["playout_revision"]) > 0) == is_playout.get_untracked()
            };
            if !editor.is_empty() && !rows.iter().any(|row| matches(row, &editor)) {
                edit_ch_id.set(String::new());
            }
            if let Some(p) = selected {
                if !rows.iter().any(|row| {
                    matches(row, &channel)
                        && arr_field(row, &["programmes", "programs", "items"]).contains(&p)
                }) {
                    selected_prog.set(None);
                }
            }
        });
    }));

    let headline = k::dyn_v(Box::new(move || {
        let s = start_utc.get();
        let e = s + window_hours.get() * 3600;
        let now_s = ctx.clock_secs.get();
        let cnt = filtered_rows.with(|r| r.len());
        let day = kit::fmt_epoch_day_label(s, now_s);
        let span = crate::api::sbuf!(kit::fmt_epoch_hm(s), " – ", kit::fmt_epoch_hm(e));
        let date_suffix = if day == "Today" || day == "Tomorrow" || day == "Yesterday" {
            crate::api::sbuf!(day, " · ", kit::fmt_epoch_short_date(s))
        } else {
            day
        };
        dom::h2_cls(
            "workspace-title headline",
            vec![
                dom::text_s(crate::api::sbuf!(date_suffix, " · ", span, ".")),
                dom::span_t(
                    "quiet",
                    if loading.get() && cnt == 0 {
                        " Loading channels…".into()
                    } else {
                        crate::api::sbuf!(
                            " ",
                            cnt,
                            " channel",
                            if cnt == 1 { "" } else { "s" },
                            "."
                        )
                    },
                ),
            ],
        )
    }));

    let trigger_automatch_preview = move || {
        if automatch_busy.get_untracked() {
            return;
        }
        show_automatch.set(true);
        automatch_val.set(Value::Null);
        approved_ids.set(BTreeSet::new());
        automatch_busy.set(true);
        kit::run_api(
            app,
            "POST",
            "/api/v1/livetv/epg/auto-match/preview".into(),
            json!({}),
            "Auto-match preview ready",
            "Auto-match failed",
            false,
            Some(Box::new(move |v| {
                let mut pre = BTreeSet::new();
                for p in arr_field(&v, &["proposals", "matches", "items"])
                    .iter()
                    .take(100)
                {
                    let tier_i = i_field(p, &["tier"]);
                    let tier_s = s_field(p, &["tier", "match_tier", "kind"]).to_ascii_lowercase();
                    let conf = f_field(p, &["confidence", "score"]);
                    if matches!(tier_i, 1 | 2)
                        || tier_s.contains("exact")
                        || tier_s.contains("normal")
                        || conf >= 0.90
                    {
                        let cid = s_field(p, &["channel_id"]).to_string();
                        if !cid.is_empty() {
                            pre.insert(cid);
                        }
                    }
                }
                let _ = approved_ids.try_set(pre);
                let _ = automatch_val.try_set(v);
            })),
            Some(Box::new(move || {
                let _ = automatch_busy.try_set(false);
            })),
        );
    };

    let heading_bar = kit::view_head(
        headline,
        vec![dom::btn_dyn(
            move || {
                if show_automatch.get() {
                    "btn sm primary"
                } else {
                    "btn sm"
                }
            },
            move || automatch_busy.get(),
            move || {
                if automatch_busy.get() {
                    "Matching…"
                } else {
                    "Match guide listings"
                }
                .to_string()
            },
            move || {
                if show_automatch.get_untracked() && !automatch_val.get_untracked().is_null() {
                    show_automatch.set(false);
                } else {
                    trigger_automatch_preview();
                }
            },
        )],
    );

    let err_view = k::show_if(
        Box::new(move || !err_msg.get().is_empty()),
        Box::new(move || {
            kit::error_banner(
                err_msg.get(),
                Box::new(move || {
                    app.trigger_refresh();
                }),
            )
        }),
    );

    let hour_btns: Vec<AnyView> = [3i64, 6, 12]
        .into_iter()
        .map(|h| {
            dom::btn_pressed_dyn(
                "seg-btn",
                "seg-btn active",
                Box::new(move || window_hours.get() == h),
                crate::api::fmt_suf(&h, "h"),
                Box::new(move || window_hours.set(h)),
            )
        })
        .collect();

    let toolbar = crate::components::dom::el2(
        "lt-toolbar",
        crate::components::dom::el4(
            "lt-toolbar-group",
            dom::el("segmented", hour_btns),
            k::btn(
                "btn sm",
                "◀ Earlier",
                Box::new(move || {
                    start_utc.update(|s| *s -= window_hours.get_untracked() * 1800);
                }),
            ),
            k::btn(
                "btn sm",
                "Now",
                Box::new(move || {
                    let now = kit::now_epoch_secs();
                    start_utc.set(now - (now % 1800));
                }),
            ),
            k::btn(
                "btn sm",
                "Later ▶",
                Box::new(move || {
                    start_utc.update(|s| *s += window_hours.get_untracked() * 1800);
                }),
            ),
        ),
        crate::components::dom::el2(
            "lt-toolbar-group",
            kit::input_ac(kit::Inp {
                ty: "search",
                cls: "input-sm lt-search",
                ph: "Filter channels…",
                ac: "",
                min: "",
                max: "",
                step: "",
                sig: search_q,
                on_extra: Some(Box::new(move || scroll_top.set(0.0))),
            }),
            kit::select_aria(
                "input-sm",
                "Filter guide by group",
                filter_group,
                Some(Box::new(move || scroll_top.set(0.0))),
                kit::group_options(app, groups, "All groups"),
            ),
        ),
    );

    // Contextual Detail Sheet (programme OR channel EPG settings)
    let detail_sheet = k::dyn_v(Box::new(move || {
        if let Some(p) = selected_prog.get() {
            let title = s_field(&p, &["title"]).to_string();
            let sub = s_field(&p, &["subtitle"]).to_string();
            let cat = s_field(&p, &["category"]).to_string();
            let desc = s_field(&p, &["description"]).to_string();
            let pstart = i_field(&p, &["start_utc"]);
            let pstop = i_field(&p, &["stop_utc"]);
            let now_s = ctx.clock_secs.get();
            let ch_id_w = prog_ch_id.get();
            let ch_id_r = ch_id_w.clone();
            let ch_id_e = ch_id_w.clone();
            let ch_name_w = prog_ch_name.get();
            let time_txt = crate::api::sbuf!(
                kit::fmt_epoch_day_label(pstart, now_s),
                " · ",
                kit::fmt_epoch_hm(pstart),
                " – ",
                kit::fmt_epoch_hm(pstop)
            );
            let live_badge = if pstart <= now_s && pstop > now_s {
                dom::status_badge(
                    "accent",
                    crate::api::fmt_wrap(
                        "On now · ",
                        &kit::fmt_duration_short(pstop - now_s),
                        " left",
                    ),
                )
            } else if pstart > now_s {
                dom::span_t(
                    "badge",
                    crate::api::fmt_pre("Starts in ", &kit::fmt_duration_short(pstart - now_s)),
                )
            } else {
                crate::components::dom::span_s("badge", "Aired")
            };

            let mut head_meta = vec![
                kit::strong_sens(title),
                live_badge,
                dom::span_t("field-hint lt-tabular", time_txt),
            ];
            if !ch_name_w.is_empty() {
                head_meta.push(dom::span_t("badge sensitive-text", ch_name_w.clone()));
            }
            if !cat.is_empty() {
                head_meta.push(dom::span_t("badge", cat));
            }
            let mut kids = vec![crate::components::dom::el2(
                "lt-detail-head",
                dom::el("flex wrap g-6 f-1 mw-0", head_meta),
                crate::components::dom::el4(
                    "flex wrap g-6",
                    k::btn(
                        "btn sm",
                        "Play channel live",
                        Box::new(move || {
                            if !ch_id_w.is_empty() {
                                ctx.watch_target.set(Some(json!({
                                    "scope": "channel",
                                    "id": ch_id_w,
                                    "title": ch_name_w,
                                })));
                            }
                        }),
                    ),
                    if is_playout.get() {
                        // Projected library slots use synthetic IDs unrelated to the EPG database.
                        dom::span_s("field-hint", "Library channel · playback only")
                    } else if pstop <= now_s {
                        dom::empty()
                    } else {
                        dom::btn_busy(
                            "btn sm primary",
                            if pstart > now_s {
                                "Schedule recording"
                            } else {
                                "Record remaining time"
                            },
                            recording,
                            move || {
                                let Some(body) =
                                    programme_request(&ch_id_r, &p, kit::now_epoch_secs())
                                else {
                                    app.toast("warn", "This show has already ended.");
                                    return;
                                };
                                super::dvr::schedule(ctx, body, recording, None);
                            },
                        )
                    },
                    k::btn(
                        "btn sm ghost",
                        "Channel guide settings",
                        Box::new(move || {
                            let rows = guide_rows.get_untracked();
                            if let Some(row) = rows.iter().find(|r| {
                                s_field(r.get("channel").unwrap_or(r), &["id", "channel_id"])
                                    == ch_id_e
                            }) {
                                let ch = row.get("channel").unwrap_or(row);
                                edit_ch_id.set(ch_id_e.clone());
                                edit_ch_name.set(s_field(ch, &["name", "channel_name"]).into());
                                let m = s_field(ch, &["epg_match_mode"]);
                                edit_epg_mode.set(if m.is_empty() { "auto" } else { m }.into());
                                edit_epg_ch_id.set(s_field(ch, &["epg_channel_id"]).into());
                                edit_epg_display.set(
                                    s_field(ch, &["epg_channel_display_name", "epg_xmltv_id"])
                                        .into(),
                                );
                                edit_timeshift.set(i_field(ch, &["timeshift_mins"]).to_string());
                                edit_dummy_mins.set(
                                    i_field(ch, &["dummy_epg_block_mins"]).max(15).to_string(),
                                );
                                epg_pick_q.set(String::new());
                                epg_pick_results.set(Vec::new());
                                selected_prog.set(None);
                            }
                        }),
                    ),
                    k::btn(
                        "btn sm ghost",
                        "Close",
                        Box::new(move || selected_prog.set(None)),
                    ),
                ),
            )];
            if !sub.is_empty() {
                kids.push(dom::div_t("field-hint sensitive-text", sub));
            }
            if !desc.is_empty() {
                kids.push(dom::p_t("lt-desc sensitive-text", desc));
            }
            return dom::section("card lt-detail-sheet", kids);
        }

        let cid = edit_ch_id.get();
        if cid.is_empty() {
            return dom::empty();
        }
        let cid_save = cid.clone();
        let cid_w = cid.clone();
        let cid_r = cid;
        let cname_w = edit_ch_name.get();
        let cur_disp = edit_epg_display.get();

        let picker_block = k::show_if(
            Box::new(move || epg_pick_available.get()),
            Box::new(move || {
                crate::components::dom::el2(
                    "stack g-6",
                    kit::field(
                        "Search guide listings",
                        kit::text_inp("input-sm", "Enter at least two characters…", epg_pick_q),
                    ),
                    k::dyn_v(Box::new(move || {
                        let res = epg_pick_results.get();
                        if res.is_empty() {
                            return dom::span_t("field-hint", epg_pick_note.get());
                        }
                        let opts: Vec<AnyView> = res
                            .into_iter()
                            .map(|r| {
                                let eid = s_field(&r, &["id", "xmltv_id"]).to_string();
                                let xid = s_field(&r, &["xmltv_id"]).to_string();
                                let dname = s_field(&r, &["display_name"]).to_string();
                                let label = if !dname.is_empty() && !xid.is_empty() {
                                    crate::api::sbuf!(dname, " (", xid, ")")
                                } else if !dname.is_empty() {
                                    dname.clone()
                                } else {
                                    xid.clone()
                                };
                                let eid_set = eid;
                                let disp_set = label.clone();
                                dom::btn_kids(
                                    "chip",
                                    String::new(),
                                    String::new(),
                                    Box::new(move || {
                                        edit_epg_ch_id.set(eid_set.clone());
                                        edit_epg_display.set(disp_set.clone());
                                        edit_epg_mode.set("manual".into());
                                        epg_pick_results.set(Vec::new());
                                        epg_pick_q.set(String::new());
                                    }),
                                    vec![dom::span_t("sensitive-text", label)],
                                )
                            })
                            .collect();
                        dom::el("chip-bar", opts)
                    })),
                )
            }),
        );

        let mut head_kids = vec![kit::strong_sens(edit_ch_name.get())];
        if !cur_disp.is_empty() {
            head_kids.push(dom::span_t("badge sensitive-text", cur_disp));
        }

        dom::section(
            "card lt-detail-sheet",
            vec![
                crate::components::dom::el2(
                    "lt-detail-head",
                    dom::el("flex wrap g-6 f-1 mw-0", head_kids),
                    crate::components::dom::el3(
                        "flex wrap g-6",
                        k::btn(
                            "btn sm",
                            "Play live",
                            Box::new(move || {
                                ctx.watch_target.set(Some(json!({
                                    "scope": "channel",
                                    "id": cid_w,
                                    "title": cname_w,
                                })));
                            }),
                        ),
                        if is_playout.get() {
                            dom::span_s("field-hint", "Library channel · playback only")
                        } else {
                            dom::btn_busy("btn sm", "Record 1 hour now", recording, move || {
                                super::dvr::schedule(
                                    ctx,
                                    json!({ "channel_id": cid_r, "record_now": true, "duration_mins": 60 }),
                                    recording,
                                    None,
                                );
                            })
                        },
                        k::btn(
                            "btn sm ghost",
                            "Close",
                            Box::new(move || edit_ch_id.set(String::new())),
                        ),
                    ),
                ),
                kit::two_col(
                    k::select(
                        "Guide match mode",
                        edit_epg_mode,
                        &[
                            ("auto", "Auto-match"),
                            ("manual", "Use a specific listing"),
                            ("dummy", "Fixed time blocks"),
                            ("none", "Hide listings"),
                        ],
                    ),
                    kit::field(
                        "Guide channel ID",
                        kit::text_inp("mono", "XMLTV or guide listing ID", edit_epg_ch_id),
                    ),
                ),
                picker_block,
                kit::two_col(
                    kit::field(
                        "Time offset (minutes)",
                        kit::num_inp("", "0", "-1440", "1440", "1", edit_timeshift),
                    ),
                    kit::field(
                        "Fixed block length (min)",
                        kit::num_inp("", "240", "15", "1440", "1", edit_dummy_mins),
                    ),
                ),
                crate::components::dom::el2(
                    "lt-composer-foot",
                    crate::components::dom::span_s(
                        "field-hint",
                        "Saving updates this channel’s guide.",
                    ),
                    k::btn(
                        "btn sm primary",
                        "Save guide settings",
                        Box::new(move || {
                            let id = cid_save.clone();
                            let epg_id = edit_epg_ch_id.get_untracked();
                            if edit_epg_mode.get_untracked() == "manual" && epg_id.trim().is_empty()
                            {
                                app.toast("warn", "Choose a listing or enter a guide channel ID.");
                                return;
                            }
                            let Some(ts) = super::dvr::bounded_number(
                                &edit_timeshift.get_untracked(),
                                -1440,
                                1440,
                            ) else {
                                app.toast(
                                    "warn",
                                    "Enter a time offset from −1440 to 1440 minutes.",
                                );
                                return;
                            };
                            let Some(dm) = super::dvr::bounded_number(
                                &edit_dummy_mins.get_untracked(),
                                15,
                                1440,
                            ) else {
                                app.toast("warn", "Enter a block length from 15 to 1440 minutes.");
                                return;
                            };
                            kit::run_api(
                                app,
                                "PUT",
                                crate::api::fmt_pre("/api/v1/livetv/channels/", &url_encode(&id)),
                                json!({
                                    "id": id,
                                    "epg_match_mode": edit_epg_mode.get_untracked(),
                                    "epg_channel_id": if epg_id.trim().is_empty() { Value::Null } else { json!(epg_id.trim()) },
                                    "timeshift_mins": ts,
                                    "dummy_epg_block_mins": dm,
                                }),
                                "Guide settings saved",
                                "Could not save settings",
                                true,
                                None,
                                None,
                            );
                        }),
                    ),
                ),
            ],
        )
    }));

    // On-demand Auto-Match EPG Review Panel
    let automatch_panel = k::show_if(
        Box::new(move || show_automatch.get()),
        Box::new(move || {
            kit::card(vec![
                k::dyn_v(Box::new(move || {
                    let val = automatch_val.get();
                    let count = approved_ids.with(|s| s.len());
                    kit::section_head(
                        "Review guide matches",
                        if val.is_null() {
                            String::new()
                        } else {
                            crate::api::fmt_suf(&count, " selected")
                        },
                        vec![
                            if !val.is_null() {
                                kit::btn_d(
                                    "btn sm primary",
                                    crate::api::fmt_wrap("Apply selected (", &count, ")"),
                                    Box::new(move || count == 0 || automatch_busy.get()),
                                    Box::new(move || {
                                        let ids: Vec<String> =
                                            approved_ids.get_untracked().into_iter().collect();
                                        let props: Vec<Value> = arr_field(
                                            &automatch_val.get_untracked(),
                                            &["proposals", "matches", "items"],
                                        )
                                        .iter()
                                        .filter(|p| {
                                            ids.contains(&s_field(p, &["channel_id"]).to_string())
                                        })
                                        .cloned()
                                        .collect();
                                        automatch_busy.set(true);
                                        kit::run_api(
                                            app,
                                            "POST",
                                            "/api/v1/livetv/epg/auto-match/apply".into(),
                                            json!({
                                                "channel_ids": ids,
                                                "matches": props,
                                                "dry_run": false,
                                            }),
                                            "",
                                            "Apply failed",
                                            true,
                                            Some(Box::new(move |result| {
                                                let applied = i_field(&result, &["applied"]);
                                                app.toast(
                                                    if applied as usize == count {
                                                        "ok"
                                                    } else {
                                                        "warn"
                                                    },
                                                    crate::api::sbuf!(
                                                        "Applied ",
                                                        applied,
                                                        " of ",
                                                        count,
                                                        " selected guide matches."
                                                    ),
                                                );
                                                let _ = automatch_val.try_set(Value::Null);
                                                let _ = show_automatch.try_set(false);
                                            })),
                                            Some(Box::new(move || {
                                                let _ = automatch_busy.try_set(false);
                                            })),
                                        );
                                    }),
                                )
                            } else {
                                dom::empty()
                            },
                            k::btn(
                                "btn sm ghost",
                                "Close",
                                Box::new(move || show_automatch.set(false)),
                            ),
                        ],
                    )
                })),
                k::dyn_v(Box::new(move || {
                    let val = automatch_val.get();
                    if automatch_busy.get() && val.is_null() {
                        return kit::loading_box("Scanning channels and guide listings…");
                    }
                    if val.is_null() {
                        return kit::empty_box(
                            "No preview ready",
                            "Choose Match guide listings to compare channels again.",
                            None,
                        );
                    }
                    let exact = i_field(&val, &["exact", "exact_tvg_id", "tier1_count"]);
                    let norm = i_field(&val, &["normalized", "tier2_count"]);
                    let fuzzy = i_field(&val, &["fuzzy", "tier3_count"]);
                    let unm = i_field(&val, &["unmatched", "unmatched_count"]);
                    let all_props = arr_field(&val, &["proposals", "matches", "items"]).to_vec();
                    let total_props = all_props.len();
                    let vis_props: Vec<Value> = all_props.into_iter().take(100).collect();

                    let hi_ids: Vec<String> = vis_props
                        .iter()
                        .filter(|p| {
                            let ti = i_field(p, &["tier"]);
                            let ts =
                                s_field(p, &["tier", "match_tier", "kind"]).to_ascii_lowercase();
                            matches!(ti, 1 | 2)
                                || ts.contains("exact")
                                || ts.contains("normal")
                                || f_field(p, &["confidence", "score"]) >= 0.90
                        })
                        .map(|p| s_field(p, &["channel_id"]).to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                    let vis_ids: Vec<String> = vis_props
                        .iter()
                        .map(|p| s_field(p, &["channel_id"]).to_string())
                        .filter(|s| !s.is_empty())
                        .collect();

                    let summary = crate::components::dom::el2(
                        "lt-detail-head",
                        crate::components::dom::el4(
                            "flex wrap g-6",
                            dom::status_badge("ok", crate::api::fmt_pre("Exact: ", &exact)),
                            dom::status_badge("accent", crate::api::fmt_pre("Normalized: ", &norm)),
                            dom::status_badge("warn", crate::api::fmt_pre("Fuzzy: ", &fuzzy)),
                            dom::status_badge("info", crate::api::fmt_pre("No change: ", &unm)),
                        ),
                        crate::components::dom::el3(
                            "flex wrap g-6",
                            k::btn(
                                "btn xs",
                                "High-confidence",
                                Box::new(move || {
                                    approved_ids.set(hi_ids.iter().cloned().collect());
                                }),
                            ),
                            k::btn(
                                "btn xs",
                                "Select visible",
                                Box::new(move || {
                                    approved_ids.set(vis_ids.iter().cloned().collect());
                                }),
                            ),
                            k::btn(
                                "btn xs ghost",
                                "Clear",
                                Box::new(move || approved_ids.set(BTreeSet::new())),
                            ),
                        ),
                    );

                    if vis_props.is_empty() {
                        return crate::components::dom::el2("stack g-10", summary, kit::empty_box("No proposed matches", "All eligible channels are already matched or no guide data overlaps.", None));
                    }
                    let shown_n = vis_props.len();
                    let rows: Vec<AnyView> = vis_props
                        .into_iter()
                        .map(|p| {
                            let cid = s_field(&p, &["channel_id"]).to_string();
                            let cid_chk = cid.clone();
                            let cid_chg = cid;
                            let cname = s_field(&p, &["channel_name", "channel_id"]).to_string();
                            let ename = s_field(
                                &p,
                                &[
                                    "proposed_display_name",
                                    "proposed_xmltv_id",
                                    "proposed_epg_channel_id",
                                    "epg_display_name",
                                    "xmltv_id",
                                    "epg_channel_id",
                                ],
                            )
                            .to_string();
                            let tier_n = i_field(&p, &["tier"]);
                            let conf = f_field(&p, &["confidence", "score"]);
                            let tier_lbl = match tier_n {
                                1 => "Exact",
                                2 => "Normalized",
                                3 => "Fuzzy",
                                _ => {
                                    let s = s_field(&p, &["tier", "match_tier", "kind"]);
                                    if s.is_empty() {
                                        "Match"
                                    } else {
                                        s
                                    }
                                }
                            };
                            let tone = if tier_n == 1 || conf >= 0.99 {
                                "ok"
                            } else if tier_n == 2 || conf >= 0.91 {
                                "accent"
                            } else if tier_n == 3 || conf > 0.0 {
                                "warn"
                            } else {
                                "info"
                            };
                            let chk_lbl = if app.incognito.get() {
                                "Approve match".to_string()
                            } else {
                                crate::api::fmt_pre("Approve match for ", &cname)
                            };
                            dom::tr_cells(vec![
                                dom::td_v(
                                    "",
                                    kit::checkbox_only_aria(
                                        chk_lbl,
                                        Box::new(move || approved_ids.get().contains(&cid_chk)),
                                        Box::new(move |checked| {
                                            let key = cid_chg.clone();
                                            approved_ids.update(|set| {
                                                if checked {
                                                    set.insert(key);
                                                } else {
                                                    set.remove(&key);
                                                }
                                            });
                                        }),
                                    ),
                                ),
                                dom::td_v("", kit::sens(cname)),
                                dom::td_v("mono", kit::sens(ename)),
                                dom::td_v(
                                    "",
                                    dom::status_badge(
                                        tone,
                                        crate::api::sbuf!(tier_lbl, " (", fmt_fixed2(conf), ")"),
                                    ),
                                ),
                            ])
                        })
                        .collect();

                    let note = if total_props > shown_n {
                        dom::span_t(
                            "field-hint",
                            crate::api::sbuf!(
                                "Showing first ",
                                shown_n,
                                " of ",
                                total_props,
                                " matches."
                            ),
                        )
                    } else {
                        dom::empty()
                    };
                    crate::components::dom::el3(
                        "stack g-10",
                        summary,
                        note,
                        crate::components::dom::el1(
                            "table-wrap scroll-sm",
                            dom::table_view(
                                &["Use", "Channel", "Guide listing", "Confidence"],
                                rows,
                            ),
                        ),
                    )
                })),
            ])
        }),
    );

    let vp_h = RwSignal::new(kit::estimate_vlist_height(true));
    let no_channels = Memo::new(move |_| {
        guide_checked.get()
            && !loading.get()
            && err_msg.with(String::is_empty)
            && guide_rows.with(Vec::is_empty)
            && filter_group.with(String::is_empty)
            && search_q.with(String::is_empty)
    });
    let hide_schedule = Memo::new(move |_| !guide_checked.get() || no_channels.get());
    let grid_card = kit::card(vec![
        toolbar,
        k::dyn_v(Box::new(move || {
            if !guide_checked.get() {
                return dom::empty();
            }
            let has_any = filtered_rows.with(|r| !r.is_empty());
            if loading.get() && !has_any {
                return kit::loading_box("Loading guide schedule…");
            }
            if !has_any {
                if !err_msg.get().is_empty() {
                    return dom::empty();
                }
                if !search_q.get().is_empty() || !filter_group.get().is_empty() {
                    return kit::empty_box(
                        "No channels match these filters",
                        "Clear the search and group to see all channels.",
                        Some(dom::btn("btn sm", "Clear filters", move || {
                            search_q.set(String::new());
                            filter_group.set(String::new());
                        })),
                    );
                }
                return kit::empty_box(
                    "No listings in this time range",
                    "Try another time or sync a TV guide under Sources & Clients.",
                    None,
                );
            }

            let ticks_view = k::dyn_v(Box::new(move || {
                let s = start_utc.get();
                let hrs = window_hours.get();
                let ticks: Vec<AnyView> = (0..=hrs)
                    .map(|i| dom::span_t("mono field-hint", kit::fmt_epoch_hm(s + i * 3600)))
                    .collect();
                dom::el("lt-epg-track-head", ticks)
            }));

            crate::components::dom::el1(
                "lt-epg-shell",
                crate::components::dom::el1(
                    "lt-epg-scroll",
                    crate::components::dom::el2(
                        "lt-epg-inner",
                        crate::components::dom::el2(
                            "lt-epg-axis",
                            crate::components::dom::div_s("lt-epg-ch-head field-hint", "Channel"),
                            ticks_view,
                        ),
                        kit::vlist_viewport(
                            "lt-epg-viewport",
                            "",
                            "TV guide timeline",
                            scroll_top,
                            vp_h,
                            k::dyn_v(Box::new(move || {
                                let s = start_utc.get();
                                let hrs = window_hours.get();
                                let span_secs = (hrs * 3600) as f64;
                                let end = s + hrs * 3600;
                                let now = ctx.clock_secs.get();
                                let now_pct = (now >= s && now <= end)
                                    .then(|| ((now - s) as f64 / span_secs) * 100.0);

                                let rows = filtered_rows.get();
                                let row_h = if app.density.get() == "compact" {
                                    46.0
                                } else {
                                    56.0
                                };
                                let win = calc_virtual_window(
                                    rows.len(),
                                    scroll_top.get(),
                                    vp_h.get(),
                                    row_h,
                                    5,
                                );
                                let mut vp_kids = Vec::with_capacity(win.end - win.start + 2);
                                vp_kids.push(kit::spacer(win.top_pad_px));
                                for row in &rows[win.start..win.end] {
                                    let ch = row.get("channel").unwrap_or(row);
                                    let cid = s_field(ch, &["id", "channel_id"]).to_string();
                                    let cname = s_field(ch, &["name", "channel_name"]).to_string();
                                    let cnum = f_field(ch, &["channel_number"]);
                                    let logo = s_field(ch, &["logo_signed_path"]);
                                    let mode = s_field(ch, &["epg_match_mode"]).to_string();
                                    let epg_cid = s_field(ch, &["epg_channel_id"]).to_string();
                                    let epg_disp =
                                        s_field(ch, &["epg_channel_display_name", "epg_xmltv_id"])
                                            .to_string();
                                    let tshift = i_field(ch, &["timeshift_mins"]);
                                    let dmins = i_field(ch, &["dummy_epg_block_mins"]).max(15);
                                    let playout_rev = i_field(row, &["playout_revision"]);
                                    let progs =
                                        arr_field(row, &["programmes", "programs", "items"])
                                            .to_vec();

                                    let mode_ed = if mode.is_empty() {
                                        "auto".to_string()
                                    } else {
                                        mode
                                    };
                                    let cid_ed = cid.clone();
                                    let cname_ed = cname.clone();
                                    let cid_w = cid.clone();
                                    let cname_w = cname.clone();
                                    let cname_wa = cname.clone();
                                    let cid_p = cid;
                                    let cname_p = cname.clone();

                                    let mut ch_meta =
                                        vec![dom::span_t("sensitive-text trunc", cname.clone())];
                                    if cnum > 0.0 || playout_rev > 0 {
                                        let num_s = if cnum > 0.0 {
                                            fmt_trimmed2(cnum)
                                        } else {
                                            "·".to_string()
                                        };
                                        ch_meta.push(crate::components::dom::el2(
                                            "lt-epg-ch-sub",
                                            dom::span_t("mono field-hint", num_s),
                                            if playout_rev > 0 {
                                                dom::span_t(
                                                    "badge mono",
                                                    crate::api::fmt_pre("v", &playout_rev),
                                                )
                                            } else {
                                                dom::empty()
                                            },
                                        ));
                                    }

                                    let ch_cell = crate::components::dom::el2(
                                        "lt-epg-ch-cell",
                                        dom::btn_kids(
                                            "lt-epg-ch-btn",
                                            String::new(),
                                            String::new(),
                                            Box::new(move || {
                                                selected_prog.set(None);
                                                is_playout.set(playout_rev > 0);
                                                edit_ch_id.set(cid_ed.clone());
                                                edit_ch_name.set(cname_ed.clone());
                                                edit_epg_mode.set(mode_ed.clone());
                                                edit_epg_ch_id.set(epg_cid.clone());
                                                edit_epg_display.set(epg_disp.clone());
                                                edit_timeshift.set(tshift.to_string());
                                                edit_dummy_mins.set(dmins.to_string());
                                                epg_pick_q.set(String::new());
                                                epg_pick_results.set(Vec::new());
                                            }),
                                            vec![
                                                kit::channel_avatar(&cname, logo, "sm"),
                                                dom::span_kids("lt-epg-ch-name", ch_meta),
                                            ],
                                        ),
                                        dom::btn_aria_boxed(
                                            "lt-epg-watch-btn",
                                            "▶".into(),
                                            if app.incognito.get() {
                                                "Play live channel".to_string()
                                            } else {
                                                crate::api::fmt_pre("Play live · ", &cname_wa)
                                            },
                                            "Play live".into(),
                                            false,
                                            Box::new(move || {
                                                ctx.watch_target.set(Some(json!({
                                                    "scope": "channel",
                                                    "id": cid_w,
                                                    "title": cname_w,
                                                })));
                                            }),
                                        ),
                                    );

                                    let mut track_kids: Vec<AnyView> = Vec::new();
                                    if let Some(np) = now_pct {
                                        track_kids.push(kit::abs_line("lt-epg-now-line", np));
                                    }
                                    for p in progs {
                                        let start = i_field(&p, &["start_utc"]);
                                        let stop = i_field(&p, &["stop_utc"]);
                                        let pstart = start.max(s);
                                        let pstop = stop.min(end);
                                        if pstop <= pstart {
                                            continue;
                                        }
                                        let left_pct = ((pstart - s) as f64 / span_secs) * 100.0;
                                        let width_pct = (((pstop - pstart) as f64 / span_secs)
                                            * 100.0)
                                            .max(2.0);
                                        let title = s_field(&p, &["title"]).to_string();
                                        let tip = if app.incognito.get() {
                                            String::new()
                                        } else {
                                            crate::api::sbuf!(
                                                title,
                                                " (",
                                                kit::fmt_epoch_hm(start),
                                                " – ",
                                                kit::fmt_epoch_hm(stop),
                                                ")"
                                            )
                                        };
                                        let is_now = start <= now && stop > now;
                                        let is_past = stop <= now;
                                        let p_cls = if is_now {
                                            "lt-epg-prog is-now"
                                        } else if is_past {
                                            "lt-epg-prog is-past"
                                        } else {
                                            "lt-epg-prog"
                                        };
                                        let cp = cid_p.clone();
                                        let cnp = cname_p.clone();
                                        track_kids.push(kit::btn_kids_pos(
                                            p_cls,
                                            crate::api::fmt_suf(&fmt_fixed2(left_pct), "%"),
                                            crate::api::fmt_suf(&fmt_fixed2(width_pct), "%"),
                                            tip,
                                            Box::new(move || {
                                                edit_ch_id.set(String::new());
                                                is_playout.set(playout_rev > 0);
                                                prog_ch_id.set(cp.clone());
                                                prog_ch_name.set(cnp.clone());
                                                selected_prog.set(Some(p.clone()));
                                            }),
                                            vec![dom::span_t("sensitive-text trunc", title)],
                                        ));
                                    }
                                    vp_kids.push(kit::row_height(
                                        "lt-epg-row",
                                        win.row_h,
                                        vec![ch_cell, dom::el("lt-epg-track", track_kids)],
                                    ));
                                }
                                vp_kids.push(kit::spacer(win.bottom_pad_px));
                                dom::el("", vp_kids)
                            })),
                        ),
                    ),
                ),
            )
        })),
    ]);

    let _ = fmt_fixed0(0.0);
    dom::el(
        "stack lt-view-stack",
        vec![
            dom::show_if(
                move || !guide_checked.get() && loading.get(),
                || kit::loading_box("Loading guide schedule…"),
            ),
            dom::hide_when(Box::new(move || hide_schedule.get()), heading_bar),
            err_view,
            dom::show_if(
                move || no_channels.get(),
                move || {
                    kit::provider_setup(app, "No channels in the guide",
                    "Connect a provider and sync channels in Sources & Clients. Add a TV guide there to see program times.")
                },
            ),
            automatch_panel,
            detail_sheet,
            dom::hide_when(Box::new(move || hide_schedule.get()), grid_card),
        ],
    )
}
