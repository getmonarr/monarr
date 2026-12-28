use crate::api::{
    arr_field, b_field, cap_first_lower_rest_ascii, f_field, fmt_bytes, fmt_fixed1, fmt_fixed2,
    format_local_time_parts, i_field, s_field, short_iso_time, spawn_req_cb, spawn_req_res,
    url_encode,
};
use crate::components::dom::{self as d, IconKind};
use crate::json_lite::{json, Value};
use crate::state::{AppState, DangerConfirmReq, ModuleStatus};
use leptos::prelude::*;
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use wasm_bindgen::JsValue;

// ---------------------------------------------------------------------------
// Minimal non-generic leaf helpers for attributes not covered by shared kits
// ---------------------------------------------------------------------------

fn tr_cls_dyn(cls: Box<dyn Fn() -> &'static str + Send + Sync>, cells: Vec<AnyView>) -> AnyView {
    view! { <tr class=cls>{cells}</tr> }.into_any()
}

/// Bundled copyable signal state for the Audit & Prune workspace tab.
#[derive(Clone, Copy)]
struct AuditTabState {
    audit: RwSignal<Value>,
    history: RwSignal<Vec<Value>>,
    search: RwSignal<String>,
    cls_filter: RwSignal<String>,
    show_all_ledger: RwSignal<bool>,
    delete_policy: RwSignal<String>,
    selected_prunes: RwSignal<BTreeSet<String>>,
    dry_run_result: RwSignal<Option<Value>>,
    scanning: RwSignal<bool>,
    inode_scanned: RwSignal<bool>,
    dry_running: RwSignal<bool>,
}

/// Operations workspace for HnR Guardian, Share Limits, Orphans, and BTN RPC Sync/Intel.
pub fn guardian_workspace() -> AnyView {
    let app = expect_context::<AppState>();

    let active = Memo::new(move |_| app.module_active("guardian"));
    d::dyn_v(move || {
        if active.get() {
            return active_guardian(app);
        }
        let (title, message) = if app.modules.get().is_empty() {
            (
                "Checking Guardian status",
                "Waiting for the module report. Protection has not been verified.",
            )
        } else {
            match app.module_status("guardian") {
                ModuleStatus::Disabled => ("Guardian is disabled", "Enable Guardian in module settings to audit seeding obligations and shared files."),
                ModuleStatus::NotCompiled => ("Guardian is unavailable", "This installation does not report a compiled Guardian module."),
                _ => ("Guardian is offline", "Check the module and its dependencies before reviewing transfers."),
            }
        };
        crate::components::dom::el3(
            "page-wrap guardian-page",
            crate::components::dom::el1(
                "workspace-heading",
                d::h2_cls("workspace-title", vec![d::text("Seeding protection")]),
            ),
            d::section(
                "card guard-off",
                vec![
                    d::icon(IconKind::Shield, 28),
                    crate::components::dom::el3(
                        "stack",
                        d::h3_t("card-title", title.into()),
                        d::p_t("workspace-description", message.into()),
                        crate::components::dom::el2(
                            "flex wrap",
                            d::btn("btn primary", "Open module settings", move || {
                                app.open_modules("guardian")
                            }),
                            d::btn("btn", "Refresh", move || app.trigger_refresh()),
                        ),
                    ),
                ],
            ),
            crate::components::dom::el3(
                "guard-guide",
                crate::components::dom::el2(
                    "",
                    crate::components::dom::strong_s("1 · Audit"),
                    crate::components::dom::p_s(
                        "workspace-description",
                        "Check seeding rules and shared files.",
                    ),
                ),
                crate::components::dom::el2(
                    "",
                    crate::components::dom::strong_s("2 · Preview"),
                    crate::components::dom::p_s(
                        "workspace-description",
                        "See what each removal policy would change.",
                    ),
                ),
                crate::components::dom::el2(
                    "",
                    crate::components::dom::strong_s("3 · Approve"),
                    crate::components::dom::p_s(
                        "workspace-description",
                        "Review the selected transfers before confirming.",
                    ),
                ),
            ),
        )
    })
}

pub(super) fn complete_audit(audit: &Value) -> bool {
    !s_field(audit, &["generated_at"]).is_empty()
        && audit.get("hydration_degraded").and_then(Value::as_bool) == Some(false)
        && audit
            .get("entries")
            .and_then(Value::as_array)
            .is_some_and(|rows| {
                audit.get("total_transfers").and_then(Value::as_u64) == Some(rows.len() as u64)
            })
}

fn active_guardian(app: AppState) -> AnyView {
    let sub = d::sig_str("rules"); // rules | audit | orphans | btn
    let audit = d::sig_null();
    let history = d::sig_vals();
    let rules_val = d::sig_null();
    let orphans_val = d::sig_null();
    let btn_account = d::sig_null();
    let refreshing = d::sig_bool(false);
    let fetch_seq = crate::components::dom::sig_u64(0);
    let load_err = d::sig_opt_str();

    // Audit & Prune interactive state
    let search = d::sig_str("");
    let cls_filter = d::sig_str("all");
    let show_all_ledger = d::sig_bool(false);
    let delete_policy = d::sig_str("safe_hardlink");
    let selected_prunes = crate::components::dom::sig_set_str();
    let dry_run_result = crate::components::dom::sig_opt_val();
    let scanning = d::sig_bool(false);
    let inode_scanned = d::sig_bool(false);
    let dry_running = d::sig_bool(false);

    // Orphans interactive state
    let orphan_scanning = d::sig_bool(false);
    let orphan_scan_report = crate::components::dom::sig_opt_val();
    let orphan_dry_purge_out = crate::components::dom::sig_opt_val();

    // BTN Sync & Intel interactive state
    let btn_sync_out = d::sig_null();
    let btn_intel_out = d::sig_null();
    let btn_xseed_hashes = d::sig_str("");
    let btn_xseed_out = d::sig_null();

    crate::components::modals::ui_kit::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        let seq = fetch_seq.get_untracked().wrapping_add(1);
        fetch_seq.set(seq);
        let _ = load_err.try_set(None);
        let _ = refreshing.try_set(true);
        let remaining = Arc::new(AtomicU8::new(5));
        let errs = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

        let done_one = move |rem: &Arc<AtomicU8>, errs: &Arc<std::sync::Mutex<Vec<String>>>| {
            if rem.fetch_sub(1, Ordering::AcqRel) == 1 && fetch_seq.try_get_untracked() == Some(seq)
            {
                let _ = refreshing.try_set(false);
                if let Ok(list) = errs.lock() {
                    if !list.is_empty() {
                        let _ = load_err.try_set(Some(list.join(" · ")));
                    }
                }
            }
        };

        {
            let rem = Arc::clone(&remaining);
            let eacc = Arc::clone(&errs);
            spawn_req_res(
                "GET",
                "/api/v1/guardian/audit".to_string(),
                None,
                Box::new(move |res| {
                    if fetch_seq.try_get_untracked() != Some(seq) {
                        return;
                    }
                    match res {
                        Ok(v) => {
                            let valid_hashes: BTreeSet<String> = collect_proposals(&v)
                                .iter()
                                .map(|p| s_field(p, &["info_hash", "hash"]).to_ascii_lowercase())
                                .filter(|h| !h.is_empty())
                                .collect();
                            let _ = selected_prunes.try_update(|sel| {
                                sel.retain(|h| valid_hashes.contains(&h.to_ascii_lowercase()));
                            });
                            if !complete_audit(&v) {
                                let _ = dry_run_result.try_set(None);
                                let _ = inode_scanned.try_set(false);
                            }
                            let _ = audit.try_set(v);
                        }
                        Err(e) => {
                            if let Ok(mut list) = eacc.lock() {
                                list.push(crate::api::fmt_pre("audit: ", &e));
                            }
                            let _ = audit.try_set(Value::Null);
                            let _ = dry_run_result.try_set(None);
                            let _ = inode_scanned.try_set(false);
                            let _ = selected_prunes.try_set(BTreeSet::new());
                        }
                    }
                    done_one(&rem, &eacc);
                }),
            );
        }
        {
            let rem = Arc::clone(&remaining);
            let eacc = Arc::clone(&errs);
            spawn_req_res(
                "GET",
                "/api/v1/guardian/history".to_string(),
                None,
                Box::new(move |res| {
                    if fetch_seq.try_get_untracked() != Some(seq) {
                        return;
                    }
                    match res {
                        Ok(v) => {
                            let _ = history
                                .try_set(arr_field(&v, &["entries", "history", "items"]).to_vec());
                        }
                        Err(e) => {
                            if let Ok(mut list) = eacc.lock() {
                                list.push(crate::api::fmt_pre("history: ", &e));
                            }
                        }
                    }
                    done_one(&rem, &eacc);
                }),
            );
        }
        {
            let rem = Arc::clone(&remaining);
            let eacc = Arc::clone(&errs);
            spawn_req_res(
                "GET",
                "/api/v1/guardian/rules".to_string(),
                None,
                Box::new(move |res| {
                    if fetch_seq.try_get_untracked() != Some(seq) {
                        return;
                    }
                    match res {
                        Ok(v) => {
                            let _ = rules_val.try_set(v);
                        }
                        Err(e) => {
                            if let Ok(mut list) = eacc.lock() {
                                list.push(crate::api::fmt_pre("rules: ", &e));
                            }
                        }
                    }
                    done_one(&rem, &eacc);
                }),
            );
        }
        {
            let rem = Arc::clone(&remaining);
            let eacc = Arc::clone(&errs);
            spawn_req_res(
                "GET",
                "/api/v1/guardian/orphans?limit=500".to_string(),
                None,
                Box::new(move |res| {
                    if fetch_seq.try_get_untracked() != Some(seq) {
                        return;
                    }
                    match res {
                        Ok(v) => {
                            let _ = orphans_val.try_set(v);
                        }
                        Err(e) => {
                            if let Ok(mut list) = eacc.lock() {
                                list.push(crate::api::fmt_pre("orphans: ", &e));
                            }
                        }
                    }
                    done_one(&rem, &eacc);
                }),
            );
        }
        {
            let rem = Arc::clone(&remaining);
            let eacc = Arc::clone(&errs);
            spawn_req_res(
                "GET",
                "/api/v1/guardian/btn-account".to_string(),
                None,
                Box::new(move |res| {
                    if fetch_seq.try_get_untracked() != Some(seq) {
                        return;
                    }
                    match res {
                        Ok(v) => {
                            let _ = btn_account.try_set(v);
                        }
                        Err(e) => {
                            if let Ok(mut list) = eacc.lock() {
                                list.push(crate::api::fmt_pre("btn-account: ", &e));
                            }
                        }
                    }
                    done_one(&rem, &eacc);
                }),
            );
        }
    }));

    let tabs = d::dyn_v_boxed(Box::new(move || {
        let a = audit.get();
        let eligible_cnt = collect_proposals(&a).len();
        let rv = rules_val.get();
        let rules_cnt = count_all_rules(&rv);
        let ov = orphans_val.get();
        let orphans_items = arr_field(&ov, &["items", "orphans"]);
        let orphan_cnt = if orphans_items.is_empty() {
            arr_field(&a, &["orphan_files"]).len()
        } else {
            orphans_items
                .iter()
                .filter(|o| {
                    let st = s_field(o, &["state"]).to_ascii_lowercase();
                    st == "detected" || st == "staged" || st.is_empty()
                })
                .count()
        };
        let btn_acc = btn_account.get();
        let btn_hnr = btn_acc
            .get("account")
            .map(|acc| i_field(acc, &["hnr_count"]).max(0))
            .unwrap_or(0);

        let btns: Vec<AnyView> = [
            ("rules", "Seeding rules", rules_cnt, "badge mono"),
            ("audit", "Transfer audit", eligible_cnt, "badge mono"),
            (
                "orphans",
                "Unlinked files & recycle bin",
                orphan_cnt,
                "badge mono",
            ),
            (
                "btn",
                "BTN account",
                btn_hnr as usize,
                if btn_hnr > 0 {
                    "badge danger mono"
                } else {
                    "badge mono"
                },
            ),
        ]
        .into_iter()
        .map(|(key, lbl, count, badge_cls)| {
            let mut kids = vec![d::span_t("", lbl.to_string())];
            if count > 0 {
                kids.push(d::span_t(badge_cls, count.to_string()));
            }
            super::tab_btn_kids(
                Box::new(move || sub.get() == key),
                Box::new(move || sub.set(key.to_string())),
                kids,
            )
        })
        .collect();
        btns.into_any()
    }));

    let last_audited = d::dyn_v_boxed(Box::new(move || {
        let a = audit.get();
        let gen_raw = s_field(&a, &["generated_at"]);
        if gen_raw.is_empty() {
            return d::empty();
        }
        let (_, _, tip) = format_local_time_parts(gen_raw);
        d::span_t_title(
            "field-hint num",
            tip,
            crate::api::fmt_pre("Last audit ", &short_iso_time(gen_raw)),
        )
    }));

    let refresh_btn = d::btn_icon_dis(
        "btn sm",
        IconKind::Refresh,
        14,
        Box::new(move || {
            if refreshing.get() {
                "Refreshing...".to_string()
            } else {
                "Refresh".to_string()
            }
        }),
        Box::new(move || refreshing.get()),
        Box::new(move || app.trigger_refresh()),
    );

    let body = d::dyn_v_boxed(Box::new(move || match sub.get().as_str() {
        "rules" => rules_tab(app, rules_val, audit, sub, search, cls_filter),
        "orphans" => orphans_tab(
            app,
            audit,
            orphans_val,
            orphan_scanning,
            orphan_scan_report,
            orphan_dry_purge_out,
        ),
        "btn" => btn_sync_intel_tab(
            app,
            btn_account,
            btn_sync_out,
            btn_intel_out,
            btn_xseed_hashes,
            btn_xseed_out,
        ),
        _ => {
            let st = AuditTabState {
                audit,
                history,
                search,
                cls_filter,
                show_all_ledger,
                delete_policy,
                selected_prunes,
                dry_run_result,
                scanning,
                inode_scanned,
                dry_running,
            };
            audit_prune_tab(app, st)
        }
    }));

    let posture_strip = d::dyn_v(move || {
        let a = audit.get();
        let has_audit = !a.is_null();
        let hnr_off = has_audit && a.get("hnr_enforced").and_then(Value::as_bool) == Some(false);
        let auto_prune = a.get("auto_prune_enabled").and_then(Value::as_bool);
        let dry_def = a.get("dry_run_default").and_then(Value::as_bool);
        let total = i_field(&a, &["total_transfers"]).max(0);
        let protected = i_field(&a, &["protected_hnr_count"]).max(0)
            + i_field(&a, &["protected_bonus_count"]).max(0)
            + i_field(&a, &["protected_tag_count"]).max(0)
            + i_field(&a, &["protected_hardlink_count"]).max(0);
        let ready = {
            let elig = i_field(&a, &["eligible_prune_count"]).max(0);
            let unreg = i_field(&a, &["unregistered_count"]).max(0);
            if elig + unreg == 0 {
                collect_proposals(&a).len() as i64
            } else {
                elig + unreg
            }
        };
        let ov = orphans_val.get();
        let ov_items = arr_field(&ov, &["items", "orphans"]);
        let orphan_cnt = if ov_items.is_empty() {
            arr_field(&a, &["orphan_files"]).len() as i64
        } else {
            ov_items
                .iter()
                .filter(|o| {
                    let st = s_field(o, &["state"]).to_ascii_lowercase();
                    st == "detected" || st == "staged" || st.is_empty()
                })
                .count() as i64
        };

        let mode_pills = crate::components::dom::el3(
            "guard-posture-modes",
            d::badge_icon(
                if !has_audit {
                    "info"
                } else if hnr_off {
                    "danger"
                } else {
                    "ok"
                },
                if !has_audit {
                    "Checking seeding protection".into()
                } else if hnr_off {
                    "Hit-and-run protection off".into()
                } else {
                    "Hit-and-run protection active".into()
                },
                if hnr_off {
                    IconKind::Alert
                } else {
                    IconKind::Shield
                },
            ),
            d::status_badge(
                if auto_prune == Some(true) {
                    "warn"
                } else {
                    "info"
                },
                match auto_prune {
                    Some(true) => "Auto-prune enabled".into(),
                    Some(false) => "Manual approval only".into(),
                    None => "Prune mode unknown".into(),
                },
            ),
            d::status_badge(
                if dry_def == Some(false) {
                    "warn"
                } else {
                    "info"
                },
                match dry_def {
                    Some(true) => "Preview by default".into(),
                    Some(false) => "Live mode".into(),
                    None => "Execution mode unknown".into(),
                },
            ),
        );

        let stat_btn = |label: &'static str,
                        val: String,
                        attention: bool,
                        on_click: Box<dyn Fn()>|
         -> AnyView {
            d::btn_kids(
                if attention {
                    "guard-stat attention"
                } else {
                    "guard-stat"
                },
                String::new(),
                String::new(),
                on_click,
                vec![
                    d::span_t("guard-stat-val num", val),
                    d::span_t("guard-stat-lbl", label.into()),
                ],
            )
        };

        let val_or_dash = |n: i64| {
            if has_audit {
                fmt_grouped_int(n)
            } else {
                "—".into()
            }
        };

        let stats_row = crate::components::dom::el4(
            "guard-posture-metrics",
            stat_btn(
                "Audited",
                val_or_dash(total),
                false,
                Box::new(move || {
                    cls_filter.set("all".into());
                    search.set(String::new());
                    sub.set("audit".into());
                }),
            ),
            stat_btn(
                "Protected",
                val_or_dash(protected),
                false,
                Box::new(move || {
                    cls_filter.set("protected".into());
                    search.set(String::new());
                    sub.set("audit".into());
                }),
            ),
            stat_btn(
                "Ready for review",
                val_or_dash(ready),
                has_audit && ready > 0,
                Box::new(move || {
                    cls_filter.set("eligible".into());
                    search.set(String::new());
                    sub.set("audit".into());
                }),
            ),
            stat_btn(
                "Unlinked files",
                if !has_audit && ov_items.is_empty() {
                    "—".into()
                } else {
                    fmt_grouped_int(orphan_cnt)
                },
                false,
                Box::new(move || sub.set("orphans".into())),
            ),
        );

        if total == 0 && protected == 0 && ready == 0 && orphan_cnt == 0 {
            return d::el1("guard-posture", mode_pills);
        }
        crate::components::dom::el2("guard-posture", mode_pills, stats_row)
    });

    let safety_alerts = d::dyn_v(move || {
        let a = audit.get();
        let mut alerts = Vec::new();
        if !a.is_null() {
            if a.get("hnr_enforced").and_then(Value::as_bool) == Some(false) {
                alerts.push(d::el_role(
                    "banner danger",
                    "alert",
                    String::new(),
                    false,
                    vec![
                        crate::components::dom::span_s("", "Global HnR protection is turned off. No tracker rule is holding transfers until enforcement is re-enabled in config."),
                        d::btn("btn xs", "Refresh", move || app.trigger_refresh()),
                    ],
                ));
            }
            let ip_exceeded = b_field(&a, &["fleet_ip_limit_exceeded"]);
            let ip_warns: Vec<String> = arr_field(&a, &["fleet_ip_warnings"])
                .iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect();
            if ip_exceeded || !ip_warns.is_empty() {
                let msg = if ip_warns.is_empty() {
                    "Fleet egress IP limit exceeded for one or more private trackers.".into()
                } else {
                    crate::api::fmt_pre("Fleet IP warning: ", &ip_warns.join(" · "))
                };
                alerts.push(d::el_role(
                    "banner warn",
                    "alert",
                    String::new(),
                    false,
                    vec![
                        d::span_t("sensitive-text", msg),
                        d::btn("btn xs", "Refresh", move || app.trigger_refresh()),
                    ],
                ));
            }
            if !complete_audit(&a) {
                alerts.push(d::el_role(
                    "banner warn",
                    "alert",
                    String::new(),
                    false,
                    vec![
                        crate::components::dom::span_s("", "The last transfer audit was incomplete. Refresh the audit before changing thresholds or approving removals."),
                        d::btn("btn xs", "Refresh", move || app.trigger_refresh()),
                    ],
                ));
            }
        }
        if alerts.is_empty() {
            d::empty()
        } else {
            d::el("stack g-6", alerts)
        }
    });

    d::el(
        "page-wrap guardian-page",
        vec![
            crate::components::dom::el2("workspace-heading", crate::components::dom::el2("stack g-4", crate::components::dom::el2("flex wrap", d::h2_cls("workspace-title", vec![d::text("Seeding protection")]), d::dyn_v(move || {
                                        let status = app.module_status("guardian");
                                        d::status_badge(status.badge_tone(), status.label().into())
                                    })), crate::components::dom::p_s("workspace-description", "Checks how long you need to keep sharing a download and whether other library files rely on it before removal.")), crate::components::dom::el2("ops-action-bar", last_audited, refresh_btn)),
            posture_strip,
            crate::components::dom::el1("ops-header-bar", d::el_role(
                    "segmented",
                    "tablist",
                    "Guardian sections".to_string(),
                    false,
                    vec![tabs],
                )),
            safety_alerts,
            d::dyn_v_boxed(Box::new(move || {
                if let Some(err) = load_err.get() {
                    d::el_role(
                        "banner warn",
                        "alert",
                        String::new(),
                        false,
                        vec![
                            d::span_t(
                                "sensitive-text",
                                crate::api::fmt_pre(
                                    "Some Guardian telemetry failed to load: ",
                                    &err,
                                ),
                            ),
                            d::btn("btn xs", "Retry", move || app.trigger_refresh()),
                        ],
                    )
                } else {
                    d::empty()
                }
            })),
            super::role_tabpanel("guardian-panel", "guardian-tab", body),
        ],
    )
}

