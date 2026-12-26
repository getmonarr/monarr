use super::{
    bundle_target_label, format_time_badge, open_confirm, policy_review_tokens, retention_due,
    retention_exec_preview_ready, RetentionState,
};
use crate::api::{arr_field, b_field, i_field, s_field, spawn_req_cb, spawn_req_res, url_encode};
use crate::components::dom as d;
use crate::json_lite::{json, Value};
use crate::state::{AppState, Route, SettingsTab};
use leptos::prelude::*;

fn retention_status_meta(status: &str) -> (&'static str, &'static str) {
    match status.trim().to_ascii_lowercase().as_str() {
        "queued" => ("warn", "Queued"),
        "blocked" => ("info", "Protected"),
        "pruned" => ("ok", "Pruned"),
        "cancelled" | "canceled" => ("info", "Exempt"),
        _ => ("info", "Unknown"),
    }
}

fn open_retention_confirm(app: AppState, preview: Value, total_q: usize, due_q: usize) {
    let rd = s_field(&preview, &["review_digest"]).to_string();
    let pd = s_field(&preview, &["policy_digest"]).to_string();
    let subtitle = if due_q > 0 {
        crate::api::sbuf!(
            "Applies reviewed removals to ",
            due_q,
            " due item(s) (",
            total_q,
            " total queued)"
        )
    } else {
        crate::api::fmt_wrap(
            "Evaluates ",
            &total_q,
            " queued retention item(s) for due removal",
        )
    };
    open_confirm(
        app,
        (
            "Execute retention queue (Live)",
            &subtitle,
            "Enforces HnR locks, hardlink (nlink > 1) safety, and watch-telemetry TOCTOU checks using the previewed review receipt.",
            "Execute retention",
        ),
        None,
        (
            "POST",
            "/api/v1/retention/queue/execute".to_string(),
            json!({
                "dry_run": false,
                "review_digest": rd,
                "policy_digest": pd,
            }),
        ),
        "Retention queue executed",
    );
}

fn open_policy_apply_confirm(app: AppState, preview: Value) {
    let bundle_id = s_field(&preview, &["bundle_id"]).to_string();
    let pname = s_field(&preview, &["profile_name", "bundle_id"]).to_string();
    let summary = s_field(&preview, &["drift_summary"]).to_string();
    let Some((review_id, preview_rev, digest)) = policy_review_tokens(&preview) else {
        app.toast("warn", "Run Preview sync first to obtain a review token.");
        return;
    };
    let mut payload = crate::json_lite::Map::new();
    payload.insert("bundle_id".into(), json!(bundle_id));
    payload.insert("dry_run".into(), json!(false));
    if !review_id.is_empty() {
        payload.insert("review_id".into(), json!(review_id));
    }
    if !preview_rev.is_empty() {
        payload.insert("local_preview_revision".into(), json!(preview_rev));
    }
    if !digest.is_empty() {
        payload.insert("content_digest".into(), json!(digest));
    }
    let blast = if summary.is_empty() {
        "Updates Monarr scoring/quality definitions using the reviewed bundle snapshot."
    } else {
        &summary
    };
    open_confirm(
        app,
        (
            &crate::api::fmt_pre("Apply policy bundle — ", &pname),
            "Applies the previewed quality profile & custom formats",
            blast,
            "Apply sync",
        ),
        None,
        (
            "POST",
            "/api/v1/policy/sync".to_string(),
            Value::Object(payload),
        ),
        "Policy bundle synced",
    );
}

