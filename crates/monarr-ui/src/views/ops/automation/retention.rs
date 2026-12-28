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
        "pruned" => ("ok", "Moved to recycle bin"),
        "exempt" => ("ok", "Protected"),
        "staging" => ("warn", "Move interrupted"),
        "restoring" => ("warn", "Restore pending"),
        "restored" => ("ok", "Restored"),
        "cancelled" | "canceled" => ("info", "Cancelled"),
        _ => ("info", "Unknown"),
    }
}

fn open_retention_confirm(app: AppState, preview: Value) {
    let rd = s_field(&preview, &["review_digest"]).to_string();
    let pd = s_field(&preview, &["policy_digest"]).to_string();
    let count = i_field(&preview, &["would_prune"]);
    let subtitle = crate::api::fmt_suf(
        &count,
        if count == 1 {
            " title in the preview"
        } else {
            " titles in the preview"
        },
    );
    open_confirm(
        app,
        (
            "Move reviewed titles to the recycle bin?",
            &subtitle,
            "Monarr checks seeding requirements, shared files and recent viewing again. Protected titles stay in your library.",
            "Move to recycle bin",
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
        "Reviewed titles moved to the recycle bin",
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
        "New searches will use these quality and scoring settings."
    } else {
        &summary
    };
    open_confirm(
        app,
        (
            &crate::api::fmt_pre("Apply quality preset — ", &pname),
            "This updates your quality profile and format preferences.",
            blast,
            "Apply preset",
        ),
        None,
        (
            "POST",
            "/api/v1/policy/sync".to_string(),
            Value::Object(payload),
        ),
        "Quality preset applied",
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

    let threshold = d::sig_str("");
    let left_col = d::dyn_v_boxed(Box::new(move || {
        if !app.module_active("retention") {
            return d::empty_state_actions(
                "Unwatched cleanup is off",
                "Turn on retention to review older titles and protect the ones you want to keep.",
                if app.is_module_compiled("retention") {
                    vec![d::btn("btn", "Open module settings", move || {
                        app.open_modules("retention")
                    })]
                } else {
                    vec![]
                },
            );
        }
        let rq = retention_q.get();
        let due_q = rq.iter().filter(|row| retention_due(row)).count();
        let rules = retention_rules.get();
        let exec_prev = retention_exec_preview.get();
        let mut kids = vec![
            d::h3_s("card-title", "Unwatched titles"),
            d::div_s(
                "field-hint",
                if due_q > 0 {
                    "Review each title before removal. Choose Keep in library to protect a title from all retention rules."
                } else if rules.is_empty() && rq.is_empty() {
                    "Check older titles without changing your library. No cleanup rules are set."
                } else {
                    "Rules queue older titles for review after a grace period. Keep in library protects a title from all retention rules."
                },
            ),
        ];
        if due_q > 0 {
            kids.push(d::el2(
                "ops-action-bar",
                d::btn_busy_dis(
                    "btn sm primary",
                    "Preview due removals",
                    "Previewing…",
                    Box::new(move || retention_exec_busy.get()),
                    Box::new(move || retention_exec_busy.get() || exempting_id.get().is_some()),
                    Box::new(move || {
                        retention_exec_preview.set(None);
                        spawn_req_cb(
                            app,
                            "POST",
                            "/api/v1/retention/queue/execute".into(),
                            Some(json!({"dry_run":true})),
                            Some(retention_exec_busy),
                            "Couldn’t preview removals",
                            Box::new(move |v| {
                                let _ = retention_exec_preview.try_set(Some(v));
                            }),
                        );
                    }),
                ),
                d::span_t("field-hint", crate::api::fmt_suf(&due_q, " due for review")),
            ));
        }
        if let Some(ep) = exec_prev {
            let all = arr_field(&ep, &["entries"]);
            let planned = i_field(&ep, &["would_prune"]);
            let ok = retention_exec_preview_ready(&ep)
                && !all.is_empty()
                && all.len() as i64 == i_field(&ep, &["evaluated"])
                && planned
                    == all
                        .iter()
                        .filter(|entry| s_field(entry, &["outcome"]) == "would_prune")
                        .count() as i64
                && all.iter().all(|entry| {
                    rq.iter().any(|row| {
                        !s_field(row, &["id"]).is_empty()
                            && s_field(row, &["id"]) == s_field(entry, &["id"])
                            && s_field(row, &["catalog_item_id"])
                                == s_field(entry, &["catalog_item_id"])
                    })
                });
            let mut review = vec![d::strong_s(if !ok {
                "Preview incomplete. Refresh the queue and try again."
            } else if planned == 0 {
                "No titles can be moved."
            } else {
                "Review proposed changes"
            })];
            for entry in all {
                let row = rq
                    .iter()
                    .find(|row| s_field(row, &["id"]) == s_field(entry, &["id"]));
                let label = row.map_or("Unknown title", |v| {
                    s_field(v, &["title", "catalog_item_id"])
                });
                let action = match s_field(entry, &["outcome"]) {
                    "would_prune" => "Move to recycle bin",
                    "deferred_watched" => "Keep · watched recently",
                    "blocked" => "Keep · protected",
                    _ => "No change",
                };
                review.push(d::el2(
                    "auto-list-row",
                    d::div_t("sensitive-text", label.into()),
                    d::strong_s(action),
                ));
            }
            let mut actions = vec![];
            if ok && planned > 0 {
                actions.push(d::btn_dyn(
                    || "btn sm danger",
                    move || exempting_id.get().is_some() || retention_exec_busy.get(),
                    || "Review removal".into(),
                    move || {
                        if let Some(prev) = retention_exec_preview
                            .get_untracked()
                            .filter(retention_exec_preview_ready)
                        {
                            open_retention_confirm(app, prev);
                        }
                    },
                ));
            }
            actions.push(d::btn("btn xs ghost", "Close preview", move || {
                retention_exec_preview.set(None)
            }));
            review.push(d::el("flex wrap g-6", actions));
            review.push(d::raw_json(ep, "Technical details"));
            kids.push(d::el("auto-inline-form", review));
        }
        let check = d::el2(
            "auto-form-pair",
            d::num_field("Days unwatched", "1", "1", "Use server default", threshold),
            d::el1(
                "ops-action-bar mt-a",
                d::btn_busy_lbl(
                    if due_q > 0 {
                        "btn sm"
                    } else {
                        "btn primary sm"
                    },
                    "Check unwatched titles",
                    "Checking…",
                    Box::new(move || retention_busy.get()),
                    Box::new(move || {
                        let mut req = json!({"dry_run":true});
                        let days = threshold.get_untracked();
                        if !days.trim().is_empty() {
                            let Ok(value) = days.trim().parse::<u32>() else {
                                app.toast("warn", "Use a whole number of days, at least 1.");
                                return;
                            };
                            if value == 0 {
                                app.toast("warn", "Use at least one day.");
                                return;
                            }
                            req["min_unwatched_days"] = json!(value);
                        }
                        retention_preview.set(None);
                        spawn_req_cb(
                            app,
                            "POST",
                            "/api/v1/retention/evaluate".into(),
                            Some(req),
                            Some(retention_busy),
                            "Couldn’t check unwatched titles",
                            Box::new(move |v| {
                                let _ = retention_preview.try_set(Some(v));
                            }),
                        );
                    }),
                ),
            ),
        );
        kids.push(if due_q > 0 {
            d::details_box(
                "subbox",
                "field-label",
                d::text("Check other unwatched titles"),
                vec![check],
            )
        } else {
            check
        });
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
                    "No titles have been unwatched that long.",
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
                            crate::api::fmt_pre("Seeding · links: ", &nlink)
                        } else if hnr {
                            "Still seeding".to_string()
                        } else if nlink > 1 {
                            crate::api::fmt_wrap("Shared links (", &nlink, ")")
                        } else {
                            "No protection".to_string()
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
                d::raw_json(raw_prev, "Technical details"),
            ));
        }

        // Retention Queue List
        if !rq.is_empty() {
            let rows: Vec<AnyView> = rq
                .into_iter()
                .map(|item| {
                    let is_due = retention_due(&item);
                    let id = s_field(&item, &["catalog_item_id"]).to_string();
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
                    if !id.is_empty() && status=="queued" {
                        let target=id.clone();
                        top_row.push(d::btn_busy_dis(
                            "btn xs", "Keep in library", "Protecting…",
                            Box::new(move ||exempting_id.get().as_deref()==Some(target.as_str())),
                            Box::new(move ||exempting_id.get().is_some() ||retention_exec_busy.get()),
                            Box::new(move ||{
                                retention_exec_preview.set(None);
                                retention_preview.set(None);
                                exempting_id.set(Some(id.clone()));
                                spawn_req_res("POST",crate::api::fmt_wrap("/api/v1/retention/items/",&url_encode(&id),"/exempt"),
                                    Some(json!({"exempt":true})),Box::new(move |res|{
                                        let _=exempting_id.try_set(None);
                                        match res {
                                            Ok(v) if b_field(&v,&["exempt"])=>app.toast("ok","Title protected from retention rules."),
                                            Ok(_)=>app.toast("warn","Protection could not be confirmed. Check the queue."),
                                            Err(e)=>app.toast("danger",e.to_string()),
                                        }
                                        app.trigger_refresh();
                                    }));
                            })));
                    } else if !id.is_empty() && status=="exempt" {
                        top_row.push(d::btn("btn xs","Remove protection",move ||{
                            retention_exec_preview.set(None);
                            open_confirm(app,("Allow future cleanup?","This title can be considered by retention rules again.",
                            "The old removal stays cancelled. Any new proposal must go through its grace period.",
                            "Remove protection"),Some("I want future rules to consider this title."),
                            ("POST",crate::api::fmt_wrap("/api/v1/retention/items/",&url_encode(&id),"/exempt"),json!({"exempt":false})),
                            "Protection removed. The previous removal was cancelled.");
                        }));
                    }
                    let mut row_kids=vec![d::el("row",top_row)];
                    if status=="queued" && !is_due {
                        row_kids.push(super::super::div_safe_title(app,"field-hint",elig_tip,
                            if elig_lbl.is_empty() {"Review date unavailable".to_string()}else{crate::api::fmt_pre("Review after ",&elig_lbl)}));
                    }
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
                "Cleanup rules",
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
                    right.push(crate::components::dom::span_s(
                        "auto-meta-tag",
                        "Preview only",
                    ));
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

        let mut kids = vec![d::h3_s("card-title", "Quality presets")];
        if !app.module_active("policy-sync") {
            if app.is_module_compiled("policy-sync") {
                kids.push(d::div_s(
                    "field-hint",
                    "Turn on policy sync to compare your quality settings with presets.",
                ));
                kids.push(d::btn("btn", "Open module settings", move || {
                    app.open_modules("policy-sync")
                }));
            } else {
                kids.push(d::div_s(
                    "field-hint",
                    "Quality presets aren’t included in this build.",
                ));
            }
        } else if blist.is_empty() {
            kids.push(d::div_s("field-hint", "No presets available."));
        } else {
            kids.push(d::div_s("field-hint","Compare your quality and scoring preferences with a preset. Previewing it won’t change your settings."));
            let changed = blist
                .iter()
                .filter(|b| {
                    b_field(b, &["drift_detected"]) && !s_field(b, &["synced_revision"]).is_empty()
                })
                .count();
            let pending = syncing_bundle_id.get().is_some();
            let preview = bundle_sync_preview.get();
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
                    let synced_rev = s_field(&b, &["synced_revision"]).to_string();
                    let drift = !synced_rev.is_empty() && b_field(&b, &["drift_detected"]);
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
                    let mut meta = vec![
                        target_disp,
                        crate::api::fmt_suf(
                            &rule_cnt,
                            if rule_cnt == 1 { " rule" } else { " rules" },
                        ),
                    ];
                    if !source.is_empty() && !name.contains(source) {
                        meta.push(source.to_string());
                    }
                    if !prof_name.is_empty() && prof_name != name {
                        meta.push(prof_name);
                    }
                    let mut right = vec![];
                    if drift {
                        right.push(d::status_badge("warn", "Updated preset available".into()));
                    } else if !synced_rev.is_empty() {
                        right.push(d::status_badge("ok", "Applied".into()));
                    }
                    let for_row = preview
                        .as_ref()
                        .filter(|p| !id.is_empty() && s_field(p, &["bundle_id"]) == id);
                    if !id.is_empty() {
                        let bid_dis = id.clone();
                        let bid_clk = id;
                        right.push(d::btn_busy_dis(
                            "btn xs",
                            "Preview preset",
                            "Previewing…",
                            Box::new(move || {
                                syncing_bundle_id.get().as_deref() == Some(bid_dis.as_str())
                            }),
                            Box::new(move || syncing_bundle_id.get().is_some()),
                            Box::new(move || {
                                let bid = bid_clk.clone();
                                let _ = bundle_sync_preview.try_set(None);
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
                                            }
                                            Err(e) => app.toast("danger", e.to_string()),
                                        }
                                    }),
                                );
                            }),
                        ));
                    }

                    let mut row = vec![
                        d::el2("row", d::strong_t(name), d::el("flex wrap g-6", right)),
                        d::div_t("field-hint", meta.join(" · ")),
                    ];
                    if let Some(sp) = for_row {
                        let mut actions = vec![];
                        if policy_review_tokens(sp).is_some() {
                            let approved = sp.clone();
                            actions.push(d::btn("btn xs primary", "Review changes", move || {
                                open_policy_apply_confirm(app, approved.clone())
                            }));
                        } else {
                            row.push(d::div_s(
                                "field-hint wrong-text",
                                "This preview can’t be verified. Refresh and try again.",
                            ));
                        }
                        actions.push(d::btn("btn xs ghost", "Close preview", move || {
                            bundle_sync_preview.set(None)
                        }));
                        let sum = s_field(sp, &["drift_summary"]);
                        row.push(d::el2(
                            "auto-inline-form",
                            d::div_t(
                                "field-hint",
                                crate::api::sbuf!(
                                    i_field(sp, &["custom_format_count"]),
                                    " custom formats · ",
                                    sum
                                ),
                            ),
                            d::el("flex wrap g-6", actions),
                        ));
                    }
                    d::el(
                        if drift {
                            "auto-net-row fault"
                        } else {
                            "auto-net-row"
                        },
                        row,
                    )
                })
                .collect();
            kids.push(d::details_box_open(
                "subbox",
                "field-label",
                changed > 0 || pending || preview.is_some(),
                d::strong_t(if changed > 0 {
                    crate::api::fmt_suf(
                        &changed,
                        if changed == 1 {
                            " updated preset"
                        } else {
                            " updated presets"
                        },
                    )
                } else {
                    crate::api::fmt_wrap("Browse presets (", &b_len, ")")
                }),
                vec![d::el("stack g-6", rows)],
            ));
        }

        if n_len > 0 {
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
        } else if app.is_module_running("notifications") {
            kids.push(d::el1(
                "ops-action-bar",
                d::btn("btn xs ghost", "Set up notifications", move || {
                    app.navigate(Route::Settings(SettingsTab::Notifications))
                }),
            ));
        }
        d::el("card", kids)
    }));

    crate::components::dom::el2("auto-ret-grid", left_col, right_col)
}