fn audit_prune_tab(app: AppState, st: AuditTabState) -> AnyView {
    let AuditTabState {
        audit,
        history,
        delete_policy,
        selected_prunes,
        dry_run_result,
        scanning,
        inode_scanned,
        dry_running,
        ..
    } = st;

    let has_transfers = Memo::new(move |_| {
        audit.with(|a| complete_audit(a) && i_field(a, &["total_transfers"]) > 0)
    });
    let summary = d::dyn_v(move || {
        audit.with(|a| {
            if has_transfers.get() {
                return audit_summary(a);
            }
            let (cls, title, message) = if a.is_null() {
                (
                    "guard-summary",
                    "No audit available",
                    "Refresh to request a transfer audit. Protection is unknown.",
                )
            } else if !complete_audit(a) {
                (
                    "guard-summary uncertain",
                    "Audit incomplete",
                    "Transfer data is missing. Refresh the audit before reviewing removals.",
                )
            } else {
                (
                    "guard-summary",
                    "No transfers to audit",
                    "No transfers were visible. Seeding checks will appear here when your client reports downloads.",
                )
            };
            d::section(
                cls,
                vec![
                    d::icon(IconKind::Shield, 24),
                    crate::components::dom::el2(
                        "mw-0 f-1",
                        d::h3_t("card-title", title.into()),
                        d::p_t("workspace-description", message.into()),
                    ),
                ],
            )
        })
    });

    // The toolbar preview is informational. Approval still requires a new
    // receipt scoped to the exact selection and removal policy.
    let tools = d::show_if(
        move || has_transfers.get(),
        move || {
            let scan = d::btn_dyn(
                || "btn",
                move || scanning.get() || dry_running.get(),
                move || {
                    if scanning.get() {
                        "Scanning…"
                    } else if inode_scanned.get() {
                        "Scan again"
                    } else {
                        "Scan disk links"
                    }
                    .into()
                },
                move || {
                    inode_scanned.set(false);
                    dry_run_result.set(None);
                    spawn_req_cb(
                        app,
                        "POST",
                        "/api/v1/storage/scan".to_string(),
                        Some(json!({})),
                        Some(scanning),
                        "Inode scan failed",
                        Box::new(move |_| {
                            let _ = inode_scanned.try_set(true);
                            app.toast("ok", "Disk link scan complete");
                            app.trigger_refresh();
                        }),
                    );
                },
            );
            let policy = d::select_static(
                "guard-policy",
                "Removal policy",
                delete_policy,
                &[
                    ("safe_hardlink", "Remove unshared files"),
                    ("torrent_only", "Keep all files"),
                ],
            );
            let preview = d::btn_dyn(
                || "btn primary",
                move || scanning.get() || dry_running.get() || !has_transfers.get(),
                move || {
                    if dry_running.get() {
                        "Previewing…"
                    } else {
                        "Preview changes"
                    }
                    .into()
                },
                move || {
                    dry_run_result.set(None);
                    let pol = delete_policy.get_untracked();
                    spawn_req_cb(
                        app,
                        "POST",
                        "/api/v1/guardian/prune".to_string(),
                        Some(json!({ "dry_run": true, "delete_policy": pol })),
                        Some(dry_running),
                        "Dry-run prune failed",
                        Box::new(move |v| {
                            if !has_transfers.try_get_untracked().unwrap_or(false)
                                || delete_policy.get_untracked() != pol
                            {
                                return;
                            }
                            if !b_field(&v, &["dry_run"]) {
                                app.toast("warn", "Guardian did not return a preview.");
                                return;
                            }
                            let policy = s_field(&v, &["policy_used"]);
                            if policy != pol {
                                if policy != "torrent_only" || pol != "safe_hardlink" {
                                    app.toast("warn", "The preview policy could not be verified.");
                                    return;
                                }
                                // The server can enforce a stricter default than requested.
                                delete_policy.set(policy.to_string());
                                app.toast("info", "Guardian requires keeping all files. The preview uses that policy.");
                            }
                            let _ = dry_run_result.try_set(Some(v));
                            app.trigger_refresh();
                        }),
                    );
                },
            );
            crate::components::dom::el2(
                "guard-tools",
                crate::components::dom::el2(
                    "guard-mode",
                    d::dyn_v(move || {
                        audit.with(|a| {
                            let automation =
                                match a.get("auto_prune_enabled").and_then(Value::as_bool) {
                                    Some(true) => "Automatic pruning enabled",
                                    Some(false) => "Automatic pruning off",
                                    None => "Automatic pruning status unknown",
                                };
                            let mode = match a.get("dry_run_default").and_then(Value::as_bool) {
                                Some(true) => "Preview by default",
                                Some(false) => "Live mode by default",
                                None => "Default policy unknown",
                            };
                            d::strong_t(crate::api::sbuf!(automation, " · ", mode))
                        })
                    }),
                    d::span_dyn(
                        "field-hint",
                        Box::new(move || {
                            if inode_scanned.get() {
                                "1. Disk links scanned → 2. Preview changes (read-only) → 3. Select & approve removals below.".into()
                            } else {
                                "1. Scan disk links → 2. Preview changes (read-only) → 3. Select & approve removals below.".into()
                            }
                        }),
                    ),
                ),
                crate::components::dom::el3("guard-actions", scan, policy, preview),
            )
        },
    );

    // Dismissible Dry-Run Preview Callout
    let dry_run_callout = d::dyn_v_boxed(Box::new(move || {
        let Some(res) = dry_run_result.get() else {
            return d::empty();
        };
        if !has_transfers.get() || s_field(&res, &["policy_used"]) != delete_policy.get() {
            return d::empty();
        }
        let evaluated = i_field(&res, &["evaluated"]).max(0);
        let pruned_hashes = arr_field(&res, &["pruned"]).to_vec();
        let skipped_list = arr_field(&res, &["skipped"]).to_vec();
        let items = arr_field(&res, &["items"]).to_vec();
        let would_count = if !items.is_empty() {
            items.len()
        } else {
            pruned_hashes.len()
        };
        let policy_used = humanize_delete_policy(s_field(&res, &["policy_used"]));
        let tone_cls = if would_count > 0 {
            "ops-callout warn"
        } else {
            "ops-callout"
        };

        let selectable_hashes: Vec<String> = if !items.is_empty() {
            items
                .iter()
                .map(|it| s_field(it, &["info_hash", "hash"]).to_string())
                .filter(|h| !h.is_empty())
                .collect()
        } else {
            pruned_hashes
                .iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        };

        let mut action_btns = Vec::new();
        if !selectable_hashes.is_empty() {
            let to_select = selectable_hashes;
            action_btns.push(d::btn(
                "btn xs primary",
                "Select previewed transfers",
                Box::new(move || {
                    let n = to_select.len();
                    selected_prunes.update(|s| {
                        for h in &to_select {
                            s.insert(h.clone());
                        }
                    });
                    app.toast("ok", crate::api::fmt_wrap("Selected ", &(n), " for review"));
                }),
            ));
        }
        action_btns.push(d::btn_icon(
            "btn xs ghost",
            IconKind::Close,
            13,
            "Dismiss",
            move || dry_run_result.set(None),
        ));

        let head_row = crate::components::dom::el2(
            "row",
            crate::components::dom::el4(
                "flex wrap",
                d::strong_t(if would_count > 0 {
                    crate::api::fmt_wrap("Proposed removals (", &would_count, ")")
                } else {
                    "Preview found no removal candidates".to_string()
                }),
                d::span_t("badge", crate::api::fmt_suf(&evaluated, " evaluated")),
                d::span_t(
                    "badge",
                    crate::api::fmt_suf(&skipped_list.len(), " skipped"),
                ),
                d::span_t("badge", policy_used.into()),
            ),
            d::el("ops-action-bar", action_btns),
        );

        let items_view = if would_count == 0 {
            d::empty()
        } else if items.is_empty() {
            crate::components::dom::div_s(
                "field-hint",
                "No transfer details returned. Check the audit before proceeding.",
            )
        } else {
            let rows: Vec<AnyView> = items
                .into_iter()
                .take(50)
                .map(|it| {
                    let rel = s_field(&it, &["name", "release"]).to_string();
                    let trk = s_field(&it, &["tracker_domain", "tracker"]).to_string();
                    let act_raw = s_field(&it, &["action"]);
                    let (act_tone, act_icon, act_lbl) = humanize_history_action(act_raw);
                    let links = shared_files_cell(&it);
                    let pol_lbl = match s_field(&it, &["policy_used"]) {
                        "" => policy_used,
                        policy => humanize_delete_policy(policy),
                    };
                    let expl = {
                        let ex = s_field(&it, &["explanation"]);
                        if ex.is_empty() {
                            s_field(&it, &["reason"]).to_string()
                        } else {
                            ex.to_string()
                        }
                    };
                    d::tr_cells(vec![
                        d::td_v("", d::sensitive(rel)),
                        d::td_t(
                            "sensitive-text",
                            if trk.is_empty() {
                                "—".to_string()
                            } else {
                                trk
                            },
                        ),
                        d::td_v("", d::badge_icon(act_tone, act_lbl, act_icon)),
                        links,
                        d::td_t("", pol_lbl.to_string()),
                        d::td_t("field-hint sensitive-text", expl),
                    ])
                })
                .collect();
            d::table_wrap(
                &[
                    "Release",
                    "Tracker",
                    "Action",
                    "Shared files",
                    "Policy",
                    "Explanation",
                ],
                "scroll-sm guard-preview",
                rows,
            )
        };

        d::el_role(
            tone_cls,
            "region",
            "Dry-run prune preview".to_string(),
            false,
            vec![crate::components::dom::el2(
                "stack f-100p mw-0 g-10",
                head_row,
                items_view,
            )],
        )
    }));

    let proposals_card = d::dyn_v(move || {
        if !has_transfers.get() {
            return d::empty();
        }
        let proposals = audit.with(collect_proposals);
        if proposals.is_empty() {
            let total = audit.with(|a| i_field(a, &["total_transfers"]).max(0));
            return crate::components::dom::el2("banner ok", d::icon(IconKind::Shield, 16), d::span_t(
                        "",
                        crate::api::fmt_wrap(
                            "All ",
                            &fmt_grouped_int(total),
                            " audited transfers are currently protected — nothing is eligible for removal.",
                        ),
                    ));
        }
        let hl_cnt = audit.with(|a| i_field(a, &["protected_hardlink_count"]).max(0));
        let proposal_hashes: Vec<String> = proposals
            .iter()
            .map(|p| s_field(p, &["info_hash", "hash"]).to_string())
            .filter(|h| !h.is_empty())
            .collect();
        let all_hashes_for_chk = proposal_hashes.clone();
        let all_hashes_for_toggle = proposal_hashes.clone();
        let review_proposals = StoredValue::new(proposals.clone());
        let prop_count = proposals.len();

        let mut prop_actions = vec![d::btn_dyn(
            || "btn primary",
            move || {
                selected_prunes.get().is_empty()
                    || scanning.get()
                    || dry_running.get()
                    || !has_transfers.get()
            },
            move || crate::api::fmt_wrap("Review selection (", &(selected_prunes.get().len()), ")"),
            move || {
                let hashes: Vec<String> = selected_prunes.get_untracked().into_iter().collect();
                if hashes.is_empty() {
                    return;
                }
                let pol = delete_policy.get_untracked();
                let cnt = hashes.len();
                let props = review_proposals.get_value();
                open_prune_confirm(
                    app,
                    hashes,
                    pol,
                    &props,
                    hl_cnt,
                    crate::api::fmt_wrap("Approve ", &(cnt), " Prune Proposal(s)"),
                );
            },
        )];

        prop_actions.push(d::btn_dyn(
            || "btn",
            move || scanning.get() || dry_running.get() || !has_transfers.get(),
            move || crate::api::fmt_wrap("Review all (", &(prop_count), ")"),
            move || {
                if proposal_hashes.is_empty() {
                    return;
                }
                let pol = delete_policy.get_untracked();
                let cnt = proposal_hashes.len();
                let props = review_proposals.get_value();
                open_prune_confirm(
                    app,
                    proposal_hashes.clone(),
                    pol,
                    &props,
                    hl_cnt,
                    crate::api::fmt_wrap("Prune All Eligible (", &(cnt), ")"),
                );
            },
        ));

        let prop_body = {
            let select_all_chk = d::checkbox_aria(
                "Select all eligible proposals".to_string(),
                Box::new(move || {
                    !all_hashes_for_chk.is_empty() && {
                        let sel = selected_prunes.get();
                        all_hashes_for_chk.iter().all(|h| sel.contains(h))
                    }
                }),
                Box::new(move |chk| {
                    let list = all_hashes_for_toggle.clone();
                    selected_prunes.update(|s| {
                        if chk {
                            for h in list {
                                s.insert(h);
                            }
                        } else {
                            for h in list {
                                s.remove(&h);
                            }
                        }
                    });
                }),
            );
            let rows: Vec<AnyView> = proposals
                .into_iter()
                .map(|p| {
                    let h = s_field(&p, &["info_hash", "hash"]).to_string();
                    let h_chk = h.clone();
                    let h_row = h.clone();
                    let rel = s_field(&p, &["name", "release"]).to_string();
                    let row_chk = d::checkbox_aria(
                        crate::api::fmt_pre("Select ", &(if rel.is_empty() { &h } else { &rel })),
                        Box::new(move || selected_prunes.with(|s| s.contains(&h))),
                        Box::new(move |on| {
                            selected_prunes.update(|s| {
                                if on {
                                    s.insert(h_chk.clone());
                                } else {
                                    s.remove(&h_chk);
                                }
                            });
                        }),
                    );

                    let mut cells = audit_cells(&p);
                    cells.insert(0, d::td_v("guard-pick", row_chk));
                    tr_cls_dyn(
                        Box::new(move || {
                            if selected_prunes.with(|s| s.contains(&h_row)) {
                                "row-selected"
                            } else {
                                ""
                            }
                        }),
                        cells,
                    )
                })
                .collect();
            audit_table(Some(select_all_chk), rows)
        };

        d::section(
            "card guard-candidates",
            vec![
                crate::components::dom::el2("card-head", crate::components::dom::el2("", d::div_t(
                                    "card-title",
                                    crate::api::fmt_wrap("Review candidates (", &(prop_count), ")"),
                                ), crate::components::dom::div_s("card-sub", "Select transfers to review. Removal requires a fresh preview and your approval.")), d::el("ops-action-bar", prop_actions)),
                prop_body,
            ],
        )
    });

    let ledger = d::show_if(move || has_transfers.get(), move || audit_ledger(st));

    let history_card = d::dyn_v(move || {
        let mut name_by_hash = HashMap::new();
        audit.with(|a| {
            for e in arr_field(a, &["entries", "items", "transfers"]) {
                let ih = s_field(e, &["info_hash", "hash"])
                    .trim()
                    .to_ascii_lowercase();
                let nm = s_field(e, &["name", "release"]).trim();
                if !ih.is_empty() && !nm.is_empty() {
                    name_by_hash.insert(ih, nm.to_string());
                }
            }
        });

        // Recent audit activity
        crate::components::dom::el2(
            "card guard-history",
            d::card_head(
                "Pruning & Audit Activity Log",
                "",
                vec![d::span_dyn(
                    "badge mono",
                    Box::new(move || crate::api::fmt_suf(&(history.get().len()), " entries")),
                )],
            ),
            d::dyn_v_boxed(Box::new(move || {
                let rows = history.get();
                if rows.is_empty() {
                    return d::empty_state(
                        "No audit activity recorded yet",
                        "Dry-run simulations and approved prunes appear here with full reasons.",
                    );
                }
                let trs: Vec<AnyView> = rows
                    .into_iter()
                    .take(50)
                    .map(|h| {
                        let ts_raw = s_field(&h, &["timestamp", "created_at"]);
                        let (act_tone, act_icon, act_lbl) =
                            humanize_history_action(s_field(&h, &["action"]));
                        let ih = s_field(&h, &["info_hash"]).trim().to_string();
                        let rel_direct = s_field(&h, &["release", "name", "title"])
                            .trim()
                            .to_string();
                        let resolved_name = if !rel_direct.is_empty() {
                            Some(rel_direct)
                        } else {
                            name_by_hash.get(&ih.to_ascii_lowercase()).cloned()
                        };
                        let reason = s_field(&h, &["reason", "explanation"]).to_string();

                        let rel_cell = match resolved_name {
                            Some(nm) => super::span_safe_title(app, "sensitive-text", ih, nm),
                            None => {
                                let short = short_hash_label(&ih);
                                super::span_safe_title(app, "mono sensitive-text", ih, short)
                            }
                        };

                        d::tr_cells(vec![
                            d::td_v("", time_cell(ts_raw)),
                            d::td_v("", d::badge_icon(act_tone, act_lbl, act_icon)),
                            d::td_v("", rel_cell),
                            d::td_t("field-hint sensitive-text", reason),
                        ])
                    })
                    .collect();
                d::table_wrap(&["Time", "Action", "Release", "Reason"], "scroll-sm", trs)
            })),
        )
    });

    d::el(
        "stack guard-audit",
        vec![
            crate::components::dom::el2("card guard-overview", summary, tools),
            dry_run_callout,
            proposals_card,
            ledger,
            d::details_box(
                "work-disclosure",
                "",
                d::text("Audit history"),
                vec![history_card],
            ),
        ],
    )
}