pub(super) fn render(r: RetentionState) -> AnyView {
    let RetentionState {
        app,
        retention_q,
        retention_rules,
        bundles,
        notifs,
        retention_busy,
        retention_exec_busy,
        retention_preview,
        retention_exec_preview,
        exempting_id,
        syncing_bundle_id,
        bundle_sync_preview,
    } = r;

    // Left Column: Unwatched Retention (Evaluate -> Preview due -> Execute Live)
    let left_col = d::dyn_v_boxed(Box::new(move || {
        let rq = retention_q.get();
        let total_q = rq.len();
        let due_q = rq.iter().filter(|row| retention_due(row)).count();
        let rules = retention_rules.get();
        let exec_prev = retention_exec_preview.get();
        let exec_ready = exec_prev.as_ref().is_some_and(retention_exec_preview_ready);

        let mut kids = vec![
            crate::components::dom::el1("row", crate::components::dom::el2("mw-0 f-1", crate::components::dom::h3_s("card-title", "Unwatched Retention"), d::div_t(
                            "card-sub",
                            crate::api::sbuf!(due_q, " due · ", total_q, " queued · ", rules.len(), " rule(s)"),
                        ))),
            crate::components::dom::div_s("field-hint", "Evaluate candidates in Dry-Run, preview due removals to lock a review receipt, then confirm live execution. HnR locks and shared hardlinks always fail-close."),
            crate::components::dom::el3("ops-action-bar", d::btn_busy_lbl(
                        "btn sm",
                        "Evaluate candidates (Dry-Run)",
                        "Evaluating…",
                        Box::new(move || retention_busy.get()),
                        Box::new(move || {
                            spawn_req_cb(
                                app,
                                "POST",
                                "/api/v1/retention/evaluate".to_string(),
                                Some(json!({ "dry_run": true })),
                                Some(retention_busy),
                                "Retention evaluation failed",
                                Box::new(move |v| {
                                    let _ = retention_preview.try_set(Some(v));
                                    app.toast("ok", "Retention candidate evaluation complete");
                                }),
                            );
                        }),
                    ), d::btn_busy_dis(
                        "btn sm primary",
                        "Preview due removals",
                        "Previewing…",
                        Box::new(move || retention_exec_busy.get()),
                        Box::new(move || total_q == 0 || retention_exec_busy.get()),
                        Box::new(move || {
                            spawn_req_cb(
                                app,
                                "POST",
                                "/api/v1/retention/queue/execute".to_string(),
                                Some(json!({ "dry_run": true })),
                                Some(retention_exec_busy),
                                "Preview failed",
                                Box::new(move |v| {
                                    let _ = retention_exec_preview.try_set(Some(v));
                                    app.toast("ok", "Retention execution preview ready");
                                }),
                            );
                        }),
                    ), d::btn_dyn(
                        move || "btn sm danger",
                        move || !exec_ready || total_q == 0,
                        move || {
                            if total_q > 0 {
                                crate::api::fmt_wrap("Execute due removals (Live · ", &due_q, ")")
                            } else {
                                "Execute due removals (Live)".to_string()
                            }
                        },
                        move || {
                            if let Some(prev) = retention_exec_preview.get_untracked() {
                                if retention_exec_preview_ready(&prev) {
                                    open_retention_confirm(app, prev, total_q, due_q);
                                }
                            }
                        },
                    )),
        ];

        if !exec_ready {
            kids.push(d::div_t(
                "field-hint",
                if total_q == 0 {
                    "Nothing is queued for removal — live execution stays locked.".to_string()
                } else {
                    "Run Preview due removals first to generate a server review receipt."
                        .to_string()
                },
            ));
        }

        if let Some(ep) = exec_prev {
            let eval = i_field(&ep, &["evaluated"]);
            let ready_ok = retention_exec_preview_ready(&ep);
            let decisions = arr_field(&ep, &["decisions"]).len();
            let raw_ep = ep;
            kids.push(crate::components::dom::el2(
                if ready_ok {
                    "ops-callout ok"
                } else {
                    "ops-callout warn"
                },
                crate::components::dom::el3(
                    "f-1 mw-0 stack g-4",
                    d::strong_t(if ready_ok {
                        "Execution receipt ready".to_string()
                    } else {
                        "Execution preview incomplete — missing review digests".to_string()
                    }),
                    d::div_t(
                        "field-hint mono",
                        crate::api::sbuf!("Evaluated: ", eval, " · Decisions: ", decisions),
                    ),
                    d::raw_json(raw_ep, "Inspect raw execution preview JSON"),
                ),
                d::btn("btn xs ghost", "Dismiss", move || {
                    retention_exec_preview.set(None)
                }),
            ));
        }

        if let Some(prev) = retention_preview.get() {
            let thresh = i_field(&prev, &["threshold_days"]);
            let total_eval = i_field(&prev, &["total_evaluated"]);
            let eligible = i_field(&prev, &["eligible_count"]);
            let blocked = i_field(&prev, &["blocked_by_safety_count"]);
            let cands = arr_field(&prev, &["candidates"]).to_vec();
            let raw_prev = prev;
            let body = if cands.is_empty() {
                crate::components::dom::div_s(
                    "field-hint",
                    "No catalog items exceeded the unwatched retention threshold.",
                )
            } else {
                let rows: Vec<AnyView> = cands
                    .into_iter()
                    .take(100)
                    .map(|c| {
                        let title = s_field(&c, &["title", "catalog_item_id"]).to_string();
                        let days = i_field(&c, &["unwatched_days"]);
                        let is_elig = b_field(&c, &["eligible"]);
                        let action = s_field(&c, &["action"]).replace('_', " ");
                        let safety = c.get("safety");
                        let hnr = safety.is_some_and(|s| b_field(s, &["hnr_locked"]));
                        let nlink = safety.map_or(1, |s| i_field(s, &["hardlink_count"]));
                        let safety_txt = if hnr && nlink > 1 {
                            crate::api::fmt_pre("HnR + nlink:", &nlink)
                        } else if hnr {
                            "HnR locked".to_string()
                        } else if nlink > 1 {
                            crate::api::fmt_wrap("Hardlinks (", &nlink, ")")
                        } else {
                            "No locks".to_string()
                        };
                        d::tr_cells(vec![
                            d::td_v("", d::span_t("sensitive-text auto-wrap", title)),
                            d::td_t("mono", crate::api::fmt_suf(&days, "d")),
                            d::td_t("", safety_txt),
                            d::td_v(
                                "",
                                d::status_badge(
                                    if is_elig { "warn" } else { "ok" },
                                    if is_elig { "Eligible" } else { "Protected" }.to_string(),
                                ),
                            ),
                            d::td_t("mono", action),
                        ])
                    })
                    .collect();
                d::table_wrap(
                    &["Title", "Unwatched", "Safety", "Verdict", "Action"],
                    "scroll-md",
                    rows,
                )
            };
            kids.push(crate::components::dom::el3(
                "stack g-6",
                crate::components::dom::el2(
                    "row",
                    d::div_t(
                        "field-hint mono",
                        crate::api::sbuf!(
                            "Candidate preview · ",
                            thresh,
                            "d threshold · ",
                            total_eval,
                            " evaluated · ",
                            eligible,
                            " eligible · ",
                            blocked,
                            " safety-blocked"
                        ),
                    ),
                    d::btn("btn xs ghost", "Dismiss", move || {
                        retention_preview.set(None)
                    }),
                ),
                body,
                d::raw_json(raw_prev, "Inspect raw candidate JSON"),
            ));
        }

        // Retention Queue List
        if rq.is_empty() {
            kids.push(d::empty_state(
                "Retention queue is clear",
                "Use Evaluate candidates (Dry-Run) above to inspect unwatched items.",
            ));
        } else {
            let rows: Vec<AnyView> = rq
                .into_iter()
                .map(|item| {
                    let is_due = retention_due(&item);
                    let id = s_field(&item, &["id", "catalog_item_id"]).to_string();
                    let title = s_field(&item, &["title", "catalog_item_id"]).to_string();
                    let status = s_field(&item, &["status"]).to_string();
                    let (st_tone, st_lbl) = retention_status_meta(&status);
                    let (elig_lbl, elig_tip) = format_time_badge(s_field(&item, &["eligible_at"]));
                    let reasons = item
                        .get("verdict_json")
                        .map(|vj| {
                            arr_field(vj, &["reasons"])
                                .iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join("; ")
                        })
                        .unwrap_or_default();

                    let mut top_row = vec![crate::components::dom::el2(
                        "flex wrap g-6 mw-0 f-1",
                        d::span_t("sensitive-text fw-600", title),
                        d::status_badge(
                            if is_due { "warn" } else { st_tone },
                            if is_due { "Due now" } else { st_lbl }.to_string(),
                        ),
                    )];
                    if !id.is_empty() {
                        let id_dis = id.clone();
                        let id_clk = id;
                        top_row.push(d::btn_busy_lbl(
                            "btn xs",
                            "Exempt",
                            "Exempting…",
                            Box::new(move || {
                                exempting_id.get().as_deref() == Some(id_dis.as_str())
                            }),
                            Box::new(move || {
                                let rid = id_clk.clone();
                                let _ = exempting_id.try_set(Some(rid.clone()));
                                spawn_req_res(
                                    "POST",
                                    crate::api::fmt_wrap(
                                        "/api/v1/retention/items/",
                                        &url_encode(&rid),
                                        "/exempt",
                                    ),
                                    Some(json!({ "exempt": true })),
                                    Box::new(move |res| {
                                        let _ = exempting_id.try_set(None);
                                        match res {
                                            Ok(_) => {
                                                app.toast(
                                                    "ok",
                                                    "Item marked exempt from retention",
                                                );
                                                app.trigger_refresh();
                                            }
                                            Err(e) => app.toast("danger", e.to_string()),
                                        }
                                    }),
                                );
                            }),
                        ));
                    }
                    let mut row_kids = vec![
                        d::el("row", top_row),
                        super::super::div_safe_title(
                            app,
                            if is_due {
                                "field-hint mono wrong-text"
                            } else {
                                "field-hint mono"
                            },
                            elig_tip,
                            if elig_lbl.is_empty() {
                                "Eligible: immediate".to_string()
                            } else {
                                crate::api::fmt_pre("Eligible: ", &elig_lbl)
                            },
                        ),
                    ];
                    if !reasons.is_empty() {
                        row_kids.push(d::div_t("field-hint sensitive-text", reasons));
                    }
                    d::el(
                        if is_due {
                            "auto-net-row fault"
                        } else {
                            "auto-net-row"
                        },
                        row_kids,
                    )
                })
                .collect();
            kids.push(d::el("stack g-6", rows));
        }

        if !rules.is_empty() {
            let mut rkids = vec![crate::components::dom::div_s(
                "field-label",
                "Configured Retention Rules",
            )];
            rkids.extend(rules.into_iter().map(|rule| {
                let rname = s_field(&rule, &["name"]).to_string();
                let kind = bundle_target_label(s_field(&rule, &["media_kind"]));
                let days = i_field(&rule, &["min_unwatched_days"]);
                let grace = i_field(&rule, &["grace_days"]);
                let enabled = b_field(&rule, &["enabled"]);
                let dry = b_field(&rule, &["dry_run"]);
                let mut right = Vec::new();
                if dry {
                    right.push(crate::components::dom::span_s("auto-meta-tag", "Dry-Run"));
                }
                right.push(d::status_badge(
                    if enabled { "ok" } else { "info" },
                    if enabled { "Enabled" } else { "Paused" }.to_string(),
                ));
                crate::components::dom::el2(
                    "auto-list-row",
                    crate::components::dom::el2(
                        "mw-0 f-1",
                        d::div_t("fw-600 sensitive-text", rname),
                        d::div_t(
                            "field-hint mono",
                            crate::api::sbuf!(
                                kind,
                                " · ≥",
                                days,
                                "d unwatched · ",
                                grace,
                                "d grace"
                            ),
                        ),
                    ),
                    d::el("flex g-6", right),
                )
            }));
            kids.push(d::el("stack g-6", rkids));
        }

        d::el("card", kids)
    }));

    // Right Column: Policy Bundles (Preview -> Reviewed Apply) & Notification Channels
    let right_col = d::dyn_v_boxed(Box::new(move || {
        let blist = bundles.get();
        let nlist = notifs.get();
        let b_len = blist.len();
        let n_len = nlist.len();

        let mut kids = vec![crate::components::dom::el2(
            "mw-0",
            d::h3_t(
                "card-title",
                crate::api::fmt_wrap("Policy Bundles (", &b_len, ")"),
            ),
            crate::components::dom::div_s(
                "card-sub",
                "TRaSH Guides / Monarr scoring & quality preset bundles",
            ),
        )];

        if blist.is_empty() {
            kids.push(d::empty_state(
                "No policy bundles loaded",
                "Enable policy-sync in Settings → Setup to inspect quality bundles.",
            ));
        } else {
            let rows: Vec<AnyView> = blist
                .into_iter()
                .map(|b| {
                    let spec = b.get("spec");
                    let prof = b.get("profile");
                    let id = spec.map_or("", |s| s_field(s, &["id"]));
                    let id = if id.is_empty() {
                        s_field(&b, &["id"])
                    } else {
                        id
                    }
                    .to_string();
                    let name = spec.map_or("", |s| s_field(s, &["name"]));
                    let name = if name.is_empty() {
                        s_field(&b, &["name", "id"])
                    } else {
                        name
                    }
                    .to_string();
                    let source = spec.map_or("", |s| s_field(s, &["source"]));
                    let target = spec.map_or("", |s| s_field(s, &["target_kind"]));
                    let target_disp = bundle_target_label(if target.is_empty() {
                        s_field(&b, &["target_kind", "scope"])
                    } else {
                        target
                    });
                    let prof_name = spec.map_or("", |s| s_field(s, &["profile_name"]));
                    let prof_name = if prof_name.is_empty() {
                        prof.map_or("", |p| s_field(p, &["name"]))
                    } else {
                        prof_name
                    }
                    .to_string();
                    let rev = spec.map_or("", |s| s_field(s, &["revision"])).to_string();
                    let synced_rev = s_field(&b, &["synced_revision"]).to_string();
                    let drift = b_field(&b, &["drift_detected"]);
                    let rule_cnt = {
                        let sc = spec.map_or(0, |s| i_field(s, &["custom_format_count"]));
                        if sc > 0 {
                            sc as usize
                        } else if let Some(p) = prof {
                            arr_field(p, &["custom_formats"]).len()
                        } else {
                            i_field(&b, &["rule_count"]).max(0) as usize
                        }
                    };
                    let (st_tone, st_lbl) = if !synced_rev.is_empty() && !drift {
                        ("ok", crate::api::fmt_pre("Synced · ", &synced_rev))
                    } else if !synced_rev.is_empty() && drift {
                        ("warn", "Drift detected".to_string())
                    } else {
                        ("info", "Available preset".to_string())
                    };
                    let mut meta = vec![target_disp, crate::api::fmt_suf(&rule_cnt, " rules")];
                    if !rev.is_empty() {
                        meta.push(crate::api::fmt_pre("v", &rev));
                    }
                    if !source.is_empty() {
                        meta.push(source.to_string());
                    }
                    if !prof_name.is_empty() {
                        meta.push(crate::api::fmt_pre("Profile: ", &prof_name));
                    }

                    let mut right = vec![d::status_badge(st_tone, st_lbl)];
                    if !id.is_empty() {
                        let bid_dis = id.clone();
                        let bid_clk = id;
                        right.push(d::btn_busy_lbl(
                            "btn xs",
                            "Preview sync",
                            "Previewing…",
                            Box::new(move || {
                                syncing_bundle_id.get().as_deref() == Some(bid_dis.as_str())
                            }),
                            Box::new(move || {
                                let bid = bid_clk.clone();
                                let _ = syncing_bundle_id.try_set(Some(bid.clone()));
                                spawn_req_res(
                                    "POST",
                                    "/api/v1/policy/sync".to_string(),
                                    Some(json!({ "bundle_id": bid, "dry_run": true })),
                                    Box::new(move |res| {
                                        let _ = syncing_bundle_id.try_set(None);
                                        match res {
                                            Ok(v) => {
                                                let _ = bundle_sync_preview.try_set(Some(v));
                                                app.toast("ok", "Policy dry-run preview ready");
                                            }
                                            Err(e) => app.toast("danger", e.to_string()),
                                        }
                                    }),
                                );
                            }),
                        ));
                    }

                    crate::components::dom::el2(
                        if drift {
                            "auto-net-row fault"
                        } else {
                            "auto-net-row"
                        },
                        crate::components::dom::el2(
                            "row",
                            d::strong_t(name),
                            d::el("flex wrap g-6", right),
                        ),
                        d::div_t("field-hint mono", meta.join(" · ")),
                    )
                })
                .collect();
            kids.push(d::el("stack g-6", rows));
        }

        if let Some(sp) = bundle_sync_preview.get() {
            let bname = s_field(&sp, &["profile_name", "bundle_id"]).to_string();
            let sum = s_field(&sp, &["drift_summary"]).to_string();
            let cf_cnt = i_field(&sp, &["custom_format_count"]);
            let can_apply = policy_review_tokens(&sp).is_some();
            let sp_apply = sp;
            let mut actions = vec![d::btn("btn xs ghost", "Dismiss", move || {
                bundle_sync_preview.set(None)
            })];
            if can_apply {
                actions.insert(
                    0,
                    d::btn("btn xs primary", "Apply sync (Live)", move || {
                        open_policy_apply_confirm(app, sp_apply.clone())
                    }),
                );
            }
            kids.push(crate::components::dom::el2(
                "ops-callout info",
                crate::components::dom::el2(
                    "f-1 mw-0",
                    d::strong_t(crate::api::fmt_pre("Bundle dry-run: ", &bname)),
                    d::div_t(
                        "field-hint",
                        crate::api::sbuf!(cf_cnt, " custom formats · ", sum),
                    ),
                ),
                d::el("flex wrap g-6", actions),
            ));
        }

        // Notification Channels
        let notif_body = if !app.is_module_running("notifications") {
            crate::components::dom::div_s("field-hint", "Notifications module is disabled.")
        } else if nlist.is_empty() {
            crate::components::dom::div_s("field-hint", "No notification channels configured.")
        } else {
            let rows: Vec<AnyView> = nlist
                .into_iter()
                .map(|ch| {
                    let cname = s_field(&ch, &["name", "id"]).to_string();
                    let ckind = s_field(&ch, &["kind"]).to_string();
                    let enabled = b_field(&ch, &["enabled"]);
                    let err = s_field(&ch, &["last_error"]).to_string();
                    let mut left = vec![crate::components::dom::el2(
                        "flex wrap g-6",
                        d::span_t("sensitive-text fw-600", cname),
                        if !ckind.is_empty() {
                            d::span_t("mono field-hint", ckind)
                        } else {
                            d::empty()
                        },
                    )];
                    if !err.is_empty() {
                        left.push(d::div_t("field-hint sensitive-text wrong-text", err));
                    }
                    crate::components::dom::el2(
                        "auto-list-row",
                        d::el("mw-0 f-1", left),
                        d::status_badge(
                            if enabled { "ok" } else { "info" },
                            if enabled { "Enabled" } else { "Disabled" }.to_string(),
                        ),
                    )
                })
                .collect();
            d::el("stack g-6", rows)
        };

        kids.push(crate::components::dom::el2(
            "stack g-6",
            crate::components::dom::el2(
                "row",
                d::span_t(
                    "field-label",
                    crate::api::fmt_wrap("Notification Channels (", &n_len, ")"),
                ),
                d::btn("btn xs", "Manage notifications", move || {
                    app.navigate(Route::Settings(SettingsTab::Notifications))
                }),
            ),
            notif_body,
        ));

        d::el("card", kids)
    }));

    crate::components::dom::el2("auto-ret-grid", left_col, right_col)
}
