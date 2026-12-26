use super::{
    open_confirm, stat_strip, summarize_maint_detail, worker::open_transcode_confirm, MaintKind,
    MaintOutput, MaintState,
};
use crate::api::{arr_field, b_field, i_field, s_field};
use crate::components::dom as d;
use crate::json_lite::{json, Value};
use crate::state::{AppState, OpsTab, Route, SettingsTab};
use leptos::prelude::*;

fn open_hygiene_confirm(app: AppState) {
    open_confirm(
        app,
        (
            "Execute queue hygiene (Live)",
            "Processes stalled, malware-flagged, or failed transfers",
            "Enforces HnR obligations, protected tags, and shared hardlink safety before removing or quarantining transfers.",
            "Execute hygiene",
        ),
        None,
        (
            "POST",
            "/api/v1/hygiene/execute".to_string(),
            json!({ "dry_run": false }),
        ),
        "Live queue hygiene executed",
    );
}

fn disabled_module_note(app: AppState, mod_id: &'static str, label: &'static str) -> AnyView {
    d::show_if_boxed(
        Box::new(move || !app.modules.get().is_empty() && !app.is_module_running(mod_id)),
        Box::new(move || {
            crate::components::dom::el2(
                "auto-inline-note",
                d::span_t(
                    "field-hint",
                    crate::api::fmt_suf(label, " module is disabled."),
                ),
                d::btn("btn xs ghost", "Open settings", move || {
                    app.navigate(Route::Settings(SettingsTab::Setup))
                }),
            )
        }),
    )
}