fn audit_summary(a: &Value) -> AnyView {
    let total = i_field(a, &["total_transfers"]);
    let count = |key| i_field(a, &[key]).max(0);
    let protected = count("protected_hnr_count")
        + count("protected_bonus_count")
        + count("protected_tag_count")
        + count("protected_hardlink_count");
    let eligible = count("eligible_prune_count");
    let unregistered = count("unregistered_count");
    let candidates = if eligible + unregistered == 0 {
        collect_proposals(a).len() as i64
    } else {
        eligible + unregistered
    };
    let orphans = arr_field(a, &["orphan_files"]).len() as i64;
    let metric = |icon, class, label, number, detail| {
        crate::components::dom::el2(
            "guard-metric",
            d::span_kids(class, vec![d::icon(icon, 20)]),
            d::kpi_card(label, fmt_grouped_int(number), detail),
        )
    };
    d::section(
        "guard-breakdown",
        vec![
            metric(
                IconKind::Pipeline,
                "guard-symbol",
                "Audited transfers",
                total,
                crate::api::sbuf!(
                    count("active_downloading_count"),
                    " downloading · ",
                    count("pending_reannounce_count"),
                    " awaiting reannounce"
                ),
            ),
            metric(
                IconKind::Shield,
                "guard-symbol protected",
                "Protected",
                protected,
                crate::api::sbuf!(
                    count("protected_hnr_count"),
                    " HnR · ",
                    count("protected_bonus_count"),
                    " bonus · ",
                    count("protected_tag_count"),
                    " tag · ",
                    count("protected_hardlink_count"),
                    " hardlink"
                ),
            ),
            metric(
                IconKind::Eye,
                if candidates > 0 {
                    "guard-symbol attention"
                } else {
                    "guard-symbol"
                },
                "Eligible for review",
                candidates,
                crate::api::sbuf!(eligible, " limit met · ", unregistered, " unregistered"),
            ),
            metric(
                IconKind::Library,
                if orphans > 0 {
                    "guard-symbol attention"
                } else {
                    "guard-symbol"
                },
                "Orphan files",
                orphans,
                "Unlinked files in download folders".into(),
            ),
        ],
    )
}

fn audit_ledger(st: AuditTabState) -> AnyView {
    let AuditTabState {
        audit,
        search,
        cls_filter,
        show_all_ledger,
        ..
    } = st;
    let filters = [
        ("all", "All"),
        ("eligible", "Eligible & unregistered"),
        ("protected", "Protected"),
        ("hnr", "HnR"),
        ("bonus", "Bonus"),
        ("tag", "Tag"),
        ("hardlink", "Hardlink"),
        ("active", "Active"),
    ]
    .into_iter()
    .map(|(key, label)| {
        d::btn_pressed_dyn(
            "chip",
            "",
            Box::new(move || cls_filter.get() == key),
            label.to_string(),
            Box::new(move || cls_filter.set(key.into())),
        )
    })
    .collect();

    // Keep search, selection, and the history disclosure mounted as the
    // result set changes. Only render rows inside the current display limit.
    let results = d::dyn_v(move || {
        let query = search.get().trim().to_ascii_lowercase();
        let filter = cls_filter.get();
        let all = show_all_ledger.get();
        let mut rows = Vec::new();
        let mut matches = 0usize;
        audit.with(|a| {
            for entry in arr_field(a, &["entries"]) {
                if matches_audit_filter(entry, &filter, &query) {
                    matches += 1;
                    if all || matches <= 200 {
                        rows.push(d::tr_cells(audit_cells(entry)));
                    }
                }
            }
        });
        let count = if rows.len() < matches {
            crate::api::sbuf!(
                "Showing ",
                rows.len(),
                " of ",
                fmt_grouped_int(matches as i64)
            )
        } else if matches == 1 {
            "1 transfer".into()
        } else {
            crate::api::fmt_suf(&fmt_grouped_int(matches as i64), " transfers")
        };
        let mut meta = vec![d::el_role(
            "guard-count",
            "status",
            String::new(),
            false,
            vec![d::text_s(count)],
        )];
        if matches > 200 {
            meta.push(d::btn(
                "btn xs ghost",
                if all { "Show first 200" } else { "Show all" },
                move || show_all_ledger.update(|v| *v = !*v),
            ));
        }
        if !query.is_empty() || filter != "all" {
            meta.push(d::btn("btn xs ghost", "Clear filters", move || {
                search.set(String::new());
                cls_filter.set("all".into());
            }));
        }
        let table = if rows.is_empty() {
            d::empty_state(
                "No matching transfers",
                "Try a different classification or search term.",
            )
        } else {
            audit_table(None, rows)
        };
        vec![d::el("guard-results", meta), table].into_any()
    });

    d::section(
        "card guard-ledger",
        vec![
            crate::components::dom::h3_s("card-title", "Transfer decisions"),
            crate::components::dom::el2(
                "ops-filter-bar",
                d::el_role(
                    "chip-bar",
                    "group",
                    "Filter transfers by classification".into(),
                    false,
                    filters,
                ),
                crate::components::dom::el2(
                    "guard-search",
                    d::icon(IconKind::Search, 16),
                    d::input_aria(
                        "search",
                        "",
                        "Release, tracker or reason",
                        "Filter transfers",
                        search,
                        None,
                    ),
                ),
            ),
            results,
        ],
    )
}

fn matches_audit_filter(entry: &Value, filter: &str, query: &str) -> bool {
    if filter == "all" && query.is_empty() {
        return true;
    }
    let raw = s_field(entry, &["classification", "status"]);
    let cls = normalize_cls_key(raw);
    let included = match filter {
        "eligible" => matches!(cls, "eligible_for_prune" | "unregistered"),
        "protected" => matches!(
            cls,
            "protected_hnr" | "protected_bonus" | "protected_tag" | "protected_hardlink"
        ),
        "hnr" => cls == "protected_hnr",
        "bonus" => cls == "protected_bonus",
        "tag" => cls == "protected_tag",
        "hardlink" => cls == "protected_hardlink",
        "active" => matches!(cls, "active_downloading" | "pending_reannounce"),
        _ => true,
    };
    included
        && (query.is_empty()
            || crate::api::sbuf!(
                s_field(entry, &["name", "release"]),
                " ",
                s_field(entry, &["tracker_domain", "tracker"]),
                " ",
                raw,
                " ",
                classification_badge(raw).2,
                " ",
                s_field(entry, &["reason", "explanation"]),
                " ",
                s_field(entry, &["recommended_action", "action"])
            )
            .to_ascii_lowercase()
            .contains(query))
}

fn audit_table(select_all: Option<AnyView>, rows: Vec<AnyView>) -> AnyView {
    let mut headers = vec![
        d::th_cell("guard-release", "", d::text("Release")),
        d::th_cell("guard-tracker", "", d::text("Tracker")),
        d::th_cell("guard-class", "", d::text("Classification")),
        d::th_cell("guard-seed", "", d::text("Seed time")),
        d::th_cell("guard-ratio", "", d::text("Ratio")),
        d::th_cell(
            "guard-files",
            "Files with more than one hardlink. Removing unshared files preserves these files.",
            d::text("Shared files"),
        ),
        d::th_cell("guard-decision", "", d::text("Action and reason")),
    ];
    let class = if let Some(checkbox) = select_all {
        headers.insert(0, d::th_cell("guard-pick", "", checkbox));
        "guard-table scroll-md"
    } else {
        "guard-table scroll-lg"
    };
    d::table_custom(headers, class, rows)
}

fn audit_cells(entry: &Value) -> Vec<AnyView> {
    let release = s_field(entry, &["name", "release"]);
    let tracker = s_field(entry, &["tracker_domain", "tracker"]);
    let (tone, icon, label) = classification_badge(s_field(entry, &["classification", "status"]));
    let action = humanize_recommended_action(s_field(entry, &["recommended_action", "action"]));
    let reason = s_field(entry, &["reason", "explanation"]);
    let mut decision = Vec::new();
    if action != "—" {
        decision.push(d::strong_t(action));
    }
    if !reason.is_empty() {
        decision.push(d::span_t("field-hint sensitive-text", reason.into()));
    }
    vec![
        d::td_t("guard-release sensitive-text", release.into()),
        d::td_t(
            "guard-tracker sensitive-text",
            if tracker.is_empty() { "—" } else { tracker }.into(),
        ),
        d::td_v("guard-class", d::badge_icon(tone, label, icon)),
        d::td_t(
            "guard-seed num",
            format_seed_hours(f_field(entry, &["seed_time_hours"])),
        ),
        d::td_v(
            "guard-ratio num",
            d::sensitive(fmt_fixed2(f_field(entry, &["ratio"]))),
        ),
        shared_files_cell(entry),
        d::td_ex("guard-decision", String::new(), decision),
    ]
}

fn rules_tab(
    app: AppState,
    rules_val: RwSignal<Value>,
    audit: RwSignal<Value>,
    sub: RwSignal<String>,
    search: RwSignal<String>,
    cls_filter: RwSignal<String>,
) -> AnyView {
    // Card 1: Tracker Protection Rules state
    let add_tracker_open = d::sig_bool(false);
    let editing_tracker_id = d::sig_opt_str();

    // Card 2: Share Limit Rules state
    let sl_form_open = d::sig_bool(false);
    let sl_editing_id = d::sig_opt_str();
    let sl_base = d::sig_null();
    let sl_busy = d::sig_bool(false);
    let sl_name = d::sig_str("");
    let sl_priority = d::sig_str("10");
    let sl_domains = d::sig_str("");
    let sl_inc_cats = d::sig_str("");
    let sl_exc_tags = d::sig_str("");
    let sl_min_seed_mins = d::sig_str("1440");
    let sl_max_seed_mins = d::sig_str("");
    let sl_max_ratio = d::sig_str("");
    let sl_cleanup = d::sig_bool(false);
    let sl_resume = d::sig_bool(true);
    let sl_enabled = d::sig_bool(true);

    let reset_sl_form = move || {
        sl_editing_id.set(None);
        sl_base.set(Value::Null);
        sl_name.set(String::new());
        sl_priority.set("10".into());
        sl_domains.set(String::new());
        sl_inc_cats.set(String::new());
        sl_exc_tags.set(String::new());
        sl_min_seed_mins.set("1440".into());
        sl_max_seed_mins.set(String::new());
        sl_max_ratio.set(String::new());
        sl_cleanup.set(false);
        sl_resume.set(true);
        sl_enabled.set(true);
    };

    let load_sl_edit = move |r: &Value| {
        let id = {
            let s = s_field(r, &["id"]).to_string();
            if s.is_empty() {
                s_field(r, &["name"]).to_string()
            } else {
                s
            }
        };
        sl_editing_id.set(Some(id));
        sl_base.set(r.clone());
        sl_name.set(s_field(r, &["name"]).to_string());
        sl_priority.set(i_field(r, &["priority"]).to_string());
        sl_domains.set(join_str_arr(r, "tracker_domains"));
        sl_inc_cats.set(join_str_arr(r, "include_categories"));
        sl_exc_tags.set(join_str_arr(r, "exclude_tags"));
        sl_min_seed_mins.set(i_field(r, &["min_seeding_time_mins"]).max(0).to_string());
        sl_max_seed_mins.set(
            r.get("max_seeding_time_mins")
                .and_then(Value::as_i64)
                .map(|v| v.to_string())
                .unwrap_or_default(),
        );
        sl_max_ratio.set(
            r.get("max_ratio")
                .and_then(Value::as_f64)
                .map(super::rule::trim_num)
                .unwrap_or_default(),
        );
        sl_cleanup.set(b_field(r, &["cleanup"]));
        sl_resume.set(b_field(r, &["resume_torrent_after_change"]));
        sl_enabled.set(b_field(r, &["enabled"]));
        sl_form_open.set(true);
    };

    // Card 3: Tag Automation Rules state
    let auto_dry_out = crate::components::dom::sig_opt_val();
    let auto_running = d::sig_bool(false);
    let auto_form_open = d::sig_bool(false);
    let auto_editing_id = d::sig_opt_str();
    let auto_base = d::sig_null();
    let auto_busy = d::sig_bool(false);
    let au_name = d::sig_str("");
    let au_kind = d::sig_str("no_hardlinks");
    let au_priority = d::sig_str("10");
    let au_inc_cats = d::sig_str("");
    let au_exc_cats = d::sig_str("");
    let au_exc_tags = d::sig_str("");
    let au_tracker_pat = d::sig_str("");
    let au_add_tag = d::sig_str("");
    let au_set_cat = d::sig_str("");
    let au_remove_unmatched = d::sig_bool(true);
    let au_enabled = d::sig_bool(true);

    let reset_auto_form = move || {
        auto_editing_id.set(None);
        auto_base.set(Value::Null);
        au_name.set(String::new());
        au_kind.set("no_hardlinks".into());
        au_priority.set("10".into());
        au_inc_cats.set(String::new());
        au_exc_cats.set(String::new());
        au_exc_tags.set(String::new());
        au_tracker_pat.set(String::new());
        au_add_tag.set(String::new());
        au_set_cat.set(String::new());
        au_remove_unmatched.set(true);
        au_enabled.set(true);
    };

    let load_auto_edit = move |r: &Value| {
        let id = {
            let s = s_field(r, &["id"]).to_string();
            if s.is_empty() {
                s_field(r, &["name"]).to_string()
            } else {
                s
            }
        };
        auto_editing_id.set(Some(id));
        auto_base.set(r.clone());
        au_name.set(s_field(r, &["name"]).to_string());
        let rk = s_field(r, &["rule_kind", "kind"]);
        au_kind.set(if rk.is_empty() {
            "no_hardlinks".into()
        } else {
            rk.into()
        });
        au_priority.set(i_field(r, &["priority"]).to_string());
        let m = r.get("matcher").cloned().unwrap_or(Value::Null);
        au_inc_cats.set(join_str_arr(&m, "categories"));
        au_exc_cats.set(join_str_arr(&m, "exclude_categories"));
        au_exc_tags.set(join_str_arr(&m, "exclude_tags"));
        au_tracker_pat.set(s_field(&m, &["tracker_pattern"]).to_string());
        let act = r.get("action").cloned().unwrap_or(Value::Null);
        au_add_tag.set(s_field(&act, &["add_tag"]).to_string());
        au_set_cat.set(s_field(&act, &["set_category"]).to_string());
        au_remove_unmatched.set(b_field(&act, &["remove_tag_when_unmatched"]));
        au_enabled.set(b_field(r, &["enabled"]));
        auto_form_open.set(true);
    };

    // -----------------------------------------------------------------------
    // Card 1: Tracker Protection Rules
    // -----------------------------------------------------------------------
    let tracker_head = crate::components::dom::el2("card-head", crate::components::dom::el2("", crate::components::dom::el2("flex wrap", crate::components::dom::div_s("card-title", "Tracker Protection Rules"), d::span_dyn(
                                "badge mono",
                                Box::new(move || {
                                    rules_val.with(|raw| {
                                        split_rule_groups(raw).0.len().to_string()
                                    })
                                }),
                            )), crate::components::dom::div_s("card-sub", "Set the minimum sharing time or upload ratio for a tracker and choose when removal is allowed.")), crate::components::dom::el1("ops-action-bar", super::btn_expanded_kids(
                    Box::new(|| "btn sm primary"),
                    Box::new(move || add_tracker_open.get()),
                    Box::new(move || {
                        let next = !add_tracker_open.get_untracked();
                        if next {
                            editing_tracker_id.set(None);
                        }
                        add_tracker_open.set(next);
                    }),
                    vec![
                        d::dyn_v_boxed(Box::new(move || {
                            d::icon(
                                if add_tracker_open.get() {
                                    IconKind::Close
                                } else {
                                    IconKind::Plus
                                },
                                14,
                            )
                        })),
                        d::span_dyn(
                            "",
                            Box::new(move || {
                                if add_tracker_open.get() {
                                    "Close Form"
                                } else {
                                    "Add Tracker Rule"
                                }
                                .into()
                            }),
                        ),
                    ],
                )));

    let tracker_create_form = d::show_if(
        move || add_tracker_open.get(),
        move || {
            super::rule::tracker_rule_editor(
                app,
                rules_val,
                audit,
                json!({}),
                true,
                Callback::new(move |_| add_tracker_open.set(false)),
            )
        },
    );

    // Key the list solely by sorted rule IDs so background audit/rule refreshes
    // never unmount an open inline tracker rule editor.
    let tracker_keys = Memo::new(move |_| {
        rules_val.with(|raw| {
            let mut list = split_rule_groups(raw).0;
            crate::api::sort_slice_by(&mut list, |a, b| {
                (!b_field(a, &["enabled"]), i_field(a, &["priority"]))
                    .cmp(&(!b_field(b, &["enabled"]), i_field(b, &["priority"])))
                    .then_with(|| {
                        s_field(a, &["tracker_domain"])
                            .to_ascii_lowercase()
                            .cmp(&s_field(b, &["tracker_domain"]).to_ascii_lowercase())
                    })
            });
            list.into_iter()
                .map(|r| {
                    let s = s_field(&r, &["id"]).to_string();
                    if s.is_empty() {
                        s_field(&r, &["tracker_domain"]).to_string()
                    } else {
                        s
                    }
                })
                .collect::<Vec<_>>()
        })
    });

    let tracker_list = d::dyn_v(move || {
        let keys = tracker_keys.get();
        if keys.is_empty() {
            if add_tracker_open.get() {
                return d::empty();
            }
            return d::p_s(
                "field-hint",
                "Built-in rules apply until you add a tracker rule.",
            );
        }

        let cards: Vec<AnyView> = keys
            .into_iter()
            .map(|id_key| {
                let id_edit_check = id_key.clone();
                let id_edit_btn = id_key.clone();
                let id_del = id_key.clone();
                let id_editor = id_key.clone();
                let id_find_head = id_key.clone();
                let id_find_sum = id_key.clone();
                let id_find_cov = id_key.clone();
                let id_find_ed = id_key.clone();

                let card_head = d::dyn_v(move || {
                    let Some(r) = rules_val.with(|raw| {
                        split_rule_groups(raw).0.into_iter().find(|r| {
                            let s = s_field(r, &["id"]);
                            if s.is_empty() {
                                s_field(r, &["tracker_domain"]) == id_find_head
                            } else {
                                s == id_find_head
                            }
                        })
                    }) else {
                        return d::empty();
                    };
                    let domain = s_field(&r, &["tracker_domain"]).to_string();
                    let disp = {
                        let s = s_field(&r, &["display_name"]);
                        if s.is_empty() {
                            domain.clone()
                        } else {
                            s.to_string()
                        }
                    };
                    let tag = s_field(&r, &["tracker_tag"]).to_string();
                    let enabled = b_field(&r, &["enabled"]);
                    let dom_stats = domain.clone();
                    let dom_jump = domain.clone();
                    let stats_total = audit.with(|a| {
                        super::rule::TrackerAuditStats::from_audit(&dom_stats, a).total
                    });

                    let mut sub_row = vec![d::span_t("field-hint mono sensitive-text", domain)];
                    if !tag.is_empty() {
                        sub_row.push(d::span_t("badge mono sensitive-text", tag));
                    }
                    if stats_total > 0 {
                        sub_row.push(d::span_t(
                            "badge mono",
                            crate::api::fmt_suf(&fmt_grouped_int(stats_total as i64), " transfers"),
                        ));
                    }

                    let r_toggle = r.clone();
                    let disp_pause = disp.clone();
                    let disp_del = disp.clone();
                    let id_edit_cmp = id_edit_check.clone();
                    let id_edit_lbl = id_edit_check.clone();
                    let id_edit_act = id_edit_btn.clone();
                    let id_del_act = id_del.clone();

                    let mut actions = vec![super::btn_expanded_kids(
                        Box::new(|| "btn sm"),
                        Box::new(move || editing_tracker_id.get().as_deref() == Some(id_edit_cmp.as_str())),
                        Box::new(move || {
                            let is_open = editing_tracker_id
                                .get_untracked()
                                .as_deref()
                                == Some(id_edit_act.as_str());
                            if is_open {
                                editing_tracker_id.set(None);
                            } else {
                                add_tracker_open.set(false);
                                editing_tracker_id.set(Some(id_edit_act.clone()));
                            }
                        }),
                        vec![d::span_dyn(
                            "",
                            Box::new(move || {
                                if editing_tracker_id.get().as_deref() == Some(id_edit_lbl.as_str()) {
                                    "Close"
                                } else {
                                    "Edit"
                                }
                                .into()
                            }),
                        )],
                    )];
                    if stats_total > 0 {
                        actions.push(d::btn(
                            "btn sm ghost",
                            "View transfers",
                            Box::new(move || {
                                cls_filter.set("all".into());
                                search.set(dom_jump.clone());
                                sub.set("audit".into());
                            }),
                        ));
                    }
                    actions.push(d::btn(
                        "btn sm",
                        if enabled { "Pause" } else { "Enable" },
                        Box::new(move || {
                            let mut updated = r_toggle.clone();
                            if let Some(obj) = updated.as_object_mut() {
                                obj.insert("enabled".into(), json!(!enabled));
                                obj.remove("updated_at");
                            }
                            if enabled {
                                app.danger_confirm.set(Some(DangerConfirmReq {
                                    title: "Pause Tracker Rule?".into(),
                                    subtitle: disp_pause.clone(),
                                    blast_summary: "Disables active HnR and Permaseed protection for matching transfers until re-enabled.".into(),
                                    confirm_label: "Pause Rule".into(),
                                    ack_label: Some("I understand matching transfers will lose this rule's protection.".into()),
                                    endpoint: super::rule::RULES_ENDPOINT.into(),
                                    method: "POST".into(),
                                    payload: updated,
                                    on_done_msg: "Rule paused".into(),
                                }));
                                return;
                            }
                            let sent = updated.clone();
                            spawn_req_cb(
                                app,
                                "POST",
                                super::rule::RULES_ENDPOINT.into(),
                                Some(updated),
                                None,
                                "Failed to enable rule",
                                Box::new(move |_| {
                                    let _ = rules_val.try_update(|all| super::rule::put(all, &sent));
                                    app.toast("ok", "Rule enabled");
                                    app.trigger_refresh();
                                }),
                            );
                        }),
                    ));
                    actions.push(d::btn(
                        "btn sm danger",
                        "Delete",
                        Box::new(move || {
                            app.confirm_delete(
                                "Delete Tracker Rule?",
                                disp_del.clone(),
                                "Deletes this tracker rule. Matching transfers will revert to lower-priority or built-in defaults.".into(),
                                "Delete Rule",
                                crate::api::fmt_pre(
                                    "/api/v1/guardian/rules/tracker/",
                                    &url_encode(&id_del_act),
                                ),
                                "Tracker rule deleted",
                            );
                        }),
                    ));

                    crate::components::dom::el2("guard-rule-head", crate::components::dom::el2("stack g-4 mw-0", crate::components::dom::el2("flex wrap", d::strong_cls("guard-rule-name sensitive-text", disp), d::badge_icon(
                                                if enabled { "ok" } else { "info" },
                                                if enabled { "Enabled".into() } else { "Paused".into() },
                                                if enabled { IconKind::Check } else { IconKind::Pause },
                                            )), d::el("flex wrap g-6", sub_row)), d::el("ops-action-bar", actions))
                });

                let summary_grid = d::dyn_v(move || {
                    let Some(r) = rules_val.with(|raw| {
                        split_rule_groups(raw).0.into_iter().find(|r| {
                            let s = s_field(r, &["id"]);
                            if s.is_empty() {
                                s_field(r, &["tracker_domain"]) == id_find_sum
                            } else {
                                s == id_find_sum
                            }
                        })
                    }) else {
                        return d::empty();
                    };
                    let domain = s_field(&r, &["tracker_domain"]);
                    let (min_main, min_sub) = super::rule::format_min_goal(
                        domain,
                        f_field(&r, &["min_seed_hours"]),
                        f_field(&r, &["min_ratio"]),
                        b_field(&r, &["enforce_hnr"]),
                    );
                    let (after_main, after_sub) = super::rule::format_after_min(
                        b_field(&r, &["protect_bonus_points"]),
                        r.get("max_seed_days").and_then(Value::as_f64),
                        r.get("max_ratio").and_then(Value::as_f64),
                        r.get("max_inactive_days").and_then(Value::as_f64),
                    );
                    let del_pol = humanize_delete_policy(s_field(&r, &["delete_policy"]));
                    let del_sub = match s_field(&r, &["delete_policy"]).trim().to_ascii_lowercase().as_str() {
                        "torrent_only" => "Keeps all disk files",
                        _ => "Preserves shared library files",
                    };
                    let prio = i_field(&r, &["priority"]);
                    crate::components::dom::el3("guard-rule-summary", crate::components::dom::el3("guard-rule-fact", crate::components::dom::span_s("field-label", "Minimum obligation"), d::strong_t(min_main), d::span_t("field-hint", min_sub)), crate::components::dom::el3("guard-rule-fact", crate::components::dom::span_s("field-label", "After minimum"), d::strong_t(after_main), d::span_t("field-hint", after_sub)), crate::components::dom::el3("guard-rule-fact", crate::components::dom::span_s("field-label", "Removal safety"), d::strong_t(del_pol.into()), d::span_t(
                                        "field-hint",
                                        crate::api::sbuf!(del_sub, " · Priority ", prio),
                                    )))
                });

                let coverage = d::dyn_v(move || {
                    let Some(r) = rules_val.with(|raw| {
                        split_rule_groups(raw).0.into_iter().find(|r| {
                            let s = s_field(r, &["id"]);
                            if s.is_empty() {
                                s_field(r, &["tracker_domain"]) == id_find_cov
                            } else {
                                s == id_find_cov
                            }
                        })
                    }) else {
                        return d::empty();
                    };
                    let domain = s_field(&r, &["tracker_domain"]);
                    let stats = audit.with(|a| super::rule::TrackerAuditStats::from_audit(domain, a));
                    if stats.total == 0 {
                        return d::empty();
                    }
                    let enabled = b_field(&r, &["enabled"]);
                    let enforce = b_field(&r, &["enforce_hnr"]);
                    let permaseed = b_field(&r, &["protect_bonus_points"]);
                    let owing = stats.owing_count(
                        f_field(&r, &["min_seed_hours"]),
                        f_field(&r, &["min_ratio"]),
                    );
                    let met = stats.total.saturating_sub(owing);
                    let held_pct = (owing as f64 / stats.total as f64) * 100.0;
                    let met_pct = 100.0 - held_pct;
                    let legend = if !stats.hnr_enforced {
                        "Global HnR protection is off".into()
                    } else if !enabled {
                        crate::api::fmt_wrap(
                            "Rule is paused — ",
                            &fmt_grouped_int(stats.total as i64),
                            " transfers not protected by this rule",
                        )
                    } else if !enforce {
                        crate::api::sbuf!(
                            fmt_grouped_int(stats.total as i64),
                            " audited transfers · HnR floor disabled",
                            if permaseed { " (kept by Permaseed)" } else { "" }
                        )
                    } else {
                        crate::api::sbuf!(
                            fmt_grouped_int(owing as i64),
                            " under minimum · ",
                            fmt_grouped_int(met as i64),
                            " met minimum (",
                            if permaseed {
                                "kept by Permaseed"
                            } else {
                                "eligible for review"
                            },
                            ")"
                        )
                    };
                    let held_pct_css = crate::api::fmt_suf(&fmt_fixed2(held_pct), "%");
                    let met_pct_css = crate::api::fmt_suf(&fmt_fixed2(met_pct), "%");
                    view! {
                        <div class="guard-coverage">
                            <div class="guard-coverage-track" aria-hidden="true">
                                <div class="guard-coverage-held" style:--pct=held_pct_css></div>
                                <div class="guard-coverage-met" style:--pct=met_pct_css></div>
                            </div>
                            <div class="guard-coverage-legend num">{legend}</div>
                        </div>
                    }
                    .into_any()
                });

                let editor_slot = d::show_if(
                    move || editing_tracker_id.get().as_deref() == Some(id_editor.as_str()),
                    move || {
                        let initial = rules_val
                            .with_untracked(|raw| {
                                split_rule_groups(raw).0.into_iter().find(|r| {
                                    let s = s_field(r, &["id"]);
                                    if s.is_empty() {
                                        s_field(r, &["tracker_domain"]) == id_find_ed
                                    } else {
                                        s == id_find_ed
                                    }
                                })
                            })
                            .unwrap_or(Value::Null);
                        super::rule::tracker_rule_editor(
                            app,
                            rules_val,
                            audit,
                            initial,
                            false,
                            Callback::new(move |_| editing_tracker_id.set(None)),
                        )
                    },
                );

                crate::components::dom::el4("guard-rule-card", card_head, summary_grid, coverage, editor_slot)
            })
            .collect();

        d::el("guard-rule-list", cards)
    });

    let tracker_card = crate::components::dom::el3(
        "card",
        tracker_head,
        tracker_create_form,
        d::hide_when(Box::new(move || add_tracker_open.get()), tracker_list),
    );

    // -----------------------------------------------------------------------
    // Card 2: Share Limit Rules
    // -----------------------------------------------------------------------
    let sl_head = crate::components::dom::el2(
        "card-head",
        crate::components::dom::el2(
            "",
            crate::components::dom::el2(
                "flex wrap",
                crate::components::dom::div_s("card-title", "Share Limit Rules"),
                d::span_dyn(
                    "badge mono",
                    Box::new(move || {
                        rules_val.with(|raw| split_rule_groups(raw).1.len().to_string())
                    }),
                ),
            ),
            crate::components::dom::div_s(
                "card-sub",
                "Set different sharing limits for certain trackers, categories or tags.",
            ),
        ),
        crate::components::dom::el1(
            "ops-action-bar",
            super::btn_expanded_kids(
                Box::new(|| "btn sm primary"),
                Box::new(move || sl_form_open.get()),
                Box::new(move || {
                    if sl_form_open.get_untracked() {
                        reset_sl_form();
                        sl_form_open.set(false);
                    } else {
                        reset_sl_form();
                        sl_form_open.set(true);
                    }
                }),
                vec![
                    d::dyn_v_boxed(Box::new(move || {
                        d::icon(
                            if sl_form_open.get() {
                                IconKind::Close
                            } else {
                                IconKind::Plus
                            },
                            14,
                        )
                    })),
                    d::span_dyn(
                        "",
                        Box::new(move || {
                            if sl_form_open.get() {
                                "Close Form"
                            } else {
                                "Add Share Limit Rule"
                            }
                            .into()
                        }),
                    ),
                ],
            ),
        ),
    );

    let sl_form = d::show_if(
        move || sl_form_open.get(),
        move || {
            let is_edit = sl_editing_id.get().is_some();
            let name_field = if is_edit {
                super::rule::locked_rule_field(
                    "Rule Name",
                    sl_name,
                    "Locked because share limit rules are keyed by name.",
                )
            } else {
                d::field_input_ty("Rule Name *", "text", "e.g. Public Trackers Cap", sl_name)
            };
            d::el(
                "guard-rule-editor stack",
                vec![
                    d::strong_cls(
                        "fs-sm",
                        if is_edit {
                            "Edit Share Limit Rule"
                        } else {
                            "Add Share Limit Rule"
                        }
                        .into(),
                    ),
                    crate::components::dom::el2(
                        "two-col",
                        name_field,
                        d::num_field("Priority (lower runs first)", "0", "1", "10", sl_priority),
                    ),
                    crate::components::dom::el3(
                        "three-col",
                        d::field_input_ty(
                            "Tracker Domains (comma-separated)",
                            "text",
                            "e.g. tracker.example.org",
                            sl_domains,
                        ),
                        d::field_input_ty(
                            "Include Categories (comma-separated)",
                            "text",
                            "e.g. tv, movies",
                            sl_inc_cats,
                        ),
                        d::field_input_ty(
                            "Exclude Tags (comma-separated)",
                            "text",
                            "e.g. keep, permaseed",
                            sl_exc_tags,
                        ),
                    ),
                    crate::components::dom::el3(
                        "three-col",
                        d::num_field(
                            "Minimum sharing time (minutes)",
                            "0",
                            "1",
                            "1440",
                            sl_min_seed_mins,
                        ),
                        d::num_field(
                            "Maximum minutes (optional)",
                            "0",
                            "1",
                            "e.g. 20160",
                            sl_max_seed_mins,
                        ),
                        d::num_field("Max Ratio (optional)", "0", "0.1", "e.g. 2.0", sl_max_ratio),
                    ),
                    crate::components::dom::el3(
                        "flex wrap g-14",
                        d::checkbox_row(
                            "check-row",
                            "Allow cleanup after the limit is met",
                            sl_cleanup,
                        ),
                        d::checkbox_row(
                            "check-row",
                            "Resume sharing after applying the rule",
                            sl_resume,
                        ),
                        d::checkbox_row("check-row", "Enabled", sl_enabled),
                    ),
                    crate::components::dom::el2(
                        "guard-editor-foot",
                        crate::components::dom::el0(""),
                        crate::components::dom::el2(
                            "ops-action-bar",
                            d::btn_busy_lbl(
                                "btn primary",
                                if is_edit {
                                    "Save Share Limit Rule"
                                } else {
                                    "Create Share Limit Rule"
                                },
                                "Saving…",
                                Box::new(move || sl_busy.get()),
                                Box::new(move || {
                                    let name = sl_name.get_untracked().trim().to_string();
                                    if name.is_empty() {
                                        app.toast("warn", "Enter a share limit rule name");
                                        return;
                                    }
                                    let prio = match super::parse_req_i64(
                                        &sl_priority.get_untracked(),
                                        "Priority",
                                        Some(0),
                                        Some(10_000),
                                    ) {
                                        Ok(v) => v as i32,
                                        Err(msg) => {
                                            app.toast("warn", msg);
                                            return;
                                        }
                                    };
                                    let min_mins = match super::parse_req_i64(
                                        &sl_min_seed_mins.get_untracked(),
                                        "Minimum sharing time (minutes)",
                                        Some(0),
                                        None,
                                    ) {
                                        Ok(v) => v,
                                        Err(msg) => {
                                            app.toast("warn", msg);
                                            return;
                                        }
                                    };
                                    let max_mins: Option<i64> = match super::parse_opt_u64(
                                        &sl_max_seed_mins.get_untracked(),
                                        "Max Seed Minutes",
                                        true,
                                    ) {
                                        Ok(v) => v.map(|n| n as i64),
                                        Err(msg) => {
                                            app.toast("warn", msg);
                                            return;
                                        }
                                    };
                                    let max_r = match parse_opt_non_neg_f64(
                                        &sl_max_ratio.get_untracked(),
                                    ) {
                                        Ok(v) => v,
                                        Err(msg) => {
                                            app.toast("warn", msg);
                                            return;
                                        }
                                    };
                                    let mut body = {
                                        let b = sl_base.get_untracked();
                                        if b.is_object() {
                                            b
                                        } else {
                                            json!({})
                                        }
                                    };
                                    if let Some(obj) = body.as_object_mut() {
                                        obj.insert(
                                            "id".into(),
                                            json!(sl_editing_id
                                                .get_untracked()
                                                .unwrap_or_default()),
                                        );
                                        obj.insert("name".into(), json!(name));
                                        obj.insert("priority".into(), json!(prio));
                                        obj.insert(
                                            "enabled".into(),
                                            json!(sl_enabled.get_untracked()),
                                        );
                                        obj.insert(
                                            "include_categories".into(),
                                            json!(split_csv(&sl_inc_cats.get_untracked())),
                                        );
                                        obj.entry("exclude_categories".into())
                                            .or_insert_with(|| json!([]));
                                        obj.entry("include_all_tags".into())
                                            .or_insert_with(|| json!([]));
                                        obj.entry("include_any_tags".into())
                                            .or_insert_with(|| json!([]));
                                        obj.insert(
                                            "exclude_tags".into(),
                                            json!(split_csv(&sl_exc_tags.get_untracked())),
                                        );
                                        obj.insert(
                                            "tracker_domains".into(),
                                            json!(split_csv(&sl_domains.get_untracked())),
                                        );
                                        obj.insert("max_ratio".into(), json!(max_r));
                                        obj.insert("max_seeding_time_mins".into(), json!(max_mins));
                                        obj.entry("max_inactive_time_mins".into())
                                            .or_insert(Value::Null);
                                        obj.insert("min_seeding_time_mins".into(), json!(min_mins));
                                        obj.entry("limit_upload_speed_kib".into())
                                            .or_insert(Value::Null);
                                        obj.insert(
                                            "cleanup".into(),
                                            json!(sl_cleanup.get_untracked()),
                                        );
                                        obj.insert("delete_hardlinked".into(), json!(false));
                                        obj.insert(
                                            "resume_torrent_after_change".into(),
                                            json!(sl_resume.get_untracked()),
                                        );
                                        obj.entry("add_group_to_tag".into())
                                            .or_insert_with(|| json!(false));
                                        obj.remove("updated_at");
                                    }
                                    spawn_req_cb(
                                        app,
                                        "POST",
                                        "/api/v1/guardian/rules/share_limit".into(),
                                        Some(body),
                                        Some(sl_busy),
                                        "Failed to save share limit rule",
                                        Box::new(move |_| {
                                            reset_sl_form();
                                            let _ = sl_form_open.try_set(false);
                                            app.toast("ok", "Share limit rule saved");
                                            app.trigger_refresh();
                                        }),
                                    );
                                }),
                            ),
                            d::btn(
                                "btn ghost",
                                "Cancel",
                                Box::new(move || {
                                    reset_sl_form();
                                    sl_form_open.set(false);
                                }),
                            ),
                        ),
                    ),
                ],
            )
        },
    );

    let sl_table = d::dyn_v(move || {
        let share_rules = rules_val.with(|raw| split_rule_groups(raw).1);
        if share_rules.is_empty() {
            return d::empty();
        }
        let rows: Vec<AnyView> = share_rules
            .into_iter()
            .map(|r| {
                let id = {
                    let s = s_field(&r, &["id"]).to_string();
                    if s.is_empty() {
                        s_field(&r, &["name"]).to_string()
                    } else {
                        s
                    }
                };
                let name = s_field(&r, &["name"]).to_string();
                let doms = join_str_arr(&r, "tracker_domains");
                let cats = join_str_arr(&r, "include_categories");
                let scope = match (doms.is_empty(), cats.is_empty()) {
                    (false, false) => crate::api::sbuf!(doms, " · ", cats),
                    (false, true) => doms,
                    (true, false) => crate::api::fmt_pre("Categories: ", &cats),
                    (true, true) => "All transfers".into(),
                };
                let min_m = i_field(&r, &["min_seeding_time_mins"]).max(0) as f64 / 60.0;
                let max_m = r.get("max_seeding_time_mins").and_then(Value::as_i64);
                let max_r = r.get("max_ratio").and_then(Value::as_f64);
                let lim_str = crate::api::sbuf!(
                    format_seed_hours(min_m),
                    " min",
                    max_m
                        .map(|m| crate::api::fmt_wrap(
                            " / ",
                            &format_seed_hours(m as f64 / 60.0),
                            " max"
                        ))
                        .unwrap_or_default(),
                    max_r
                        .map(|mr| crate::api::fmt_pre(" / Ratio ", &fmt_fixed2(mr)))
                        .unwrap_or_default()
                );
                let cleanup = b_field(&r, &["cleanup"]);
                let enabled = b_field(&r, &["enabled"]);
                let r_edit = r.clone();
                let r_toggle = r.clone();
                let name_del = name.clone();
                let id_del = id;

                d::tr_cells(vec![
                    d::td_v("", d::strong_cls("sensitive-text", name)),
                    d::td_t("field-hint sensitive-text", scope),
                    d::td_t("mono", lim_str),
                    d::td_v(
                        "",
                        d::status_badge(
                            if cleanup { "warn" } else { "info" },
                            if cleanup {
                                "Cleanup Enabled".into()
                            } else {
                                "Tag / Limit Only".into()
                            },
                        ),
                    ),
                    d::td_v(
                        "",
                        d::status_badge(
                            if enabled { "ok" } else { "info" },
                            if enabled {
                                "Enabled".into()
                            } else {
                                "Paused".into()
                            },
                        ),
                    ),
                    d::td_v(
                        "",
                        crate::components::dom::el3("flex wrap g-4", d::btn(
                                    "btn xs",
                                    "Edit",
                                    Box::new(move || load_sl_edit(&r_edit)),
                                ), d::btn(
                                    "btn xs",
                                    if enabled { "Pause" } else { "Enable" },
                                    Box::new(move || {
                                        let mut updated = r_toggle.clone();
                                        if let Some(obj) = updated.as_object_mut() {
                                            obj.insert("enabled".into(), json!(!enabled));
                                            obj.remove("updated_at");
                                        }
                                        spawn_req_cb(
                                            app,
                                            "POST",
                                            "/api/v1/guardian/rules/share_limit".into(),
                                            Some(updated),
                                            None,
                                            "Failed to update share limit rule",
                                            Box::new(move |_| {
                                                app.toast(
                                                    "ok",
                                                    if enabled {
                                                        "Share limit rule paused"
                                                    } else {
                                                        "Share limit rule enabled"
                                                    },
                                                );
                                                app.trigger_refresh();
                                            }),
                                        );
                                    }),
                                ), d::btn(
                                    "btn xs danger",
                                    "Delete",
                                    Box::new(move || {
                                        app.confirm_delete(
                                            "Delete Share Limit Rule?",
                                            name_del.clone(),
                                            "Deletes this share limit rule and stops enforcing its ratio and seed-time cleanup limits.".into(),
                                            "Delete Rule",
                                            crate::api::fmt_pre(
                                                "/api/v1/guardian/rules/share_limit/",
                                                &url_encode(&id_del),
                                            ),
                                            "Share limit rule deleted",
                                        );
                                    }),
                                )),
                    ),
                ])
            })
            .collect();
        d::table_wrap(
            &[
                "Rule",
                "Scope",
                "Seed / Ratio Limits",
                "Cleanup",
                "Status",
                "Actions",
            ],
            "guard-simple-table",
            rows,
        )
    });

    let share_card = crate::components::dom::el3(
        "card",
        sl_head,
        sl_form,
        d::hide_when(Box::new(move || sl_form_open.get()), sl_table),
    );

    // -----------------------------------------------------------------------
    // Card 3: Tag Automation Rules
    // -----------------------------------------------------------------------
    let auto_head = crate::components::dom::el2("card-head", crate::components::dom::el2("", crate::components::dom::el2("flex wrap", crate::components::dom::div_s("card-title", "Tag Automation Rules"), d::span_dyn(
                                "badge mono",
                                Box::new(move || {
                                    rules_val.with(|raw| {
                                        split_rule_groups(raw).2.len().to_string()
                                    })
                                }),
                            )), crate::components::dom::div_s("card-sub", "Apply tags or categories to transfers that match your rules. Preview the changes before applying them.")), crate::components::dom::el2("ops-action-bar", d::hide_when(Box::new(move ||auto_form_open.get() || rules_val.with(|v|split_rule_groups(v).2.is_empty())), d::btn_busy_lbl(
                        "btn sm",
                        "Preview Tag Automation",
                        "Evaluating…",
                        Box::new(move || auto_running.get()),
                        Box::new(move || {
                            spawn_req_cb(
                                app,
                                "POST",
                                "/api/v1/guardian/automation/run".into(),
                                Some(json!({ "dry_run": true })),
                                Some(auto_running),
                                "Automation dry-run failed",
                                Box::new(move |v| {
                                    let _ = auto_dry_out.try_set(Some(v));
                                    app.toast("ok", "Tag automation preview complete");
                                }),
                            );
                        }),
                    )), super::btn_expanded_kids(
                        Box::new(|| "btn sm primary"),
                        Box::new(move || auto_form_open.get()),
                        Box::new(move || {
                            if auto_form_open.get_untracked() {
                                reset_auto_form();
                                auto_form_open.set(false);
                            } else {
                                reset_auto_form();
                                auto_form_open.set(true);
                            }
                        }),
                        vec![
                            d::dyn_v_boxed(Box::new(move || {
                                d::icon(
                                    if auto_form_open.get() {
                                        IconKind::Close
                                    } else {
                                        IconKind::Plus
                                    },
                                    14,
                                )
                            })),
                            d::span_dyn(
                                "",
                                Box::new(move || {
                                    if auto_form_open.get() {
                                        "Close Form"
                                    } else {
                                        "Add Tag Rule"
                                    }
                                    .into()
                                }),
                            ),
                        ],
                    )));

    let auto_dry_callout = d::dyn_v_boxed(Box::new(move || {
        let Some(rep) = auto_dry_out.get() else {
            return d::empty();
        };
        let evaluated = i_field(&rep, &["evaluated", "transfers_evaluated"]).max(0);
        let added = i_field(&rep, &["tags_added"]).max(0);
        let removed = i_field(&rep, &["tags_removed"]).max(0);
        let cats = i_field(&rep, &["categories_updated"]).max(0);
        let diffs = arr_field(&rep, &["diffs", "changes", "updates"]).to_vec();
        let diff_count = diffs.len();

        let head_row = crate::components::dom::el2(
            "row",
            d::el(
                "flex wrap g-6",
                vec![
                    crate::components::dom::strong_s("Tag Automation Preview (read-only):"),
                    d::span_t("badge mono", crate::api::fmt_pre("Evaluated: ", &evaluated)),
                    d::span_t("badge mono", crate::api::fmt_pre("Tags added: ", &added)),
                    d::span_t(
                        "badge mono",
                        crate::api::fmt_pre("Tags removed: ", &removed),
                    ),
                    d::span_t("badge mono", crate::api::fmt_pre("Categories: ", &cats)),
                    d::span_t(
                        "badge accent mono",
                        crate::api::fmt_pre("Planned updates: ", &diff_count),
                    ),
                ],
            ),
            d::btn_icon("btn xs ghost", IconKind::Close, 13, "Dismiss", move || {
                auto_dry_out.set(None);
            }),
        );

        let diff_table = if diffs.is_empty() {
            crate::components::dom::div_s("field-hint", "No tag or category changes would be made.")
        } else {
            let rows: Vec<AnyView> = diffs
                .into_iter()
                .take(30)
                .map(|df| {
                    let rel = s_field(&df, &["name", "info_hash"]).to_string();
                    let add_t = join_str_arr(&df, "add_tags");
                    let rem_t = join_str_arr(&df, "remove_tags");
                    let cat_after = s_field(&df, &["category_after"]).to_string();
                    d::tr_cells(vec![
                        d::td_v("", d::sensitive(rel)),
                        d::td_t(
                            "mono sensitive-text",
                            if add_t.is_empty() {
                                "—".into()
                            } else {
                                add_t
                            },
                        ),
                        d::td_t(
                            "mono sensitive-text",
                            if rem_t.is_empty() {
                                "—".into()
                            } else {
                                rem_t
                            },
                        ),
                        d::td_t(
                            "mono sensitive-text",
                            if cat_after.is_empty() {
                                "—".into()
                            } else {
                                cat_after
                            },
                        ),
                    ])
                })
                .collect();
            d::table_wrap(
                &["Release", "Add Tags", "Remove Tags", "Category"],
                "scroll-sm",
                rows,
            )
        };

        crate::components::dom::el1(
            "ops-callout info",
            crate::components::dom::el2("stack f-100p mw-0 g-8", head_row, diff_table),
        )
    }));

    let auto_form = d::show_if(
        move || auto_form_open.get(),
        move || {
            let is_edit = auto_editing_id.get().is_some();
            let name_field = if is_edit {
                super::rule::locked_rule_field(
                    "Rule Name",
                    au_name,
                    "Locked because tag automation rules are keyed by name.",
                )
            } else {
                d::field_input_ty("Rule Name *", "text", "e.g. tag_nohardlinks", au_name)
            };
            d::el(
                "guard-rule-editor stack",
                vec![
                    d::strong_cls(
                        "fs-sm",
                        if is_edit {
                            "Edit Tag Automation Rule"
                        } else {
                            "Add Tag Automation Rule"
                        }
                        .into(),
                    ),
                    crate::components::dom::el3(
                        "three-col",
                        name_field,
                        d::field_select(
                            "Rule Type",
                            au_kind,
                            &[
                                ("no_hardlinks", "No shared file links"),
                                ("tracker_tag", "Match a tracker"),
                                ("category_map", "Match a category"),
                                ("issue_tag", "Transfers with an issue"),
                                ("paused_tag", "Paused transfers"),
                                ("stalled_tag", "Stalled transfers"),
                                ("cross_seed_tag", "Cross-seeded transfers"),
                                ("superseded_pack", "Replaced packs"),
                            ],
                        ),
                        d::num_field("Priority (lower runs first)", "0", "1", "10", au_priority),
                    ),
                    crate::components::dom::el2(
                        "two-col",
                        d::field_input_ty(
                            "Include Categories (comma-separated)",
                            "text",
                            "e.g. tv-sonarr",
                            au_inc_cats,
                        ),
                        d::field_input_ty(
                            "Exclude Categories (comma-separated)",
                            "text",
                            "e.g. keep",
                            au_exc_cats,
                        ),
                    ),
                    crate::components::dom::el2(
                        "two-col",
                        d::field_input_ty(
                            "Exclude Tags (comma-separated)",
                            "text",
                            "e.g. cross-seed, keep",
                            au_exc_tags,
                        ),
                        d::field_input_ty(
                            "Tracker Pattern (optional)",
                            "text",
                            "e.g. landof.tv",
                            au_tracker_pat,
                        ),
                    ),
                    crate::components::dom::el2(
                        "two-col",
                        d::field_input_ty("Add Tag (optional)", "text", "e.g. noHL", au_add_tag),
                        d::field_input_ty(
                            "Set Category (optional)",
                            "text",
                            "e.g. archive",
                            au_set_cat,
                        ),
                    ),
                    crate::components::dom::el2(
                        "flex wrap g-14",
                        d::checkbox_row(
                            "check-row",
                            "Remove Tag When Unmatched",
                            au_remove_unmatched,
                        ),
                        d::checkbox_row("check-row", "Enabled", au_enabled),
                    ),
                    crate::components::dom::el2(
                        "guard-editor-foot",
                        crate::components::dom::el0(""),
                        crate::components::dom::el2(
                            "ops-action-bar",
                            d::btn_busy_lbl(
                                "btn primary",
                                if is_edit {
                                    "Save Tag Rule"
                                } else {
                                    "Create Tag Rule"
                                },
                                "Saving…",
                                Box::new(move || auto_busy.get()),
                                Box::new(move || {
                                    let name = au_name.get_untracked().trim().to_string();
                                    if name.is_empty() {
                                        app.toast("warn", "Enter a tag automation rule name");
                                        return;
                                    }
                                    let prio = match super::parse_req_i64(
                                        &au_priority.get_untracked(),
                                        "Priority",
                                        Some(0),
                                        Some(10_000),
                                    ) {
                                        Ok(v) => v as i32,
                                        Err(msg) => {
                                            app.toast("warn", msg);
                                            return;
                                        }
                                    };
                                    let opt_str = |sig: RwSignal<String>| {
                                        let s = sig.get_untracked().trim().to_string();
                                        if s.is_empty() {
                                            Value::Null
                                        } else {
                                            json!(s)
                                        }
                                    };
                                    let mut body = {
                                        let b = auto_base.get_untracked();
                                        if b.is_object() {
                                            b
                                        } else {
                                            json!({})
                                        }
                                    };
                                    if let Some(obj) = body.as_object_mut() {
                                        obj.insert(
                                            "id".into(),
                                            json!(auto_editing_id
                                                .get_untracked()
                                                .unwrap_or_default()),
                                        );
                                        obj.insert("name".into(), json!(name));
                                        obj.insert(
                                            "rule_kind".into(),
                                            json!(au_kind.get_untracked()),
                                        );
                                        obj.insert(
                                            "enabled".into(),
                                            json!(au_enabled.get_untracked()),
                                        );
                                        obj.insert("priority".into(), json!(prio));
                                        obj.insert(
                                                    "matcher".into(),
                                                    json!({
                                                        "categories": split_csv(&au_inc_cats.get_untracked()),
                                                        "exclude_categories": split_csv(&au_exc_cats.get_untracked()),
                                                        "exclude_tags": split_csv(&au_exc_tags.get_untracked()),
                                                        "tracker_pattern": opt_str(au_tracker_pat),
                                                    }),
                                                );
                                        obj.insert(
                                                    "action".into(),
                                                    json!({
                                                        "add_tag": opt_str(au_add_tag),
                                                        "set_category": opt_str(au_set_cat),
                                                        "remove_tag_when_unmatched": au_remove_unmatched.get_untracked(),
                                                    }),
                                                );
                                        obj.remove("updated_at");
                                    }
                                    spawn_req_cb(
                                        app,
                                        "POST",
                                        "/api/v1/guardian/rules/automation".into(),
                                        Some(body),
                                        Some(auto_busy),
                                        "Failed to save tag rule",
                                        Box::new(move |_| {
                                            reset_auto_form();
                                            let _ = auto_form_open.try_set(false);
                                            app.toast("ok", "Tag automation rule saved");
                                            app.trigger_refresh();
                                        }),
                                    );
                                }),
                            ),
                            d::btn(
                                "btn ghost",
                                "Cancel",
                                Box::new(move || {
                                    reset_auto_form();
                                    auto_form_open.set(false);
                                }),
                            ),
                        ),
                    ),
                ],
            )
        },
    );

    let auto_table = d::dyn_v(move || {
        let auto_rules = rules_val.with(|raw| split_rule_groups(raw).2);
        if auto_rules.is_empty() {
            return d::empty();
        }
        let rows: Vec<AnyView> = auto_rules
            .into_iter()
            .map(|r| {
                let id = {
                    let s = s_field(&r, &["id"]).to_string();
                    if s.is_empty() {
                        s_field(&r, &["name"]).to_string()
                    } else {
                        s
                    }
                };
                let name = s_field(&r, &["name"]).to_string();
                let kind = humanize_token(s_field(&r, &["rule_kind", "kind"]));
                let add_tag = r
                    .get("action")
                    .map(|a| s_field(a, &["add_tag"]))
                    .unwrap_or("");
                let set_cat = r
                    .get("action")
                    .map(|a| s_field(a, &["set_category"]))
                    .unwrap_or("");
                let act_desc = match (add_tag.is_empty(), set_cat.is_empty()) {
                    (false, false) => {
                        crate::api::sbuf!("Tag '", add_tag, "' · Category '", set_cat, "'")
                    }
                    (false, true) => crate::api::fmt_wrap("Add tag '", &add_tag, "'"),
                    (true, false) => crate::api::fmt_wrap("Set category '", &set_cat, "'"),
                    (true, true) => "Match only".into(),
                };
                let enabled = b_field(&r, &["enabled"]);
                let r_edit = r.clone();
                let r_toggle = r.clone();
                let id_del = id;
                let name_del = name.clone();

                d::tr_cells(vec![
                    d::td_v("", d::strong_cls("sensitive-text", name)),
                    d::td_v("", d::span_t("badge", kind)),
                    d::td_t("field-hint sensitive-text", act_desc),
                    d::td_v(
                        "",
                        d::status_badge(
                            if enabled { "ok" } else { "info" },
                            if enabled {
                                "Enabled".into()
                            } else {
                                "Paused".into()
                            },
                        ),
                    ),
                    d::td_v(
                        "",
                        crate::components::dom::el3("flex wrap g-4", d::btn(
                                    "btn xs",
                                    "Edit",
                                    Box::new(move || load_auto_edit(&r_edit)),
                                ), d::btn(
                                    "btn xs",
                                    if enabled { "Pause" } else { "Enable" },
                                    Box::new(move || {
                                        let mut updated = r_toggle.clone();
                                        if let Some(obj) = updated.as_object_mut() {
                                            obj.insert("enabled".into(), json!(!enabled));
                                            obj.remove("updated_at");
                                        }
                                        spawn_req_cb(
                                            app,
                                            "POST",
                                            "/api/v1/guardian/rules/automation".into(),
                                            Some(updated),
                                            None,
                                            "Failed to update tag rule",
                                            Box::new(move |_| {
                                                app.toast(
                                                    "ok",
                                                    if enabled {
                                                        "Tag rule paused"
                                                    } else {
                                                        "Tag rule enabled"
                                                    },
                                                );
                                                app.trigger_refresh();
                                            }),
                                        );
                                    }),
                                ), d::btn(
                                    "btn xs danger",
                                    "Delete",
                                    Box::new(move || {
                                        app.confirm_delete(
                                            "Delete Tag Automation Rule?",
                                            name_del.clone(),
                                            "Deletes this tag automation rule. Existing tags and categories on transfers are kept.".into(),
                                            "Delete Rule",
                                            crate::api::fmt_pre(
                                                "/api/v1/guardian/rules/automation/",
                                                &url_encode(&id_del),
                                            ),
                                            "Automation rule deleted",
                                        );
                                    }),
                                )),
                    ),
                ])
            })
            .collect();
        d::table_wrap(
            &["Name", "Rule Type", "Action", "Status", "Actions"],
            "guard-simple-table",
            rows,
        )
    });

    let auto_card = crate::components::dom::el4(
        "card",
        auto_head,
        d::hide_when(Box::new(move || auto_form_open.get()), auto_dry_callout),
        auto_form,
        d::hide_when(Box::new(move || auto_form_open.get()), auto_table),
    );

    let raw_disclosure = d::dyn_v(move || d::raw_json(rules_val.get(), "Inspect raw rules JSON"));

    // Keep one editor in view. Do not reset its draft when background rule
    // or audit data refreshes.
    let tracker_edit = move || add_tracker_open.get() || editing_tracker_id.with(Option::is_some);
    d::el4(
        "stack",
        d::hide_when(
            Box::new(move || sl_form_open.get() || auto_form_open.get()),
            tracker_card,
        ),
        d::hide_when(
            Box::new(move || tracker_edit() || auto_form_open.get()),
            share_card,
        ),
        d::hide_when(
            Box::new(move || tracker_edit() || sl_form_open.get()),
            auto_card,
        ),
        d::hide_when(
            Box::new(move || tracker_edit() || sl_form_open.get() || auto_form_open.get()),
            raw_disclosure,
        ),
    )
}