pub(super) fn render(m: MaintState) -> AnyView {
    let MaintState {
        app,
        jobs,
        maint_busy,
        last_maint,
        transcode_jobs,
    } = m;

    let hygiene_card = crate::components::dom::el4("card auto-maint-card", crate::components::dom::el2("row", crate::components::dom::h3_s("card-title", "Queue Hygiene"), crate::components::dom::span_s("auto-meta-tag", "Dry-run first")), crate::components::dom::div_s("field-hint", "Evaluates stalled, failed, or malware-flagged downloads against HnR locks and shared hardlink safety."), d::dyn_v_boxed(Box::new(move || {
                let previewed = last_maint
                    .get()
                    .is_some_and(|o| o.kind == MaintKind::Hygiene && o.is_dry_run);
                if previewed {
                    d::empty()
                } else {
                    crate::components::dom::div_s("field-hint", "Run Preview Hygiene first to unlock live execution.")
                }
            })), crate::components::dom::el2("ops-action-bar mt-a", d::btn_busy_dis(
                        "btn sm primary",
                        "Preview Hygiene (Dry-Run)",
                        "Evaluating…",
                        Box::new(move || maint_busy.get() == Some("Preview Hygiene")),
                        Box::new(move || maint_busy.get().is_some()),
                        Box::new(move || {
                            m.run(
                                MaintKind::Hygiene,
                                "/api/v1/hygiene/evaluate",
                                json!({ "dry_run": true }),
                                "Preview Hygiene",
                                true,
                            );
                        }),
                    ), d::btn_dyn(
                        move || "btn sm danger",
                        move || {
                            maint_busy.get().is_some()
                                || !last_maint
                                    .get()
                                    .is_some_and(|o| o.kind == MaintKind::Hygiene && o.is_dry_run)
                        },
                        move || "Execute Hygiene (Live)".to_string(),
                        move || open_hygiene_confirm(app),
                    )));

    let subtitle_card = crate::components::dom::el4(
        "card auto-maint-card",
        crate::components::dom::el2(
            "row",
            crate::components::dom::h3_s("card-title", "Subtitle Missing Scan"),
            crate::components::dom::span_s("auto-meta-tag", "Dry-run"),
        ),
        crate::components::dom::div_s(
            "field-hint",
            "Scans imported library files to find missing sidecar or embedded subtitle tracks.",
        ),
        disabled_module_note(app, "media-subtitles", "media-subtitles"),
        crate::components::dom::el1(
            "ops-action-bar mt-a",
            d::btn_dyn(
                move || "btn sm primary",
                move || {
                    let ok =
                        app.modules.get().is_empty() || app.is_module_running("media-subtitles");
                    !ok || maint_busy.get().is_some()
                },
                move || {
                    if maint_busy.get() == Some("Subtitle Missing Scan") {
                        "Scanning…".to_string()
                    } else {
                        "Scan Missing Subtitles".to_string()
                    }
                },
                move || {
                    m.run(
                        MaintKind::Subtitles,
                        "/api/v1/subtitles/scan",
                        json!({ "dry_run": true }),
                        "Subtitle Missing Scan",
                        true,
                    );
                },
            ),
        ),
    );

    let transcode_card = d::show_if_boxed(
        Box::new(move || app.is_module_compiled("transcode")),
        Box::new(move || {
            d::el(
                "card auto-maint-card",
                vec![
                    crate::components::dom::el2("row", crate::components::dom::h3_s("card-title", "Transcode Planner"), crate::components::dom::span_s("auto-meta-tag", "Dry-run first")),
                    crate::components::dom::div_s("field-hint", "Plans codec upgrades and flags files requiring Copy-on-Write (nlink > 1 or HnR) vs In-Place Safe."),
                    disabled_module_note(app, "transcode", "transcode"),
                    d::dyn_v_boxed(Box::new(move || {
                        let has_eligible = !transcode_jobs.get().is_empty()
                            || jobs.get().iter().any(super::super::transcode_job_eligible);
                        if !has_eligible && app.is_module_running("transcode") {
                            crate::components::dom::div_s("field-hint", "Run Plan Transcodes first to queue eligible jobs.")
                        } else {
                            d::empty()
                        }
                    })),
                    crate::components::dom::el2("ops-action-bar mt-a", d::btn_dyn(
                                move || "btn sm primary",
                                move || {
                                    !app.is_module_running("transcode")
                                        || maint_busy.get().is_some()
                                },
                                move || {
                                    if maint_busy.get() == Some("Transcode Plan") {
                                        "Planning…".to_string()
                                    } else {
                                        "Plan Transcodes (Dry-Run)".to_string()
                                    }
                                },
                                move || {
                                    m.run(
                                        MaintKind::Transcode,
                                        "/api/v1/transcode/plan",
                                        json!({ "dry_run": true }),
                                        "Transcode Plan",
                                        true,
                                    );
                                },
                            ), d::btn_dyn(
                                move || "btn sm danger",
                                move || {
                                    let has_eligible = !transcode_jobs.get().is_empty()
                                        || jobs
                                            .get()
                                            .iter()
                                            .any(super::super::transcode_job_eligible);
                                    !app.is_module_running("transcode")
                                        || maint_busy.get().is_some()
                                        || !has_eligible
                                },
                                move || "Execute First (Live)".to_string(),
                                move || {
                                    if let Some(first) =
                                        transcode_jobs.get_untracked().into_iter().next()
                                    {
                                        open_transcode_confirm(app, first);
                                        return;
                                    }
                                    if let Some(qjob) = jobs
                                        .get_untracked()
                                        .into_iter()
                                        .find(super::super::transcode_job_eligible)
                                    {
                                        let jid = s_field(&qjob, &["id"]).to_string();
                                        if !jid.is_empty() {
                                            open_transcode_confirm(
                                                app,
                                                json!({ "job_id": jid, "dry_run": false }),
                                            );
                                            return;
                                        }
                                    }
                                    app.toast(
                                        "warn",
                                        "No eligible queued/pending transcode job found. Run Plan Transcodes first.",
                                    );
                                },
                            )),
                ],
            )
        }),
    );

    let integrity_card = d::show_if_boxed(
        Box::new(move || app.is_module_compiled("integrity")),
        Box::new(move || {
            crate::components::dom::el4("card auto-maint-card", crate::components::dom::el2("row", crate::components::dom::h3_s("card-title", "Media Integrity Scan"), crate::components::dom::span_s("auto-meta-tag", "Read-only scan")), crate::components::dom::div_s("field-hint", "Verifies file existence, byte sizes, and container magic headers without mutating files."), disabled_module_note(app, "integrity", "integrity"), crate::components::dom::el1("ops-action-bar mt-a", d::btn_dyn(
                            move || "btn sm primary",
                            move || {
                                !app.is_module_running("integrity") || maint_busy.get().is_some()
                            },
                            move || {
                                if maint_busy.get() == Some("Integrity Scan") {
                                    "Scanning…".to_string()
                                } else {
                                    "Run Integrity Scan".to_string()
                                }
                            },
                            move || {
                                m.run(
                                    MaintKind::Integrity,
                                    "/api/v1/integrity/scan",
                                    json!({}),
                                    "Integrity Scan",
                                    true,
                                );
                            },
                        )))
        }),
    );

    let planned_table = d::show_if_boxed(
        Box::new(move || app.is_module_compiled("transcode") && !transcode_jobs.get().is_empty()),
        Box::new(move || {
            d::dyn_v_boxed(Box::new(move || {
                let tjobs = transcode_jobs.get();
                let count = tjobs.len();
                let rows: Vec<AnyView> = tjobs
                    .into_iter()
                    .map(|tj| {
                        let src = s_field(&tj, &["source_path"]).to_string();
                        let codec = s_field(&tj, &["target_codec"]).to_string();
                        let cow = b_field(&tj, &["copy_on_write_required"]);
                        let st = s_field(&tj, &["status"]).replace('_', " ");
                        let tj_exec = tj;
                        d::tr_cells(vec![
                            d::td_v("", d::span_t("sensitive-text mono auto-wrap", src)),
                            d::td_v("", d::span_t("mono", codec)),
                            d::td_v(
                                "",
                                d::status_badge(
                                    if cow { "warn" } else { "ok" },
                                    if cow { "CoW Required" } else { "In-Place Safe" }.to_string(),
                                ),
                            ),
                            d::td_t("", st),
                            d::td_v(
                                "",
                                d::btn_dyn(
                                    move || "btn xs danger",
                                    move || !app.is_module_running("transcode"),
                                    move || "Execute (Live)".to_string(),
                                    move || open_transcode_confirm(app, tj_exec.clone()),
                                ),
                            ),
                        ])
                    })
                    .collect();

                crate::components::dom::el2(
                    "card",
                    crate::components::dom::el2(
                        "row",
                        d::h3_t(
                            "card-title",
                            crate::api::fmt_wrap("Planned Transcode Jobs (", &count, ")"),
                        ),
                        d::btn("btn xs ghost", "Clear", move || {
                            transcode_jobs.set(Vec::new())
                        }),
                    ),
                    d::table_wrap(
                        &["Source Path", "Codec", "Safety", "Status", "Action"],
                        "scroll-md",
                        rows,
                    ),
                )
            }))
        }),
    );

    let output_card = d::dyn_v_boxed(Box::new(move || match last_maint.get() {
        None => d::empty(),
        Some(out) => render_output(app, out, last_maint),
    }));

    crate::components::dom::el3(
        "stack",
        crate::components::dom::el4(
            "auto-maint-grid",
            hygiene_card,
            subtitle_card,
            transcode_card,
            integrity_card,
        ),
        planned_table,
        output_card,
    )
}