fn is_monarr_internal_orphan_path(path: &str) -> bool {
    path.contains(".monarr-recovery-") || path.contains(".reseed-protected-")
}

struct OrphanPathSpec {
    ep: &'static str,
    lbl: &'static str,
    busy_lbl: &'static str,
    ok_msg: &'static str,
    err_pre: &'static str,
}

#[inline(never)]
fn orphan_path_btn(
    app: AppState,
    busy_path: RwSignal<Option<String>>,
    selected_orphans: Option<RwSignal<BTreeSet<String>>>,
    oid: String,
    path: String,
    spec: OrphanPathSpec,
) -> AnyView {
    let p_cmp = path.clone();
    d::btn_busy_lbl(
        "btn xs",
        spec.lbl,
        spec.busy_lbl,
        Box::new(move || busy_path.get().as_deref() == Some(p_cmp.as_str())),
        Box::new(move || {
            let p = path.clone();
            let id_rm = oid.clone();
            busy_path.set(Some(p.clone()));
            spawn_req_res(
                "POST",
                spec.ep.into(),
                Some(json!({ "path": p })),
                Box::new(move |res| {
                    let _ = busy_path.try_set(None);
                    match res {
                        Ok(_) => {
                            if let Some(sel) = selected_orphans {
                                let _ = sel.try_update(|s| {
                                    s.remove(&id_rm);
                                });
                            }
                            app.toast("ok", spec.ok_msg);
                            app.trigger_refresh();
                        }
                        Err(e) => app.toast("danger", crate::api::fmt_pre(spec.err_pre, &e)),
                    }
                }),
            );
        }),
    )
}

#[inline(never)]
fn orphans_tab(
    app: AppState,
    audit: RwSignal<Value>,
    orphans_val: RwSignal<Value>,
    orphan_scanning: RwSignal<bool>,
    orphan_scan_report: RwSignal<Option<Value>>,
    orphan_dry_purge_out: RwSignal<Option<Value>>,
) -> AnyView {
    let restoring_id = crate::components::dom::sig_opt_str();
    let selected_orphans = crate::components::dom::sig_set_str();
    let busy_path = crate::components::dom::sig_opt_str();
    let purging_dry = d::sig_bool(false);
    let show_history = d::sig_bool(false);

    let reclaim_badge = d::dyn_v(move || {
        let ov = orphans_val.get();
        let total_bytes: u64 = arr_field(&ov, &["items", "orphans"])
            .iter()
            .filter(|o| {
                let st = s_field(o, &["state"]).to_ascii_lowercase();
                st == "detected" || st == "staged" || st.is_empty()
            })
            .map(|o| i_field(o, &["size_bytes", "size"]).max(0) as u64)
            .sum();
        if total_bytes == 0 {
            d::empty()
        } else {
            d::span_t(
                "badge mono",
                crate::api::fmt_pre("Reclaimable: ", &fmt_bytes(total_bytes)),
            )
        }
    });

    let head = crate::components::dom::el2(
        "card-head",
        crate::components::dom::el2(
            "",
            crate::components::dom::el2(
                "flex wrap",
                crate::components::dom::div_s("card-title", "Unlinked files and recycle bin"),
                reclaim_badge,
            ),
            crate::components::dom::div_s(
                "card-sub",
                "Scan download folders for files missing from your library and transfers. Review the results before moving anything to the recycle bin.",
            ),
        ),
        crate::components::dom::el2(
            "ops-action-bar",
            d::btn_busy_lbl(
                "btn sm primary",
                "Scan for unlinked files",
                "Scanning...",
                Box::new(move || orphan_scanning.get()),
                Box::new(move || {
                    spawn_req_cb(
                        app,
                        "POST",
                        "/api/v1/guardian/orphans/scan".to_string(),
                        Some(json!({})),
                        Some(orphan_scanning),
                        "Orphan scan failed",
                        Box::new(move |v| {
                            let aborted = b_field(&v, &["aborted"]);
                            let found = i_field(&v, &["total_candidates", "found"]).max(0);
                            let _ = orphan_scan_report.try_set(Some(v));
                            if aborted {
                                app.toast(
                                    "warn",
                                    "Orphan scan aborted safely (fail-closed guard)",
                                );
                            } else {
                                app.toast(
                                    "ok",
                                    crate::api::fmt_wrap(
                                        "Orphan scan complete: ",
                                        &(found),
                                        " candidate(s)",
                                    ),
                                );
                            }
                            app.trigger_refresh();
                        }),
                    );
                }),
            ),
            d::hide_when(Box::new(move || orphans_val.with(|v| !arr_field(v, &["items", "orphans"]).iter().any(|item| s_field(item, &["state"]).eq_ignore_ascii_case("staged")))), d::btn_busy_lbl(
                "btn sm",
                "Check Expired Files",
                "Checking...",
                Box::new(move || purging_dry.get()),
                Box::new(move || {
                    spawn_req_cb(
                        app,
                        "POST",
                        "/api/v1/guardian/orphans/purge".to_string(),
                        Some(json!({ "dry_run": true })),
                        Some(purging_dry),
                        "Could not check expired files",
                        Box::new(move |v| {
                            let _ = orphan_dry_purge_out.try_set(Some(v));
                        }),
                    );
                }),
            )),
        ),
    );

    let lock_banner = d::dyn_v_boxed(Box::new(move || {
        let raw = orphans_val.get();
        let reason = s_field(&raw, &["manual_lock_reason"]);
        if reason.is_empty() {
            return d::empty();
        }
        d::el_role(
            "banner warn",
            "status",
            String::new(),
            false,
            vec![d::span_t(
                "",
                crate::api::fmt_pre("Staging and permanent deletion locked by: ", reason),
            )],
        )
    }));

    // Scan Report Callout
    let scan_callout = d::dyn_v_boxed(Box::new(move || {
        let Some(rep) = orphan_scan_report.get() else {
            return d::empty();
        };
        let aborted = b_field(&rep, &["aborted"]);
        let reason = s_field(&rep, &["abort_reason"]).to_string();
        let total = i_field(&rep, &["total_candidates", "found"]).max(0);
        let empty_dirs = arr_field(&rep, &["empty_dirs"]).len();
        let cls = if aborted {
            "ops-callout warn"
        } else {
            "ops-callout info"
        };
        let detail = if aborted {
            d::span_t(
                "",
                if reason.is_empty() {
                    "Backend hydration incomplete; scan aborted to protect active transfers."
                        .to_string()
                } else {
                    reason
                },
            )
        } else {
            d::span_kids(
                "flex wrap",
                vec![
                    d::span_t("badge mono", crate::api::fmt_pre("Candidates: ", &(total))),
                    d::span_t(
                        "badge mono",
                        crate::api::fmt_pre("Empty dirs: ", &(empty_dirs)),
                    ),
                ],
            )
        };
        crate::components::dom::el2(
            cls,
            crate::components::dom::el2(
                "flex wrap",
                d::strong_t(
                    if aborted {
                        "Orphan Scan Fail-Closed Guard:"
                    } else {
                        "Latest Orphan Scan:"
                    }
                    .to_string(),
                ),
                detail,
            ),
            d::btn_icon("btn xs ghost", IconKind::Close, 13, "Dismiss", move || {
                orphan_scan_report.set(None);
            }),
        )
    }));

    // Dry-Run Purge Callout
    let dry_purge_callout = d::dyn_v_boxed(Box::new(move || {
        let Some(rep) = orphan_dry_purge_out.get() else {
            return d::empty();
        };
        let ready = arr_field(&rep, &["files"]).len();
        let skipped = arr_field(&rep, &["skipped"]).len();
        let bytes = i_field(&rep, &["total_bytes"]).max(0) as u64;
        crate::components::dom::el2(
            "ops-callout info",
            d::span_t(
                "f-260",
                crate::api::sbuf!(
                    "Preview: ",
                    ready,
                    " staged file(s) (",
                    fmt_bytes(bytes),
                    ") eligible · ",
                    skipped,
                    " skipped."
                ),
            ),
            d::btn_icon("btn xs ghost", IconKind::Close, 13, "Dismiss", move || {
                orphan_dry_purge_out.set(None);
            }),
        )
    }));

    let body = d::dyn_v_boxed(Box::new(move || {
        let raw = orphans_val.get();
        let items = arr_field(&raw, &["items", "orphans"]).to_vec();
        let ignored_paths: Vec<String> = arr_field(&raw, &["ignored_paths"])
            .iter()
            .filter_map(Value::as_str)
            .map(ToString::to_string)
            .collect();
        let audit_snap = audit.get();
        let audit_orphan_paths = arr_field(&audit_snap, &["orphan_files"]).to_vec();

        let mut detected = Vec::new();
        let mut staged = Vec::new();
        let mut past = Vec::new();
        for it in items {
            match s_field(&it, &["state"]).to_ascii_lowercase().as_str() {
                "staged" => staged.push(it),
                "restored" | "purged" => past.push(it),
                _ => detected.push(it),
            }
        }

        // Detected Orphans Table with checkboxes + batch stage + Ignore
        let det_len = detected.len();
        let det_ids: Vec<String> = detected
            .iter()
            .map(|o| s_field(o, &["id"]).to_string())
            .filter(|id| !id.is_empty())
            .collect();
        let det_ids_set: BTreeSet<String> = det_ids.iter().cloned().collect();
        let det_ids_chk = det_ids.clone();
        let det_ids_tgl = det_ids.clone();
        let det_ids_stage = det_ids_set.clone();

        let stage_sel_btn = d::btn_dyn(
            || "btn sm primary",
            move || selected_orphans.with(|s| s.iter().all(|id| !det_ids_set.contains(id))),
            move || {
                let n = selected_orphans
                    .with(|s| s.iter().filter(|id| det_ids_stage.contains(*id)).count());
                crate::api::fmt_wrap("Move to recycle bin (", &n, ")")
            },
            move || {
                let ids: Vec<String> = selected_orphans
                    .get_untracked()
                    .into_iter()
                    .filter(|id| det_ids.contains(id))
                    .collect();
                if ids.is_empty() {
                    return;
                }
                let n = ids.len();
                app.danger_confirm.set(Some(DangerConfirmReq {
                    title: crate::api::fmt_wrap("Move ", &n, " orphan file(s) to .RecycleBin?"),
                    subtitle: crate::api::fmt_suf(&n, " selected file(s)"),
                    blast_summary: "Guardian will verify each selected file before moving it. You can restore staged files from .RecycleBin.".into(),
                    confirm_label: "Move to recycle bin".into(),
                    ack_label: None,
                    endpoint: "/api/v1/guardian/orphans/stage".into(),
                    method: "POST".into(),
                    payload: json!({ "ids": ids, "dry_run": false }),
                    on_done_msg: "Selected files staged in .RecycleBin".into(),
                }));
            },
        );

        let detected_body = if detected.is_empty() {
            if !audit_orphan_paths.is_empty() {
                crate::components::dom::el1(
                    "ops-callout info",
                    d::span_t(
                        "",
                        crate::api::fmt_wrap(
                            "Audit noted ",
                            &(audit_orphan_paths.len()),
                            " unlinked file(s) in download roots. Scan for unlinked files to check which ones you can move.",
                        ),
                    ),
                )
            } else {
                d::empty_state(
                    "No detected orphan files",
                    "A scan will check your download folders. It leaves the files in place.",
                )
            }
        } else {
            let select_all_chk = d::checkbox_aria(
                "Select all detected orphans".to_string(),
                Box::new(move || {
                    !det_ids_chk.is_empty()
                        && selected_orphans.with(|s| det_ids_chk.iter().all(|id| s.contains(id)))
                }),
                Box::new(move |on| {
                    let list = det_ids_tgl.clone();
                    selected_orphans.update(|s| {
                        for id in list {
                            if on {
                                s.insert(id);
                            } else {
                                s.remove(&id);
                            }
                        }
                    });
                }),
            );
            let rows: Vec<AnyView> = detected
                .into_iter()
                .map(|o| {
                    let id = s_field(&o, &["id"]).to_string();
                    let id_chk = id.clone();
                    let id_set = id.clone();
                    let id_ign = id.clone();
                    let id_stage = id.clone();
                    let path = s_field(&o, &["original_path", "path"]).to_string();
                    let path_ign = path.clone();
                    let internal = is_monarr_internal_orphan_path(&path);
                    let sz = fmt_bytes(i_field(&o, &["size_bytes", "size"]).max(0) as u64);
                    let nlink = i_field(&o, &["nlink_at_scan", "nlink"]).max(1);
                    let seen = s_field(&o, &["first_seen_at", "modified_at", "updated_at"]);
                    let row_chk = d::checkbox_aria(
                        crate::api::fmt_pre("Select ", &path),
                        Box::new(move || selected_orphans.with(|s| s.contains(&id_chk))),
                        Box::new(move |on| {
                            selected_orphans.update(|s| {
                                if on {
                                    s.insert(id_set.clone());
                                } else {
                                    s.remove(&id_set);
                                }
                            });
                        }),
                    );
                    let path_cell = if internal {
                        d::el2(
                            "flex wrap g-4",
                            d::span_kids("mono", vec![d::sensitive(path)]),
                            d::status_badge("info", "Monarr internal".into()),
                        )
                    } else {
                        d::span_kids("mono", vec![d::sensitive(path)])
                    };
                    d::tr_cells(vec![
                        d::td_v("guard-pick", row_chk),
                        d::td_v("", path_cell),
                        d::td_t("mono", sz),
                        d::td_t(
                            "mono",
                            crate::api::sbuf!(
                                nlink,
                                " (",
                                if nlink > 1 { "shared" } else { "unshared" },
                                ")"
                            ),
                        ),
                        d::td_v("", time_cell(seen)),
                        d::td_v(
                            "",
                            d::el2(
                                "flex wrap g-4",
                                d::btn(
                                    "btn xs warning",
                                    "Review staging",
                                    Box::new(move || {
                                        app.danger_confirm.set(Some(DangerConfirmReq {
                                            title: "Move this file to .RecycleBin?".into(),
                                            subtitle: crate::api::fmt_pre("Orphan ID ", &id_stage),
                                            blast_summary: "Guardian will check this file again before moving it. You can restore it from .RecycleBin.".into(),
                                            confirm_label: "Stage file".into(),
                                            ack_label: None,
                                            endpoint: "/api/v1/guardian/orphans/stage".into(),
                                            method: "POST".into(),
                                            payload: json!({ "ids": [id_stage.clone()], "dry_run": false }),
                                            on_done_msg: "File staged in .RecycleBin".into(),
                                        }));
                                    }),
                                ),
                                orphan_path_btn(
                                    app,
                                    busy_path,
                                    Some(selected_orphans),
                                    id_ign,
                                    path_ign,
                                    OrphanPathSpec {
                                        ep: "/api/v1/guardian/orphans/ignore",
                                        lbl: "Ignore",
                                        busy_lbl: "Ignoring...",
                                        ok_msg: "Orphan path ignored",
                                        err_pre: "Ignore failed: ",
                                    },
                                ),
                            ),
                        ),
                    ])
                })
                .collect();
            d::table_custom(
                vec![
                    d::th_cell("guard-pick", "", select_all_chk),
                    d::th_cell("", "", d::text("Original Path")),
                    d::th_cell("", "", d::text("Size")),
                    d::th_cell("", "", d::text("Disk Links")),
                    d::th_cell("", "", d::text("First Seen")),
                    d::th_cell("", "", d::text("Action")),
                ],
                "scroll-md",
                rows,
            )
        };

        let detected_box = crate::components::dom::el2(
            "subbox stack",
            crate::components::dom::el2(
                "row",
                d::el2(
                    "stack g-2 mw-0 f-1",
                    d::strong_cls(
                        "fs-sm",
                        crate::api::fmt_wrap("Unlinked files (", &(det_len), ")"),
                    ),
                    crate::components::dom::span_s(
                        "field-hint",
                        "Files on disk unreferenced by transfers, library, or cross-seeds",
                    ),
                ),
                stage_sel_btn,
            ),
            detected_body,
        );

        // Collapsible Ignored paths drawer
        let ign_len = ignored_paths.len();
        let ignored_body = if ignored_paths.is_empty() {
            d::span_t("field-hint", "No ignored paths.".into())
        } else {
            let rows: Vec<AnyView> = ignored_paths
                .into_iter()
                .map(|p| {
                    let p_un = p.clone();
                    d::tr_cells(vec![
                        d::td_v("mono", d::sensitive(p)),
                        d::td_v(
                            "",
                            orphan_path_btn(
                                app,
                                busy_path,
                                None,
                                String::new(),
                                p_un,
                                OrphanPathSpec {
                                    ep: "/api/v1/guardian/orphans/unignore",
                                    lbl: "Unignore",
                                    busy_lbl: "Removing...",
                                    ok_msg: "Path removed from ignore list",
                                    err_pre: "Unignore failed: ",
                                },
                            ),
                        ),
                    ])
                })
                .collect();
            d::table_wrap(&["Ignored Path", "Action"], "scroll-sm", rows)
        };
        let ignored_drawer = d::details_box(
            "work-disclosure",
            "",
            d::text_s(crate::api::fmt_wrap("Ignored paths (", &ign_len, ")")),
            vec![ignored_body],
        );

        // Staged .RecycleBin Table with per-row Delete Permanently + Empty .RecycleBin (N)
        let stg_len = staged.len();
        let empty_bin_btn = d::btn_dyn(
            || "btn sm danger",
            move || stg_len == 0,
            move || crate::api::fmt_wrap("Empty .RecycleBin (", &stg_len, ")"),
            move || {
                if stg_len == 0 {
                    return;
                }
                app.danger_confirm.set(Some(DangerConfirmReq {
                    title: crate::api::fmt_wrap("Empty .RecycleBin (", &stg_len, " file(s))?"),
                    subtitle: "Permanent deletion of all staged orphan copies".into(),
                    blast_summary: "Each staged file and its receipt will be re-verified and permanently deleted. This cannot be undone.".into(),
                    confirm_label: "Delete all permanently".into(),
                    ack_label: Some("I understand this permanently deletes all staged .RecycleBin files and cannot be undone.".into()),
                    endpoint: "/api/v1/guardian/orphans/purge".into(),
                    method: "POST".into(),
                    payload: json!({ "dry_run": false }),
                    on_done_msg: ".RecycleBin emptied".into(),
                }));
            },
        );

        let staged_body = if staged.is_empty() {
            d::empty_state(
                "No files staged in .RecycleBin",
                "Staged files remain available until restored or permanently deleted.",
            )
        } else {
            let rows: Vec<AnyView> = staged
                .into_iter()
                .map(|o| {
                    let id = s_field(&o, &["id"]).to_string();
                    let id_act = id.clone();
                    let id_cmp = id.clone();
                    let id_del = id;
                    let orig = s_field(&o, &["original_path"]).to_string();
                    let stg = s_field(&o, &["staged_path"]).to_string();
                    let sz = fmt_bytes(i_field(&o, &["size_bytes", "size"]).max(0) as u64);
                    let staged_at = s_field(&o, &["staged_at"]);
                    let purge_after = s_field(&o, &["purge_after"]);
                    d::tr_cells(vec![
                        d::td_v("mono", d::sensitive(orig)),
                        d::td_v(
                            "mono",
                            d::sensitive(if stg.is_empty() {
                                "—".to_string()
                            } else {
                                stg
                            }),
                        ),
                        d::td_t("mono", sz),
                        d::td_v("", time_cell(staged_at)),
                        d::td_v("", time_cell(purge_after)),
                        d::td_v(
                            "",
                            d::el2(
                                "flex wrap g-4",
                                d::btn_busy_lbl(
                                    "btn xs primary",
                                    "Restore",
                                    "Restoring...",
                                    Box::new(move || {
                                        restoring_id.get().as_deref() == Some(id_cmp.as_str())
                                    }),
                                    Box::new(move || {
                                        let oid = id_act.clone();
                                        restoring_id.set(Some(oid.clone()));
                                        spawn_req_res(
                                            "POST",
                                            crate::api::fmt_wrap(
                                                "/api/v1/guardian/orphans/",
                                                &(url_encode(&oid)),
                                                "/restore",
                                            ),
                                            Some(json!({})),
                                            Box::new(move |res| {
                                                let _ = restoring_id.try_set(None);
                                                match res {
                                                    Ok(_) => {
                                                        app.toast(
                                                            "ok",
                                                            "Orphan restored to original path",
                                                        );
                                                        app.trigger_refresh();
                                                    }
                                                    Err(e) => app.toast(
                                                        "danger",
                                                        crate::api::fmt_pre("Restore failed: ", &(e)),
                                                    ),
                                                }
                                            }),
                                        );
                                    }),
                                ),
                                d::btn(
                                    "btn xs danger",
                                    "Delete Permanently",
                                    Box::new(move || {
                                        app.danger_confirm.set(Some(DangerConfirmReq {
                                            title: "Delete staged file permanently?".into(),
                                            subtitle: crate::api::fmt_pre("Orphan ID ", &id_del),
                                            blast_summary: "Guardian will verify the staged file inside .RecycleBin before unlinking it and its receipt. This cannot be undone.".into(),
                                            confirm_label: "Delete permanently".into(),
                                            ack_label: Some("I understand this permanently deletes this staged file and cannot be undone.".into()),
                                            endpoint: "/api/v1/guardian/orphans/purge".into(),
                                            method: "POST".into(),
                                            payload: json!({ "ids": [id_del.clone()], "dry_run": false }),
                                            on_done_msg: "Staged file deleted permanently".into(),
                                        }));
                                    }),
                                ),
                            ),
                        ),
                    ])
                })
                .collect();
            d::table_wrap(
                &[
                    "Original Path",
                    "Staged Path",
                    "Size",
                    "Staged",
                    "Retention Ends",
                    "Action",
                ],
                "scroll-md",
                rows,
            )
        };

        let staged_box = crate::components::dom::el2(
            "subbox stack",
            crate::components::dom::el2(
                "row",
                d::el2(
                    "",
                    d::strong_cls(
                        "fs-sm",
                        crate::api::fmt_wrap(".RecycleBin Staged Files (", &(stg_len), ")"),
                    ),
                    crate::components::dom::span_s(
                        "field-hint",
                        "Files stay here until you restore them or permanently delete them. Background expiry purge is disabled.",
                    ),
                ),
                empty_bin_btn,
            ),
            staged_body,
        );

        let mut stack_kids = Vec::new();
        if det_len > 0 || !audit_orphan_paths.is_empty() {
            stack_kids.push(detected_box);
        }
        if ign_len > 0 {
            stack_kids.push(ignored_drawer);
        }
        if stg_len > 0 {
            stack_kids.push(staged_box);
        }
        if stack_kids.is_empty() && !raw.is_null() && orphan_scan_report.get().is_none() {
            stack_kids.push(d::p_s(
                "field-hint",
                "No files awaiting review. The recycle bin is empty.",
            ));
        }

        // Optional History of Restored/Purged Records
        if !past.is_empty() {
            let past_len = past.len();
            let past_sv = StoredValue::new(past);
            stack_kids.push(crate::components::dom::el2(
                "subbox stack",
                crate::components::dom::el2(
                    "row",
                    d::span_t(
                        "field-hint",
                        crate::api::fmt_suf(
                            &(past_len),
                            " completed orphan record(s) (restored / purged)",
                        ),
                    ),
                    d::btn_dyn(
                        || "btn xs",
                        || false,
                        move || {
                            if show_history.get() {
                                "Hide History"
                            } else {
                                "Show History"
                            }
                            .to_string()
                        },
                        move || show_history.update(|v| *v = !*v),
                    ),
                ),
                d::show_if_boxed(
                    Box::new(move || show_history.get()),
                    Box::new(move || {
                        let rows: Vec<AnyView> = past_sv
                            .get_value()
                            .into_iter()
                            .take(50)
                            .map(|o| {
                                let path = s_field(&o, &["original_path"]).to_string();
                                let (st_tone, st_icon, st_lbl) =
                                    humanize_orphan_state(s_field(&o, &["state"]));
                                let sz =
                                    fmt_bytes(i_field(&o, &["size_bytes", "size"]).max(0) as u64);
                                let upd = s_field(&o, &["updated_at"]).to_string();
                                d::tr_cells(vec![
                                    d::td_v("mono", d::sensitive(path)),
                                    d::td_v("", d::badge_icon(st_tone, st_lbl, st_icon)),
                                    d::td_t("mono", sz),
                                    d::td_v("", time_cell(&upd)),
                                ])
                            })
                            .collect();
                        d::table_wrap(
                            &["Original Path", "State", "Size", "Updated"],
                            "scroll-sm",
                            rows,
                        )
                    }),
                ),
            ));
        }

        stack_kids.push(d::raw_json(raw, "Inspect raw orphans JSON"));
        d::el("stack", stack_kids)
    }));

    crate::components::dom::el1(
        "stack",
        d::el(
            "card",
            vec![head, lock_banner, scan_callout, dry_purge_callout, body],
        ),
    )
}