fn render_output(
    app: AppState,
    out: MaintOutput,
    last_maint: RwSignal<Option<MaintOutput>>,
) -> AnyView {
    let v = out.data;
    let raw_clone = v.clone();
    let (summary_text, tone) = summarize_maint_detail(out.kind, &v);
    let deferred = b_field(&v, &["deferred"]);

    let body_view = if deferred {
        let reason = s_field(&v, &["reason"]).to_string();
        d::el_role(
            "ops-callout warn",
            "status",
            String::new(),
            false,
            vec![
                crate::components::dom::el3("stack g-4 mw-0 f-240", crate::components::dom::strong_s("Maintenance Paused During Active Plex Playback"), d::div_t("field-hint sensitive-text", reason), crate::components::dom::div_s("field-hint", "Routine maintenance resumes automatically once Plex playback ends, or you can allow maintenance during playback in Manage → Plex.")),
                crate::components::dom::el1("ops-action-bar", d::btn(
                        "btn xs",
                        "Open Plex",
                        Box::new(move || app.navigate(Route::Ops(OpsTab::Plex))),
                    )),
            ],
        )
    } else {
        match out.kind {
            MaintKind::Hygiene => {
                let eval = i_field(&v, &["evaluated"]);
                let flagged = i_field(&v, &["flagged"]);
                let removed = i_field(&v, &["removed_count"]);
                let quar = i_field(&v, &["quarantined_count"]);
                let hnr = i_field(&v, &["hnr_locked_count"]);
                let bl = i_field(&v, &["blocklisted_count"]);
                let skipped = i_field(&v, &["skipped_count"]);
                let outcomes = arr_field(&v, &["outcomes"]).to_vec();
                let detail = if outcomes.is_empty() {
                    crate::components::dom::div_s(
                        "field-hint",
                        "No transfers required hygiene intervention.",
                    )
                } else {
                    let rows: Vec<AnyView> = outcomes
                        .into_iter()
                        .take(100)
                        .map(|o| {
                            d::tr_cells(vec![
                                d::td_v(
                                    "",
                                    d::span_t(
                                        "sensitive-text auto-wrap",
                                        s_field(&o, &["release_title", "info_hash"]).to_string(),
                                    ),
                                ),
                                d::td_t(
                                    "",
                                    match s_field(&o, &["category"]) {
                                        "" => "—".to_string(),
                                        c => c.to_string(),
                                    },
                                ),
                                d::td_t("", s_field(&o, &["verdict"]).replace('_', " ")),
                                d::td_t("", s_field(&o, &["action_taken"]).replace('_', " ")),
                                d::td_t("sensitive-text", s_field(&o, &["reason"]).to_string()),
                            ])
                        })
                        .collect();
                    d::table_wrap(
                        &["Release", "Category", "Verdict", "Action", "Reason"],
                        "scroll-md",
                        rows,
                    )
                };
                crate::components::dom::el2(
                    "stack g-8",
                    stat_strip(vec![
                        ("Evaluated", eval.to_string(), false),
                        ("Flagged", flagged.to_string(), flagged > 0),
                        ("Removed", removed.to_string(), false),
                        ("Quarantined", quar.to_string(), false),
                        ("HnR protected", hnr.to_string(), false),
                        ("Blocklisted", bl.to_string(), false),
                        ("Skipped", skipped.to_string(), false),
                    ]),
                    detail,
                )
            }
            MaintKind::Subtitles => {
                let scanned = i_field(&v, &["scanned_files"]);
                let missing = i_field(&v, &["missing_count"]);
                let queued = i_field(&v, &["queued_count"]);
                let ms = i_field(&v, &["duration_ms"]);
                let mut items = arr_field(&v, &["items"]).to_vec();
                crate::api::sort_slice_by_key(&mut items, |it| {
                    arr_field(it, &["missing_languages"]).is_empty()
                });
                let detail = if items.is_empty() {
                    crate::components::dom::div_s("field-hint", "No library media files scanned.")
                } else {
                    let rows: Vec<AnyView> = items
                        .into_iter()
                        .take(100)
                        .map(|it| {
                            let fname = s_field(&it, &["file_name", "path"]).to_string();
                            let ep = s_field(&it, &["episode_code"]).to_string();
                            let present_cnt = arr_field(&it, &["present"]).len();
                            let miss_langs: Vec<String> = arr_field(&it, &["missing_languages"])
                                .iter()
                                .filter_map(Value::as_str)
                                .map(ToString::to_string)
                                .collect();
                            let has_missing = !miss_langs.is_empty();
                            d::tr_cells(vec![
                                d::td_v(
                                    "",
                                    crate::components::dom::el2(
                                        "flex g-4",
                                        crate::components::verification::file_badge(&it),
                                        d::span_t("sensitive-text mono auto-wrap", fname),
                                    ),
                                ),
                                d::td_t("mono", if ep.is_empty() { "—".to_string() } else { ep }),
                                d::td_t("mono", crate::api::fmt_suf(&present_cnt, " track(s)")),
                                d::td_v(
                                    "",
                                    if has_missing {
                                        d::status_badge("warn", miss_langs.join(", "))
                                    } else {
                                        crate::components::dom::badge_s("ok", "Complete")
                                    },
                                ),
                            ])
                        })
                        .collect();
                    d::table_wrap(
                        &["File", "Episode", "Present", "Missing Languages"],
                        "scroll-md",
                        rows,
                    )
                };
                crate::components::dom::el2(
                    "stack g-8",
                    stat_strip(vec![
                        ("Scanned", scanned.to_string(), false),
                        ("Missing", missing.to_string(), missing > 0),
                        ("Queued", queued.to_string(), false),
                        ("Duration", crate::api::fmt_suf(&ms, " ms"), false),
                    ]),
                    detail,
                )
            }
            MaintKind::Transcode => {
                let codec = s_field(&v, &["target_codec"]).to_string();
                let total = i_field(&v, &["total_files"]);
                let tjobs = arr_field(&v, &["jobs"]);
                let cow_cnt = tjobs
                    .iter()
                    .filter(|j| b_field(j, &["copy_on_write_required"]))
                    .count();
                let safe_cnt = tjobs.len().saturating_sub(cow_cnt);
                stat_strip(vec![
                    ("Target codec", codec, false),
                    ("Evaluated", total.to_string(), false),
                    ("CoW required", cow_cnt.to_string(), cow_cnt > 0),
                    ("In-place safe", safe_cnt.to_string(), false),
                ])
            }
            MaintKind::Integrity => {
                let scanned = i_field(&v, &["scanned"]);
                let total = i_field(&v, &["total_library_files"]);
                let healthy = i_field(&v, &["healthy"]);
                let corrupt = i_field(&v, &["corrupt"]);
                let ms = i_field(&v, &["duration_ms"]);
                let mut results = arr_field(&v, &["results"]).to_vec();
                crate::api::sort_slice_by_key(&mut results, |r| b_field(r, &["healthy"]));
                let mut kids = vec![stat_strip(vec![
                    ("Scanned", crate::api::sbuf!(scanned, "/", total), false),
                    ("Healthy", healthy.to_string(), false),
                    ("Corrupt", corrupt.to_string(), corrupt > 0),
                    ("Duration", crate::api::fmt_suf(&ms, " ms"), false),
                ])];
                if !results.is_empty() {
                    let rows: Vec<AnyView> = results
                        .into_iter()
                        .take(100)
                        .map(|r| {
                            let path = s_field(&r, &["path"]).to_string();
                            let ok = b_field(&r, &["healthy"]);
                            let detail = s_field(&r, &["detail"]).to_string();
                            let reacquire = b_field(&r, &["reacquire_recommended"]);
                            d::tr_cells(vec![
                                d::td_v("", d::span_t("sensitive-text mono auto-wrap", path)),
                                d::td_v(
                                    "",
                                    d::status_badge(
                                        if ok { "ok" } else { "danger" },
                                        if ok {
                                            "Healthy"
                                        } else if reacquire {
                                            "Corrupt (Reacquire)"
                                        } else {
                                            "Corrupt"
                                        }
                                        .to_string(),
                                    ),
                                ),
                                d::td_t("sensitive-text", detail),
                            ])
                        })
                        .collect();
                    kids.push(d::table_wrap(
                        &["Media File", "Status", "Detail"],
                        "scroll-md",
                        rows,
                    ));
                }
                d::el("stack g-8", kids)
            }
        }
    };

    crate::components::dom::el3(
        "card",
        crate::components::dom::el2(
            "row",
            crate::components::dom::el3(
                "flex wrap g-8",
                d::h3_t("card-title", crate::api::fmt_pre("Output: ", &out.label)),
                d::span_t(
                    "auto-meta-tag",
                    if out.is_dry_run { "Dry-Run" } else { "Live" }.to_string(),
                ),
                d::status_badge(tone, summary_text),
            ),
            d::btn("btn xs ghost", "Dismiss", move || last_maint.set(None)),
        ),
        body_view,
        d::raw_json(raw_clone, "Inspect raw maintenance JSON"),
    )
}