fn btn_sync_intel_tab(
    app: AppState,
    btn_account: RwSignal<Value>,
    btn_sync_out: RwSignal<Value>,
    btn_intel_out: RwSignal<Value>,
    btn_xseed_hashes: RwSignal<String>,
    btn_xseed_out: RwSignal<Value>,
) -> AnyView {
    let syncing = d::sig_bool(false);
    let intel_loading = d::sig_bool(false);
    let xseed_scanning = d::sig_bool(false);
    let intel_feed_tab = d::sig_str("news"); // news | tv_news | blog | inbox

    let sync_card_head = crate::components::dom::el2(
        "card-head",
        crate::components::dom::el2(
            "",
            crate::components::dom::div_s("card-title", "BroadcastTheNet account"),
            crate::components::dom::div_s(
                "card-sub",
                "Check your seeding obligations and messages on BroadcastTheNet (BTN). Sync uses the tracker’s request allowance.",
            ),
        ),
        crate::components::dom::el2(
            "ops-action-bar",
            d::btn_busy_lbl(
                "btn sm primary",
                "Sync Account Now",
                "Syncing...",
                Box::new(move || syncing.get()),
                Box::new(move || {
                    spawn_req_cb(
                        app,
                        "POST",
                        "/api/v1/guardian/btn-sync".to_string(),
                        Some(json!({})),
                        Some(syncing),
                        "BTN sync failed",
                        Box::new(move |v| {
                            let _ = btn_sync_out.try_set(v);
                            spawn_req_cb(
                                app,
                                "GET",
                                "/api/v1/guardian/btn-account".to_string(),
                                None,
                                None,
                                "",
                                Box::new(move |acc| {
                                    let _ = btn_account.try_set(acc);
                                }),
                            );
                            app.toast("ok", "BTN account & H&R synced");
                        }),
                    );
                }),
            ),
            d::btn_busy_lbl(
                "btn sm",
                "Load BTN Intel",
                "Loading Intel...",
                Box::new(move || intel_loading.get()),
                Box::new(move || {
                    spawn_req_cb(
                        app,
                        "GET",
                        "/api/v1/guardian/btn-intel".to_string(),
                        None,
                        Some(intel_loading),
                        "BTN intel failed",
                        Box::new(move |v| {
                            // Each feed can fail alone, and the reply is still a success.
                            let failed = v["errors"].as_object().map_or(0, |e| e.len());
                            let _ = btn_intel_out.try_set(v);
                            if failed > 0 {
                                app.toast("warn", "Some BTN feeds could not be loaded");
                            } else {
                                app.toast("ok", "BTN intel loaded");
                            }
                        }),
                    );
                }),
            ),
        ),
    );

    let account_summary = d::dyn_v_boxed(Box::new(move || {
        let acc_resp = btn_account.get();
        let sync_rep = btn_sync_out.get();
        let configured = b_field(&acc_resp, &["configured"]);
        let horizon_ok = b_field(&acc_resp, &["horizon_btn_configured"]);
        let xseed_ok = b_field(&acc_resp, &["crossseed_btn_configured"]);
        let acc_obj = acc_resp.get("account").filter(|v| !v.is_null());

        let user_class = {
            let s = s_field(&sync_rep, &["user_class"]);
            if !s.is_empty() {
                s.to_string()
            } else {
                acc_obj
                    .map(|a| s_field(a, &["user_class"]).to_string())
                    .filter(|x| !x.is_empty())
                    .unwrap_or_else(|| "—".to_string())
            }
        };
        let hnr_count = if !sync_rep.is_null() && sync_rep.get("hnr_count").is_some() {
            i_field(&sync_rep, &["hnr_count"]).max(0)
        } else {
            acc_obj
                .map(|a| i_field(a, &["hnr_count"]).max(0))
                .unwrap_or(0)
        };
        let bonus_points = if !sync_rep.is_null() && sync_rep.get("bonus_points").is_some() {
            f_field(&sync_rep, &["bonus_points"])
        } else {
            acc_obj
                .map(|a| f_field(a, &["bonus_points"]))
                .unwrap_or(0.0)
        };
        let lumens = if !sync_rep.is_null() && sync_rep.get("lumens").is_some() {
            f_field(&sync_rep, &["lumens"])
        } else {
            acc_obj.map(|a| f_field(a, &["lumens"])).unwrap_or(0.0)
        };
        let snatches = {
            let c = i_field(&acc_resp, &["recent_snatches_count"]).max(0);
            if c > 0 || sync_rep.is_null() {
                c
            } else {
                i_field(&sync_rep, &["synced_snatches"]).max(0)
            }
        };
        let synced_at = {
            let s = s_field(&sync_rep, &["synced_at"]);
            if !s.is_empty() {
                s.to_string()
            } else {
                acc_obj
                    .map(|a| s_field(a, &["synced_at"]).to_string())
                    .unwrap_or_default()
            }
        };
        let alerts = arr_field(&sync_rep, &["active_alerts"]).to_vec();

        let mut badge_row = vec![
            d::badge_icon(
                if configured { "ok" } else { "warn" },
                if configured {
                    "BTN API Key Configured".to_string()
                } else {
                    "BTN API Key Not Set (btn.api_key)".to_string()
                },
                if configured {
                    IconKind::Check
                } else {
                    IconKind::Warn
                },
            ),
            d::status_badge(
                if horizon_ok { "ok" } else { "info" },
                if horizon_ok {
                    "Horizon RPC Ready".to_string()
                } else {
                    "Horizon RPC Offline".to_string()
                },
            ),
            d::status_badge(
                if xseed_ok { "ok" } else { "info" },
                if xseed_ok {
                    "Cross-Seed RPC Ready".to_string()
                } else {
                    "Cross-Seed RPC Offline".to_string()
                },
            ),
        ];
        if !synced_at.is_empty() {
            badge_row.push(d::span_t(
                "badge mono",
                crate::api::fmt_pre("Last synced: ", &(short_iso_time(&synced_at))),
            ));
        }

        let mut kids = vec![d::el("flex wrap g-6", badge_row)];

        if !acc_resp.is_null() && !configured {
            kids.push(crate::components::dom::el1("ops-callout info", crate::components::dom::span_s("", "Configure secret `btn.api_key` in Settings → Secrets Vault to enable quota-guarded BTN H&R monitoring and intel feeds.")));
        }

        if !alerts.is_empty() {
            let mut alert_kids = vec![d::strong_t(crate::api::fmt_wrap(
                "Active BTN Alerts (",
                &(alerts.len()),
                ")",
            ))];
            for msg in alerts
                .into_iter()
                .filter_map(|v| v.as_str().map(ToString::to_string))
            {
                alert_kids.push(d::div_t("sensitive-text", msg));
            }
            kids.push(d::el_role(
                "ops-callout danger",
                "alert",
                String::new(),
                false,
                vec![d::el("stack g-4", alert_kids)],
            ));
        }

        kids.push(crate::components::dom::el4(
            "kpi-grid sensitive-text",
            d::kpi_card("User Class", user_class, "broadcasthe.net".to_string()),
            d::kpi_tone(
                "Active H&Rs",
                hnr_count.to_string(),
                if hnr_count == 0 {
                    "Good standing".to_string()
                } else if hnr_count > 15 {
                    "CRITICAL: >15 disables account".to_string()
                } else {
                    "Halts BP earning until cleared".to_string()
                },
                if hnr_count > 15 {
                    "danger"
                } else if hnr_count > 0 {
                    "warn"
                } else {
                    "ok"
                },
            ),
            d::kpi_card(
                "Bonus Points",
                fmt_grouped_int(bonus_points.round() as i64),
                crate::api::fmt_suf(&(fmt_grouped_int(lumens.round() as i64)), " lumens"),
            ),
            d::kpi_card(
                "Recent Snatches",
                snatches.to_string(),
                "Tracked in Monarr DB".to_string(),
            ),
        ));

        d::el("stack", kids)
    }));

    // BTN Intel Feeds Panel
    let intel_panel = d::dyn_v_boxed(Box::new(move || {
        let intel = btn_intel_out.get();
        if intel.is_null() {
            return d::empty();
        }
        let news = arr_field(&intel, &["news"]).to_vec();
        let tv_news = arr_field(&intel, &["tv_news"]).to_vec();
        let blog = arr_field(&intel, &["blog"]).to_vec();
        let user_stats = arr_field(&intel, &["user_stats"]).to_vec();
        let inbox_obj = intel.get("inbox").cloned().unwrap_or(Value::Null);
        let unread = i_field(&inbox_obj, &["unread_count"]).max(0);
        let convs = arr_field(&inbox_obj, &["conversations"]).to_vec();
        let errors_map = intel
            .get("errors")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let fetched_at = s_field(&intel, &["fetched_at"]).to_string();

        let active_tab = intel_feed_tab.get();
        let posts = match active_tab.as_str() {
            "tv_news" => tv_news.clone(),
            "blog" => blog.clone(),
            _ => news.clone(),
        };

        let mut head_left = vec![crate::components::dom::strong_cls_s(
            "fs-sm",
            "BTN Site Intel",
        )];
        if !fetched_at.is_empty() {
            head_left.push(d::span_t(
                "field-hint mono",
                crate::api::fmt_pre("Fetched ", &(short_iso_time(&fetched_at))),
            ));
        }

        let seg_btns: Vec<AnyView> = [
            ("news", crate::api::fmt_wrap("News (", &(news.len()), ")")),
            (
                "tv_news",
                crate::api::fmt_wrap("TV News (", &(tv_news.len()), ")"),
            ),
            ("blog", crate::api::fmt_wrap("Blog (", &(blog.len()), ")")),
            (
                "inbox",
                crate::api::fmt_wrap("Inbox (", &(unread), " unread)"),
            ),
        ]
        .into_iter()
        .map(|(key, lbl)| {
            d::tab_btn_dyn(
                Box::new(move || intel_feed_tab.get() == key),
                Box::new(move || lbl.clone()),
                Box::new(move || intel_feed_tab.set(key.to_string())),
            )
        })
        .collect();

        let mut box_kids = vec![crate::components::dom::el2(
            "row",
            d::el("flex wrap", head_left),
            d::el_role(
                "segmented",
                "tablist",
                "BTN intel feeds".to_string(),
                false,
                seg_btns,
            ),
        )];

        if !errors_map.is_empty() {
            let mut err_kids = vec![crate::components::dom::strong_s("Feed Warnings")];
            for (ek, ev) in errors_map {
                err_kids.push(d::div_t(
                    "field-hint",
                    crate::api::sbuf!(humanize_token(&ek), ": ", ev.as_str().unwrap_or("")),
                ));
            }
            box_kids.push(crate::components::dom::el1(
                "ops-callout warn",
                d::el("stack g-4", err_kids),
            ));
        }

        let feed_body = if active_tab == "inbox" {
            if convs.is_empty() {
                crate::components::dom::div_s("field-hint", "No BTN inbox conversations returned.")
            } else {
                let rows: Vec<AnyView> = convs
                    .into_iter()
                    .map(|c| {
                        let subj = s_field(&c, &["subject"]).to_string();
                        let is_unread = b_field(&c, &["unread"]);
                        let is_sys = b_field(&c, &["is_system_notice"]);
                        let is_sticky = b_field(&c, &["sticky"]);
                        let dt = c
                            .get("date_unix")
                            .and_then(Value::as_i64)
                            .map(format_unix_ts)
                            .unwrap_or_else(|| "—".to_string());
                        let mut tags = Vec::new();
                        if is_unread {
                            tags.push(crate::components::dom::badge_s("warn", "Unread"));
                        }
                        if is_sys {
                            tags.push(crate::components::dom::span_s(
                                "badge info",
                                "System Notice",
                            ));
                        }
                        if is_sticky {
                            tags.push(crate::components::dom::span_s("badge", "Sticky"));
                        }
                        tags.push(d::span_t("field-hint mono", dt));
                        crate::components::dom::el1(
                            "ops-job-row",
                            crate::components::dom::el2(
                                "row",
                                d::strong_cls("sensitive-text", subj),
                                d::el("flex wrap", tags),
                            ),
                        )
                    })
                    .collect();
                d::el("ops-scroll-list", rows)
            }
        } else if posts.is_empty() {
            crate::components::dom::div_s("field-hint", "No posts returned for this feed.")
        } else {
            let rows: Vec<AnyView> = posts
                .into_iter()
                .map(|p| {
                    let title = s_field(&p, &["title"]).to_string();
                    let excerpt = s_field(&p, &["excerpt"]).to_string();
                    let author = s_field(&p, &["author"]).to_string();
                    let ts = p
                        .get("time_unix")
                        .and_then(Value::as_i64)
                        .map(format_unix_ts)
                        .unwrap_or_default();
                    let mut meta = Vec::new();
                    if !author.is_empty() {
                        meta.push(d::span_t("badge sensitive-text", author));
                    }
                    if !ts.is_empty() {
                        meta.push(d::span_t("field-hint mono", ts));
                    }
                    let mut row_kids = vec![crate::components::dom::el2(
                        "row",
                        d::strong_cls("sensitive-text", title),
                        d::el("flex wrap", meta),
                    )];
                    if !excerpt.is_empty() {
                        row_kids.push(d::div_t("field-hint sensitive-text", excerpt));
                    }
                    d::el("ops-job-row", row_kids)
                })
                .collect();
            d::el("ops-scroll-list", rows)
        };
        box_kids.push(feed_body);

        if !user_stats.is_empty() {
            let mut stat_kids = vec![crate::components::dom::span_s(
                "field-label",
                "Class Counts:",
            )];
            for us in user_stats {
                let cls_name = s_field(&us, &["class"]).to_string();
                let cnt = i_field(&us, &["count"]).max(0);
                stat_kids.push(d::span_t(
                    "badge mono",
                    crate::api::sbuf!(cls_name, ": ", cnt),
                ));
            }
            box_kids.push(d::el("flex wrap g-6", stat_kids));
        }

        box_kids.push(d::raw_json(intel, "Inspect raw BTN intel JSON"));
        d::el("subbox stack", box_kids)
    }));

    // Pre-2023 BTN Infohash Cross-Seed Scanner
    let xseed_card = crate::components::dom::el3("card", crate::components::dom::el1("card-head", crate::components::dom::el2("", crate::components::dom::div_s("card-title", "Pre-2023 BTN Infohash Cross-Seed Scanner"), crate::components::dom::div_s("card-sub", "Checks SHA-1 hashes via BTN RPC and flags cross-tracker collisions that require an isolated client"))), crate::components::dom::el2("ops-filter-bar", d::input_aria(
                        "text",
                        "f-280 maxw-none",
                        "Optional 40-char SHA-1 hashes (comma-separated, leave blank to scan seeding transfers)...",
                        "Infohashes to scan on BTN",
                        btn_xseed_hashes,
                        None,
                    ), d::btn_busy_lbl(
                        "btn sm primary",
                        "Scan Transfers",
                        "Scanning...",
                        Box::new(move || xseed_scanning.get()),
                        Box::new(move || {
                            let h = btn_xseed_hashes.get_untracked();
                            let hashes: Vec<String> = h
                                .split(|c: char| c == ',' || c.is_whitespace())
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(ToString::to_string)
                                .collect();
                            spawn_req_cb(
                                app,
                                "POST",
                                "/api/v1/crossseed/btn-hashes".to_string(),
                                Some(json!({ "hashes": hashes })),
                                Some(xseed_scanning),
                                "BTN infohash scan failed",
                                Box::new(move |v| {
                                    let _ = btn_xseed_out.try_set(v);
                                    app.toast("ok", "BTN infohash scan complete");
                                }),
                            );
                        }),
                    )), d::dyn_v_boxed(Box::new(move || {
                let out = btn_xseed_out.get();
                if out.is_null() {
                    return d::empty_state(
                        "Ready to scan BTN infohashes",
                        "Enter 40-char SHA-1 infohashes above or run a full scan across active seeding transfers.",
                    );
                }
                let queried = i_field(&out, &["queried_hashes"]).max(0);
                let matched = i_field(&out, &["matched_on_btn"]).max(0);
                let safe = i_field(&out, &["safe_candidates"]).max(0);
                let snatched = i_field(&out, &["already_snatched"]).max(0);
                let collisions = i_field(&out, &["collision_blocked"]).max(0);
                let hits = arr_field(&out, &["hits"]).to_vec();

                let summary_badges = d::el(
                    "flex wrap g-6",
                    vec![
                        d::span_t("badge mono", crate::api::fmt_pre("Queried: ", &(queried))),
                        d::span_t("badge info mono", crate::api::fmt_pre("Matched: ", &(matched))),
                        d::span_t("badge ok mono", crate::api::fmt_pre("Safe Candidates: ", &(safe))),
                        d::span_t("badge mono", crate::api::fmt_pre("Already Snatched: ", &(snatched))),
                        d::span_t(
                            if collisions > 0 {
                                "badge danger mono"
                            } else {
                                "badge mono"
                            },
                            crate::api::fmt_pre("Collisions Blocked: ", &(collisions)),
                        ),
                    ],
                );

                let hits_view = if hits.is_empty() {
                    crate::components::dom::div_s("field-hint", "No matching BTN releases found for the queried infohashes.")
                } else {
                    let rows: Vec<AnyView> = hits
                        .into_iter()
                        .map(|hit| {
                            let rel = s_field(&hit, &["release_name", "series"]).to_string();
                            let series = s_field(&hit, &["series"]).to_string();
                            let ih = s_field(&hit, &["info_hash"]).to_string();
                            let sz = fmt_bytes(i_field(&hit, &["size_bytes"]).max(0) as u64);
                            let seeders = hit.get("seeders").and_then(Value::as_u64);
                            let (d_tone, d_icon, d_lbl) =
                                humanize_xseed_disposition(s_field(&hit, &["disposition"]));
                            let note = s_field(&hit, &["note"]).to_string();
                            let conflict_trk = s_field(&hit, &["conflicting_tracker"]).to_string();
                            let conflict_bkd = s_field(&hit, &["conflicting_backend"]).to_string();

                            let mut rel_kids = vec![d::sensitive(rel)];
                            if !series.is_empty() {
                                rel_kids.push(d::span_t("field-hint sensitive-text", series));
                            }
                            let mut note_kids = Vec::new();
                            if !conflict_trk.is_empty() {
                                note_kids.push(d::span_t(
                                    "badge danger sensitive-text",
                                    crate::api::sbuf!(conflict_trk, " (", conflict_bkd, ")"),
                                ));
                            }
                            note_kids.push(d::span_t("field-hint sensitive-text", note));

                            let short_ih = short_hash_label(&ih);
                            d::tr_cells(vec![
                                d::td_v("", d::el("stack g-2", rel_kids)),
                                d::td_v("", super::span_safe_title(app, "mono sensitive-text", ih, short_ih)),
                                d::td_t(
                                    "mono",
                                    match seeders {
                                        Some(s) => crate::api::sbuf!(sz, " · ", s, " seeders"),
                                        None => sz,
                                    },
                                ),
                                d::td_v("", d::badge_icon(d_tone, d_lbl, d_icon)),
                                d::td_v("", d::el("stack g-2", note_kids)),
                            ])
                        })
                        .collect();
                    d::table_wrap(
                        &[
                            "Release / Series",
                            "Infohash",
                            "Size / Seeders",
                            "Disposition",
                            "Notes",
                        ],
                        "scroll-md",
                        rows,
                    )
                };

                crate::components::dom::el3("stack", summary_badges, hits_view, d::raw_json(out, "Inspect raw cross-seed scan JSON"))
            })));

    let needs_key = Memo::new(move |_| {
        btn_account.with(|v| {
            v.get("configured").and_then(Value::as_bool) == Some(false)
                && v["account"].is_null()
                && !b_field(v, &["horizon_btn_configured"])
                && !b_field(v, &["crossseed_btn_configured"])
        }) && btn_sync_out.with(Value::is_null)
    });
    d::el(
        "stack",
        vec![
            d::show_if(
                move || needs_key.get(),
                move || {
                    d::empty_state_actions(
            "Connect BroadcastTheNet",
            "This optional page is for BroadcastTheNet (BTN) members. Save the BTN API key in the vault to check tracker alerts and seeding requirements.",
            vec![d::btn("btn primary", "Set BTN API key", move || crate::views::settings::open_vault(app, "btn.api_key"))],
        )
                },
            ),
            d::hide_when(
                Box::new(move || needs_key.get()),
                d::el(
                    "stack",
                    vec![
                        crate::components::dom::el3(
                            "card",
                            sync_card_head,
                            account_summary,
                            intel_panel,
                        ),
                        xseed_card,
                    ],
                ),
            ),
        ],
    )
}

fn collect_proposals(audit: &Value) -> Vec<Value> {
    let entries = arr_field(audit, &["entries", "items", "transfers"]);
    let explicit = arr_field(audit, &["proposals", "pending_prunes"]);
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();

    for e in entries {
        let cls = normalize_cls_key(s_field(e, &["classification", "status"]));
        if matches!(cls, "eligible_for_prune" | "unregistered") {
            let ih = s_field(e, &["info_hash", "hash"]).to_ascii_lowercase();
            if ih.is_empty() || seen.insert(ih) {
                out.push(e.clone());
            }
        }
    }
    for p in explicit {
        let ih = s_field(p, &["info_hash", "hash"]).to_ascii_lowercase();
        if ih.is_empty() || seen.insert(ih) {
            out.push(p.clone());
        }
    }
    out
}

fn open_prune_confirm(
    app: AppState,
    hashes: Vec<String>,
    pol: String,
    proposals: &[Value],
    total_hl_prot: i64,
    title: String,
) {
    let cnt = hashes.len();
    let hardlink_cnt = proposals
        .iter()
        .filter(|p| {
            let h = s_field(p, &["info_hash", "hash"]);
            hashes.iter().any(|sel| sel.eq_ignore_ascii_case(h))
                && (i_field(p, &["shared_hardlinks"]) > 0 || i_field(p, &["nlink", "links"]) > 1)
        })
        .count();

    let policy_label = humanize_delete_policy(&pol);
    let policy_desc = match pol.as_str() {
        "torrent_only" => "Torrent Entry Only (removes torrent entries only; keeps all disk files)",
        "force_delete" => "Force Delete (deletes torrent and disk files)",
        _ => {
            "Safe Hardlink (deletes only unshared files; preserves nlink > 1 shared library inodes)"
        }
    };

    let hl_warn = if hardlink_cnt > 0 {
        crate::api::sbuf!(
            " Hardlink warning: ",
            hardlink_cnt,
            " of ",
            cnt,
            " selected transfer(s) report shared hardlinks (nlink > 1); ",
            total_hl_prot,
            " hardlink-protected transfer(s) in audit."
        )
    } else if total_hl_prot > 0 {
        crate::api::fmt_wrap(
            " Hardlink safety: 0 selected transfer(s) report shared links; ",
            &(total_hl_prot),
            " hardlink-protected transfer(s) remain untouched.",
        )
    } else {
        " Hardlink safety: shared library/cross-seed inodes (nlink > 1) are verified before unlinking.".to_string()
    };

    app.danger_confirm.set(Some(DangerConfirmReq {
        title,
        subtitle: crate::api::sbuf!(
            "Targets: ",
            cnt,
            " selected transfer(s) · Policy: ",
            policy_label
        ),
        blast_summary: crate::api::sbuf!(
            "Scope: ",
            cnt,
            " selected transfer(s). Effective policy: ",
            policy_desc,
            ".",
            hl_warn
        ),
        confirm_label: crate::api::fmt_wrap("Approve & Prune (", &(cnt), ")"),
        ack_label: None,
        endpoint: "/api/v1/guardian/prune".to_string(),
        method: "POST".to_string(),
        payload: json!({ "dry_run": false, "info_hashes": hashes, "delete_policy": pol }),
        on_done_msg: crate::api::sbuf!(
            cnt,
            if cnt == 1 {
                " transfer removed"
            } else {
                " transfers removed"
            }
        ),
    }));
}

fn normalize_cls_key(raw: &str) -> &'static str {
    let lc = raw.trim().to_ascii_lowercase();
    match lc.as_str() {
        "protected_hn_r" | "protected_hnr" | "protectedhnr" => "protected_hnr",
        "protected_bonus" | "protectedbonus" => "protected_bonus",
        "protected_tag" | "protectedtag" => "protected_tag",
        "protected_hardlink" | "protectedhardlink" => "protected_hardlink",
        "eligible_for_prune" | "eligibleforprune" => "eligible_for_prune",
        "unregistered" => "unregistered",
        "pending_reannounce" | "pendingreannounce" => "pending_reannounce",
        "active_downloading" | "activedownloading" => "active_downloading",
        _ => "",
    }
}

fn classification_badge(raw: &str) -> (&'static str, IconKind, String) {
    match normalize_cls_key(raw) {
        "protected_hnr" => ("ok", IconKind::Shield, "Protected · HnR".to_string()),
        "protected_bonus" => ("ok", IconKind::Shield, "Protected · Bonus".to_string()),
        "protected_tag" => ("info", IconKind::Lock, "Protected · Tag".to_string()),
        "protected_hardlink" => (
            "accent",
            IconKind::Shield,
            "Protected · Hardlink".to_string(),
        ),
        "eligible_for_prune" => ("warn", IconKind::Warn, "Eligible to Prune".to_string()),
        "unregistered" => ("danger", IconKind::Alert, "Unregistered".to_string()),
        "pending_reannounce" => ("info", IconKind::Clock, "Pending Reannounce".to_string()),
        "active_downloading" => ("info", IconKind::Play, "Downloading".to_string()),
        _ => ("info", IconKind::Info, humanize_token(raw)),
    }
}

fn humanize_token(raw: &str) -> String {
    let words: Vec<String> = raw
        .trim()
        .split(['_', '-'])
        .filter(|w| !w.is_empty())
        .map(cap_first_lower_rest_ascii)
        .collect();
    if words.is_empty() {
        "—".to_string()
    } else {
        words.join(" ")
    }
}

fn humanize_delete_policy(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "torrent_only" => "Torrent Entry Only",
        "force_delete" => "Force Delete",
        _ => "Safe Hardlink",
    }
}

fn humanize_recommended_action(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" => "—".to_string(),
        "keep_seeding" | "keep_tag" => "Keep seeding".to_string(),
        "keep_bonus" => "Seed for bonus points".to_string(),
        "remove_torrent_only_or_keep" => "Keep shared files".to_string(),
        "wait_tracker_outage" => "Wait for tracker recovery".to_string(),
        "wait_reannounce" => "Wait for reannounce".to_string(),
        "remove_unregistered" | "prune" => "Review for removal".to_string(),
        "keep" => "Keep in progress".to_string(),
        other => humanize_token(other),
    }
}

fn humanize_history_action(raw: &str) -> (&'static str, IconKind, String) {
    match raw.trim().to_ascii_lowercase().as_str() {
        "pruned" => ("danger", IconKind::Trash, "Pruned".to_string()),
        "would_prune" => ("warn", IconKind::Warn, "Dry-Run".to_string()),
        "protected" => ("ok", IconKind::Shield, "Protected".to_string()),
        "btn_account_alert" => ("warn", IconKind::Alert, "BTN Alert".to_string()),
        other => ("info", IconKind::Info, humanize_token(other)),
    }
}

fn humanize_orphan_state(raw: &str) -> (&'static str, IconKind, String) {
    match raw.trim().to_ascii_lowercase().as_str() {
        "detected" => ("warn", IconKind::Warn, "Detected".to_string()),
        "staged" => ("info", IconKind::Lock, "Staged in .RecycleBin".to_string()),
        "restored" => ("ok", IconKind::Check, "Restored".to_string()),
        "purged" => ("danger", IconKind::Trash, "Purged".to_string()),
        other => ("info", IconKind::Info, humanize_token(other)),
    }
}

fn humanize_xseed_disposition(raw: &str) -> (&'static str, IconKind, String) {
    match raw.trim().to_ascii_lowercase().as_str() {
        "safe_cross_seed_candidate" => ("ok", IconKind::Check, "Safe Cross-Seed".to_string()),
        "already_snatched_on_btn" => ("info", IconKind::Info, "Already Snatched".to_string()),
        "infohash_collision_requires_separate_client" => (
            "danger",
            IconKind::Alert,
            "Collision · Separate Client".to_string(),
        ),
        other => ("info", IconKind::Info, humanize_token(other)),
    }
}

fn format_seed_hours(hours: f64) -> String {
    if !hours.is_finite() || hours <= 0.0 {
        return "0m".to_string();
    }
    if hours >= 24.0 {
        let total_h = hours.round() as u64;
        let d = total_h / 24;
        let h = total_h % 24;
        if h > 0 {
            crate::api::sbuf!(d, "d ", h, "h")
        } else {
            crate::api::fmt_suf(&(d), "d")
        }
    } else if hours >= 1.0 {
        crate::api::fmt_suf(&(fmt_fixed1(hours)), "h")
    } else {
        let mins = (hours * 60.0).round().max(1.0) as u64;
        crate::api::fmt_suf(&(mins), "m")
    }
}

fn shared_files_cell(entry: &Value) -> AnyView {
    // Guardian counts files with shared hardlinks, not links to a single file.
    let missing = i_field(entry, &["missing_files"]);
    let nlink = i_field(entry, &["nlink", "links"]);
    let shared = entry.get("shared_hardlinks").and_then(Value::as_u64);
    let label = match shared {
        Some(0) if nlink > 1 => "Shared".into(),
        Some(n) => fmt_grouped_int(n as i64),
        None if nlink > 1 => "Shared".into(),
        None if nlink == 1 => "Unshared".into(),
        _ => "Unknown".into(),
    };
    let mut kids = vec![d::span_t(
        if shared.unwrap_or(0) > 0 || nlink > 1 {
            "guard-shared"
        } else {
            "num"
        },
        label,
    )];
    if missing > 0 {
        kids.push(d::span_t(
            "guard-missing",
            crate::api::fmt_suf(&missing, " missing"),
        ));
    }
    d::td_ex("guard-files", String::new(), kids)
}

fn short_hash_label(hash: &str) -> String {
    let t = hash.trim();
    if t.is_empty() {
        "—".to_string()
    } else if t.chars().count() > 12 {
        let prefix: String = t.chars().take(12).collect();
        crate::api::fmt_suf(&(prefix), "...")
    } else {
        t.to_string()
    }
}

fn format_unix_ts(secs: i64) -> String {
    if secs <= 0 {
        return "—".to_string();
    }
    let d = js_sys::Date::new(&JsValue::from_f64((secs as f64) * 1000.0));
    crate::api::sbuf!(
        crate::api::PadVal(&(d.get_full_year()), 4),
        "-",
        crate::api::PadVal(&(d.get_month() + 1), 2),
        "-",
        crate::api::PadVal(&(d.get_date()), 2),
        " ",
        crate::api::PadVal(&(d.get_hours()), 2),
        ":",
        crate::api::PadVal(&(d.get_minutes()), 2)
    )
}

fn fmt_grouped_int(n: i64) -> String {
    let neg = n < 0;
    let digits = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    for (i, ch) in digits.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    if neg {
        out.push('-');
    }
    out.chars().rev().collect()
}

fn time_cell(raw: &str) -> AnyView {
    let (rel, local, tip) = format_local_time_parts(raw);
    if (rel.is_empty() || rel == "—") && local.is_empty() {
        return crate::components::dom::span_s("field-hint", "—");
    }
    let mut kids = Vec::new();
    if !rel.is_empty() {
        kids.push(d::span_t("time-rel", rel));
    }
    if !local.is_empty() {
        kids.push(d::span_t("time-local", local));
    }
    d::el_title("time-cell", tip, kids)
}

fn count_all_rules(raw: &Value) -> usize {
    let (t, s, a) = split_rule_groups(raw);
    t.len() + s.len() + a.len()
}

fn split_rule_groups(raw: &Value) -> (Vec<Value>, Vec<Value>, Vec<Value>) {
    if let Some(arr) = raw.as_array() {
        let mut t = Vec::new();
        let mut s = Vec::new();
        let mut a = Vec::new();
        for it in arr {
            if !s_field(it, &["tracker_domain"]).is_empty() {
                t.push(it.clone());
            } else if !s_field(it, &["rule_kind"]).is_empty() {
                a.push(it.clone());
            } else {
                s.push(it.clone());
            }
        }
        return (t, s, a);
    }
    (
        arr_field(raw, &["tracker_rules"]).to_vec(),
        arr_field(raw, &["share_limit_rules"]).to_vec(),
        arr_field(raw, &["automation_rules"]).to_vec(),
    )
}

fn join_str_arr(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

fn split_csv(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn parse_opt_non_neg_f64(raw: &str) -> Result<Option<f64>, &'static str> {
    let s = raw.trim();
    if s.is_empty() {
        return Ok(None);
    }
    let val = s
        .parse::<f64>()
        .map_err(|_| "Enter a valid non-negative number")?;
    if !val.is_finite() || val < 0.0 {
        return Err("Optional thresholds must be >= 0");
    }
    Ok(Some(val))
}
