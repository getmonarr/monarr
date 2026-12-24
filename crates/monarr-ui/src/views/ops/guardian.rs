use crate::api::{
    arr_field, b_field, cap_first_lower_rest_ascii, f_field, fmt_bytes, fmt_fixed0, fmt_fixed1,
    fmt_fixed2, format_local_time_parts, i_field, s_field, short_iso_time, spawn_req_cb,
    spawn_req_res, url_encode,
};
use crate::components::dom::{self as d, IconKind};
use crate::json_lite::{json, Value};
use crate::state::{AppState, DangerConfirmReq, ModuleStatus, Route, SettingsTab};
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
        d::el(
            "page-wrap guardian-page",
            vec![
                d::el(
                    "workspace-heading",
                    vec![d::h2_cls(
                        "workspace-title",
                        vec![d::text("Seeding protection")],
                    )],
                ),
                d::section(
                    "card guard-off",
                    vec![
                        d::icon(IconKind::Shield, 28),
                        d::el(
                            "stack",
                            vec![
                                d::h3_t("card-title", title.into()),
                                d::p_t("workspace-description", message.into()),
                                d::el(
                                    "flex wrap",
                                    vec![
                                        d::btn("btn primary", "Open module settings", move || {
                                            app.navigate(Route::Settings(SettingsTab::Setup))
                                        }),
                                        d::btn("btn", "Refresh", move || app.trigger_refresh()),
                                    ],
                                ),
                            ],
                        ),
                    ],
                ),
                d::el(
                    "guard-guide",
                    vec![
                        d::el(
                            "",
                            vec![
                                d::strong_t("1 · Audit".into()),
                                d::p_t(
                                    "workspace-description",
                                    "Check seeding rules and shared files.".into(),
                                ),
                            ],
                        ),
                        d::el(
                            "",
                            vec![
                                d::strong_t("2 · Preview".into()),
                                d::p_t(
                                    "workspace-description",
                                    "See what each removal policy would change.".into(),
                                ),
                            ],
                        ),
                        d::el(
                            "",
                            vec![
                                d::strong_t("3 · Approve".into()),
                                d::p_t(
                                    "workspace-description",
                                    "Review the selected transfers before confirming.".into(),
                                ),
                            ],
                        ),
                    ],
                ),
            ],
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
    let fetch_seq = RwSignal::new(0u64);
    let load_err = d::sig_opt_str();

    // Audit & Prune interactive state
    let search = d::sig_str("");
    let cls_filter = d::sig_str("all");
    let show_all_ledger = d::sig_bool(false);
    let delete_policy = d::sig_str("safe_hardlink");
    let selected_prunes = RwSignal::new(BTreeSet::<String>::new());
    let dry_run_result = RwSignal::new(Option::<Value>::None);
    let scanning = d::sig_bool(false);
    let inode_scanned = d::sig_bool(false);
    let dry_running = d::sig_bool(false);

    // Orphans interactive state
    let orphan_scanning = d::sig_bool(false);
    let orphan_scan_report = RwSignal::new(Option::<Value>::None);
    let orphan_dry_purge_out = RwSignal::new(Option::<Value>::None);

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
                                list.push(format!("audit: {e}"));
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
                                list.push(format!("history: {e}"));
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
                                list.push(format!("rules: {e}"));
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
                                list.push(format!("orphans: {e}"));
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
                                list.push(format!("btn-account: {e}"));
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
            ("orphans", "Orphans & recycle bin", orphan_cnt, "badge mono"),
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
        "rules" => d::el(
            "stack",
            vec![
                super::rule::chart(app, rules_val, audit),
                rules_tab(app, rules_val),
            ],
        ),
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

    d::el(
        "page-wrap guardian-page",
        vec![
            d::el(
                "workspace-heading",
                vec![
                    d::el(
                        "flex wrap",
                        vec![
                            d::h2_cls("workspace-title", vec![d::text("Seeding protection")]),
                            d::dyn_v(move || {
                                let status = app.module_status("guardian");
                                d::status_badge(status.badge_tone(), status.label().into())
                            }),
                        ],
                    ),
                    d::el("ops-action-bar", vec![last_audited, refresh_btn]),
                ],
            ),
            d::el(
                "ops-header-bar",
                vec![d::el_role(
                    "segmented",
                    "tablist",
                    "Guardian sections".to_string(),
                    false,
                    vec![tabs],
                )],
            ),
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
                    "No transfers were visible to Guardian. No protection assessment was made.",
                )
            };
            d::section(
                cls,
                vec![
                    d::icon(IconKind::Shield, 24),
                    d::el(
                        "mw-0 f-1",
                        vec![
                            d::h3_t("card-title", title.into()),
                            d::p_t("workspace-description", message.into()),
                        ],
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
            d::el(
                "guard-tools",
                vec![
                    d::el(
                        "guard-mode",
                        vec![
                            d::dyn_v(move || {
                                audit.with(|a| {
                                    let automation = match a
                                        .get("auto_prune_enabled")
                                        .and_then(Value::as_bool)
                                    {
                                        Some(true) => "Automatic pruning enabled",
                                        Some(false) => "Automatic pruning off",
                                        None => "Automatic pruning status unknown",
                                    };
                                    let mode =
                                        match a.get("dry_run_default").and_then(Value::as_bool) {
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
                                        "Disk links scanned. Previews leave files untouched.".into()
                                    } else {
                                        "Scan for shared files first. Previews leave files untouched.".into()
                                    }
                                }),
                            ),
                        ],
                    ),
                    d::el("guard-actions", vec![scan, policy, preview]),
                ],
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

        let head_row = d::el(
            "row",
            vec![
                d::el(
                    "flex wrap",
                    vec![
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
                    ],
                ),
                d::el("ops-action-bar", action_btns),
            ],
        );

        let items_view = if would_count == 0 {
            d::empty()
        } else if items.is_empty() {
            d::div_t(
                "field-hint",
                "No transfer details returned. Check the audit before proceeding.".to_string(),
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
            vec![d::el("stack f-100p mw-0 g-10", vec![head_row, items_view])],
        )
    }));

    let proposals_card = d::dyn_v(move || {
        if !has_transfers.get() {
            return d::empty();
        }
        let proposals = audit.with(collect_proposals);
        if proposals.is_empty() {
            return d::empty();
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
                d::el(
                    "card-head",
                    vec![
                        d::el(
                            "",
                            vec![
                                d::div_t(
                                    "card-title",
                                    crate::api::fmt_wrap("Review candidates (", &(prop_count), ")"),
                                ),
                                d::div_t(
                                    "card-sub",
                                    "Select transfers to review. Removal requires a fresh preview and your approval."
                                        .to_string(),
                                ),
                            ],
                        ),
                        d::el("ops-action-bar", prop_actions),
                    ],
                ),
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
        d::el(
            "card guard-history",
            vec![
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
            ],
        )
    });

    d::el(
        "stack guard-audit",
        vec![
            d::el("card guard-overview", vec![summary, tools]),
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
        d::el(
            "guard-metric",
            vec![
                d::span_kids(class, vec![d::icon(icon, 20)]),
                d::kpi_card(label, fmt_grouped_int(number), detail),
            ],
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
        ("hnr", "HnR"),
        ("bonus", "Bonus"),
        ("tag", "Tag"),
        ("hardlink", "Hardlink"),
        ("active", "Active"),
    ]
    .into_iter()
    .map(|(key, label)| {
        view! {
            <button type="button" class="chip"
                aria-pressed=move || if cls_filter.get() == key { "true" } else { "false" }
                on:click=move |_| cls_filter.set(key.into())>
                {label}
            </button>
        }
        .into_any()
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
            d::h3_t("card-title", "Transfer decisions".into()),
            d::el(
                "ops-filter-bar",
                vec![
                    d::el_role(
                        "chip-bar",
                        "group",
                        "Filter transfers by classification".into(),
                        false,
                        filters,
                    ),
                    d::el(
                        "guard-search",
                        vec![
                            d::icon(IconKind::Search, 16),
                            d::input_aria(
                                "search",
                                "",
                                "Release, tracker or reason",
                                "Filter transfers",
                                search,
                                None,
                            ),
                        ],
                    ),
                ],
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

fn rules_tab(app: AppState, rules_val: RwSignal<Value>) -> AnyView {
    let add_open = d::sig_bool(false);
    let busy = d::sig_bool(false);
    let auto_dry_out = RwSignal::new(Option::<Value>::None);
    let auto_running = d::sig_bool(false);

    // Inline Add Rule form state
    let rule_kind = d::sig_str("tracker"); // tracker | share_limit
    let f_domain = d::sig_str("");
    let f_display_name = d::sig_str("");
    let f_tag = d::sig_str("");
    let f_min_seed_hrs = d::sig_str("24");
    let f_min_ratio = d::sig_str("1.0");
    let f_max_seed_days = d::sig_str("");
    let f_max_ratio = d::sig_str("");
    let f_max_inactive_days = d::sig_str("");
    let f_delete_policy = d::sig_str("safe_hardlink");
    let f_priority = d::sig_str("10");
    let f_enforce_hnr = d::sig_bool(true);
    let f_protect_bonus = d::sig_bool(true);
    let f_enabled = d::sig_bool(true);

    // Share-limit specific fields
    let sl_name = d::sig_str("");
    let sl_domains = d::sig_str("");
    let sl_inc_cats = d::sig_str("");
    let sl_exc_tags = d::sig_str("");
    let sl_min_seed_mins = d::sig_str("1440");
    let sl_max_seed_mins = d::sig_str("");
    let sl_cleanup = d::sig_bool(false);
    let sl_resume = d::sig_bool(true);

    let reset_form = move || {
        f_domain.set(String::new());
        f_display_name.set(String::new());
        f_tag.set(String::new());
        f_min_seed_hrs.set("24".to_string());
        f_min_ratio.set("1.0".to_string());
        f_max_seed_days.set(String::new());
        f_max_ratio.set(String::new());
        f_max_inactive_days.set(String::new());
        f_delete_policy.set("safe_hardlink".to_string());
        f_priority.set("10".to_string());
        f_enforce_hnr.set(true);
        f_protect_bonus.set(true);
        f_enabled.set(true);
        sl_name.set(String::new());
        sl_domains.set(String::new());
        sl_inc_cats.set(String::new());
        sl_exc_tags.set(String::new());
        sl_min_seed_mins.set("1440".to_string());
        sl_max_seed_mins.set(String::new());
        sl_cleanup.set(false);
        sl_resume.set(true);
    };

    let head = d::el(
        "card-head",
        vec![
            d::el(
                "",
                vec![
                    d::div_t("card-title", "All rules".to_string()),
                    d::div_t(
                        "card-sub",
                        "How long each tracker's transfers stay, and when cleanup may remove them"
                            .to_string(),
                    ),
                ],
            ),
            d::el(
                "ops-action-bar",
                vec![
                    d::btn_busy_lbl(
                        "btn sm",
                        "Preview Tag Automation",
                        "Evaluating...",
                        Box::new(move || auto_running.get()),
                        Box::new(move || {
                            spawn_req_cb(
                                app,
                                "POST",
                                "/api/v1/guardian/automation/run".to_string(),
                                Some(json!({ "dry_run": true })),
                                Some(auto_running),
                                "Automation dry-run failed",
                                Box::new(move |v| {
                                    let _ = auto_dry_out.try_set(Some(v));
                                    app.toast("ok", "Automation dry-run evaluation complete");
                                }),
                            );
                        }),
                    ),
                    super::btn_expanded_kids(
                        Box::new(|| "btn sm primary"),
                        Box::new(move || add_open.get()),
                        Box::new(move || add_open.update(|v| *v = !*v)),
                        vec![
                            d::dyn_v_boxed(Box::new(move || {
                                d::icon(
                                    if add_open.get() {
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
                                    if add_open.get() {
                                        "Close Form"
                                    } else {
                                        "Add Rule"
                                    }
                                    .to_string()
                                }),
                            ),
                        ],
                    ),
                ],
            ),
        ],
    );

    let auto_dry_callout = d::dyn_v_boxed(Box::new(move || {
        let Some(rep) = auto_dry_out.get() else {
            return d::empty();
        };
        let evaluated = i_field(&rep, &["evaluated", "transfers_evaluated"]).max(0);
        let diffs = arr_field(&rep, &["diffs", "changes", "updates"]).len();
        d::el(
            "ops-callout info",
            vec![
                d::el(
                    "flex wrap",
                    vec![
                        d::strong_t("Tag Automation Dry-Run:".to_string()),
                        d::span_t(
                            "badge mono",
                            crate::api::fmt_pre("Evaluated: ", &(evaluated)),
                        ),
                        d::span_t(
                            "badge accent mono",
                            crate::api::fmt_pre("Planned updates: ", &(diffs)),
                        ),
                    ],
                ),
                d::btn_icon("btn xs ghost", IconKind::Close, 13, "Dismiss", move || {
                    auto_dry_out.set(None);
                }),
            ],
        )
    }));

    let add_form = d::show_if_boxed(
        Box::new(move || add_open.get()),
        Box::new(move || {
            let form_fields = d::dyn_v_boxed(Box::new(move || {
                if rule_kind.get() == "tracker" {
                    d::el(
                        "stack",
                        vec![
                            d::el(
                                "two-col",
                                vec![
                                    d::field_input_ty(
                                        "Tracker Domain *",
                                        "text",
                                        "broadcasthe.net",
                                        f_domain,
                                    ),
                                    d::field_input_ty(
                                        "Display Name",
                                        "text",
                                        "BTN (defaults to domain)",
                                        f_display_name,
                                    ),
                                ],
                            ),
                            d::el(
                                "three-col",
                                vec![
                                    d::num_field("Min Seed Hours", "0", "0.5", "", f_min_seed_hrs),
                                    d::num_field("Min Ratio", "0", "0.1", "", f_min_ratio),
                                    d::field_select(
                                        "Delete Policy",
                                        f_delete_policy,
                                        &[
                                            (
                                                "safe_hardlink",
                                                "Safe Hardlink — preserve shared links",
                                            ),
                                            (
                                                "torrent_only",
                                                "Torrent Entry Only — keep disk files",
                                            ),
                                        ],
                                    ),
                                ],
                            ),
                            d::el(
                                "three-col",
                                vec![
                                    d::num_field(
                                        "Max Seed Days (optional)",
                                        "0",
                                        "0.5",
                                        "e.g. 30",
                                        f_max_seed_days,
                                    ),
                                    d::num_field(
                                        "Max Ratio (optional)",
                                        "0",
                                        "0.1",
                                        "e.g. 4.0",
                                        f_max_ratio,
                                    ),
                                    d::num_field(
                                        "Max Inactive Days (optional)",
                                        "0",
                                        "1",
                                        "e.g. 14",
                                        f_max_inactive_days,
                                    ),
                                ],
                            ),
                            d::el(
                                "two-col",
                                vec![
                                    d::field_input_ty(
                                        "Tracker Tag (optional)",
                                        "text",
                                        "e.g. btn",
                                        f_tag,
                                    ),
                                    d::num_field(
                                        "Priority (lower runs first)",
                                        "",
                                        "1",
                                        "",
                                        f_priority,
                                    ),
                                ],
                            ),
                            d::el(
                                "flex wrap g-14",
                                vec![
                                    d::checkbox_row("check-row", "Enforce HnR", f_enforce_hnr),
                                    d::checkbox_row(
                                        "check-row",
                                        "Protect Bonus Points (Permaseed)",
                                        f_protect_bonus,
                                    ),
                                    d::checkbox_row("check-row", "Enabled", f_enabled),
                                ],
                            ),
                            d::el(
                                "ops-action-bar",
                                vec![
                                    d::btn_busy_lbl(
                                        "btn sm primary",
                                        "Save Tracker Rule",
                                        "Saving...",
                                        Box::new(move || busy.get()),
                                        Box::new(move || {
                                            let domain = f_domain
                                                .get_untracked()
                                                .trim()
                                                .to_ascii_lowercase();
                                            if domain.is_empty() {
                                                app.toast(
                                                    "warn",
                                                    "Enter a tracker domain (e.g. broadcasthe.net)",
                                                );
                                                return;
                                            }
                                            let disp = {
                                                let d = f_display_name
                                                    .get_untracked()
                                                    .trim()
                                                    .to_string();
                                                if d.is_empty() {
                                                    domain.clone()
                                                } else {
                                                    d
                                                }
                                            };
                                            let min_h = match parse_non_neg_f64(
                                                &f_min_seed_hrs.get_untracked(),
                                                24.0,
                                            ) {
                                                Ok(v) => v,
                                                Err(msg) => {
                                                    app.toast("warn", msg);
                                                    return;
                                                }
                                            };
                                            let min_r = match parse_non_neg_f64(
                                                &f_min_ratio.get_untracked(),
                                                1.0,
                                            ) {
                                                Ok(v) => v,
                                                Err(msg) => {
                                                    app.toast("warn", msg);
                                                    return;
                                                }
                                            };
                                            let max_sd = match parse_opt_non_neg_f64(
                                                &f_max_seed_days.get_untracked(),
                                            ) {
                                                Ok(v) => v,
                                                Err(msg) => {
                                                    app.toast("warn", msg);
                                                    return;
                                                }
                                            };
                                            let max_r = match parse_opt_non_neg_f64(
                                                &f_max_ratio.get_untracked(),
                                            ) {
                                                Ok(v) => v,
                                                Err(msg) => {
                                                    app.toast("warn", msg);
                                                    return;
                                                }
                                            };
                                            let max_inact = match parse_opt_non_neg_f64(
                                                &f_max_inactive_days.get_untracked(),
                                            ) {
                                                Ok(v) => v,
                                                Err(msg) => {
                                                    app.toast("warn", msg);
                                                    return;
                                                }
                                            };
                                            let prio = match super::parse_req_i64(
                                                &f_priority.get_untracked(),
                                                "Priority",
                                                Some(0),
                                                Some(10000),
                                            ) {
                                                Ok(v) => v as i32,
                                                Err(msg) => {
                                                    app.toast("warn", msg);
                                                    return;
                                                }
                                            };
                                            let tag_opt = {
                                                let t = f_tag.get_untracked().trim().to_string();
                                                if t.is_empty() {
                                                    Value::Null
                                                } else {
                                                    json!(t)
                                                }
                                            };
                                            let body = json!({
                                                "id": "",
                                                "tracker_domain": domain,
                                                "display_name": disp,
                                                "tracker_tag": tag_opt,
                                                "min_seed_hours": min_h,
                                                "min_ratio": min_r,
                                                "max_seed_days": max_sd,
                                                "max_ratio": max_r,
                                                "max_inactive_days": max_inact,
                                                "enforce_hnr": f_enforce_hnr.get_untracked(),
                                                "protect_bonus_points": f_protect_bonus.get_untracked(),
                                                "delete_policy": f_delete_policy.get_untracked(),
                                                "priority": prio,
                                                "enabled": f_enabled.get_untracked(),
                                            });
                                            spawn_req_cb(
                                                app,
                                                "POST",
                                                "/api/v1/guardian/rules/tracker".to_string(),
                                                Some(body),
                                                Some(busy),
                                                "Failed to save rule",
                                                Box::new(move |_| {
                                                    reset_form();
                                                    let _ = add_open.try_set(false);
                                                    app.toast("ok", "Tracker rule saved");
                                                    app.trigger_refresh();
                                                }),
                                            );
                                        }),
                                    ),
                                    d::btn(
                                        "btn sm",
                                        "Cancel",
                                        Box::new(move || add_open.set(false)),
                                    ),
                                ],
                            ),
                        ],
                    )
                } else {
                    d::el(
                        "stack",
                        vec![
                            d::el(
                                "two-col",
                                vec![
                                    d::field_input_ty(
                                        "Rule Name *",
                                        "text",
                                        "e.g. Public Trackers Cap",
                                        sl_name,
                                    ),
                                    d::field_input_ty(
                                        "Tracker Domains (comma-separated)",
                                        "text",
                                        "e.g. tracker.example.org",
                                        sl_domains,
                                    ),
                                ],
                            ),
                            d::el(
                                "two-col",
                                vec![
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
                                ],
                            ),
                            d::el(
                                "three-col",
                                vec![
                                    d::num_field("Min Seed Minutes", "0", "", "", sl_min_seed_mins),
                                    d::num_field(
                                        "Max Seed Minutes (optional)",
                                        "0",
                                        "",
                                        "e.g. 20160",
                                        sl_max_seed_mins,
                                    ),
                                    d::num_field(
                                        "Max Ratio (optional)",
                                        "0",
                                        "0.1",
                                        "e.g. 2.0",
                                        f_max_ratio,
                                    ),
                                ],
                            ),
                            d::el(
                                "flex wrap g-14",
                                vec![
                                    d::checkbox_row(
                                        "check-row",
                                        "Eligible for Cleanup When Met",
                                        sl_cleanup,
                                    ),
                                    d::checkbox_row(
                                        "check-row",
                                        "Resume Torrent After Change",
                                        sl_resume,
                                    ),
                                    d::checkbox_row("check-row", "Enabled", f_enabled),
                                ],
                            ),
                            d::el(
                                "ops-action-bar",
                                vec![
                                    d::btn_busy_lbl(
                                        "btn sm primary",
                                        "Save Share Limit Rule",
                                        "Saving...",
                                        Box::new(move || busy.get()),
                                        Box::new(move || {
                                            let name = sl_name.get_untracked().trim().to_string();
                                            if name.is_empty() {
                                                app.toast("warn", "Enter a share limit rule name");
                                                return;
                                            }
                                            let min_mins = match super::parse_req_i64(
                                                &sl_min_seed_mins.get_untracked(),
                                                "Min Seed Minutes",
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
                                                &f_max_ratio.get_untracked(),
                                            ) {
                                                Ok(v) => v,
                                                Err(msg) => {
                                                    app.toast("warn", msg);
                                                    return;
                                                }
                                            };
                                            let body = json!({
                                                "id": "",
                                                "name": name,
                                                "priority": 10,
                                                "enabled": f_enabled.get_untracked(),
                                                "include_categories": split_csv(&sl_inc_cats.get_untracked()),
                                                "exclude_categories": [],
                                                "include_all_tags": [],
                                                "include_any_tags": [],
                                                "exclude_tags": split_csv(&sl_exc_tags.get_untracked()),
                                                "tracker_domains": split_csv(&sl_domains.get_untracked()),
                                                "max_ratio": max_r,
                                                "max_seeding_time_mins": max_mins,
                                                "max_inactive_time_mins": Value::Null,
                                                "min_seeding_time_mins": min_mins,
                                                "limit_upload_speed_kib": Value::Null,
                                                "cleanup": sl_cleanup.get_untracked(),
                                                "delete_hardlinked": false,
                                                "resume_torrent_after_change": sl_resume.get_untracked(),
                                                "add_group_to_tag": false,
                                            });
                                            spawn_req_cb(
                                                app,
                                                "POST",
                                                "/api/v1/guardian/rules/share_limit".to_string(),
                                                Some(body),
                                                Some(busy),
                                                "Failed to save rule",
                                                Box::new(move |_| {
                                                    reset_form();
                                                    let _ = add_open.try_set(false);
                                                    app.toast("ok", "Share limit rule saved");
                                                    app.trigger_refresh();
                                                }),
                                            );
                                        }),
                                    ),
                                    d::btn(
                                        "btn sm",
                                        "Cancel",
                                        Box::new(move || add_open.set(false)),
                                    ),
                                ],
                            ),
                        ],
                    )
                }
            }));

            d::el(
                "subbox stack",
                vec![
                    d::el(
                        "row",
                        vec![
                            d::strong_cls("fs-sm", "Create Guardian Rule".to_string()),
                            d::segmented(
                                vec![
                                    ("tracker", "Tracker HnR & Ratio Rule"),
                                    ("share_limit", "Share Limit Rule"),
                                ],
                                rule_kind,
                            ),
                        ],
                    ),
                    form_fields,
                ],
            )
        }),
    );

    // Rules Tables
    let tables = d::dyn_v_boxed(Box::new(move || {
        let raw = rules_val.get();
        let (tracker_rules, share_rules, auto_rules) = split_rule_groups(&raw);

        let tracker_view = if tracker_rules.is_empty() {
            d::empty_state(
                "No tracker rules configured",
                "Built-in defaults apply until you add a custom tracker rule above.",
            )
        } else {
            let rows: Vec<AnyView> = tracker_rules
                .into_iter()
                .map(|r| {
                    let id = {
                        let s = s_field(&r, &["id"]).to_string();
                        if s.is_empty() {
                            s_field(&r, &["tracker_domain"]).to_string()
                        } else {
                            s
                        }
                    };
                    let disp = s_field(&r, &["display_name"]).to_string();
                    let domain = s_field(&r, &["tracker_domain"]).to_string();
                    let tag = s_field(&r, &["tracker_tag"]).to_string();
                    let min_r = f_field(&r, &["min_ratio"]);
                    let max_r = r.get("max_ratio").and_then(Value::as_f64);
                    let min_h = f_field(&r, &["min_seed_hours"]);
                    let max_d = r.get("max_seed_days").and_then(Value::as_f64);
                    let max_inact = r.get("max_inactive_days").and_then(Value::as_f64);
                    let enforce_hnr = b_field(&r, &["enforce_hnr"]);
                    let prot_bonus = b_field(&r, &["protect_bonus_points"]);
                    let del_pol = humanize_delete_policy(s_field(&r, &["delete_policy"]));
                    let enabled = b_field(&r, &["enabled"]);

                    let ratio_str = match max_r {
                        Some(mr) => {
                            crate::api::sbuf!("≥ ", fmt_fixed2(min_r), " / Max ", fmt_fixed2(mr))
                        }
                        None => crate::api::fmt_wrap("≥ ", &(fmt_fixed2(min_r)), " / No cap"),
                    };
                    let seed_str = match (max_d, max_inact) {
                        (Some(md), Some(mi)) => {
                            crate::api::sbuf!(
                                format_seed_hours(min_h),
                                " min / ",
                                fmt_fixed1(md),
                                "d max (",
                                fmt_fixed0(mi),
                                "d idle)"
                            )
                        }
                        (Some(md), None) => {
                            crate::api::sbuf!(
                                format_seed_hours(min_h),
                                " min / ",
                                fmt_fixed1(md),
                                "d max"
                            )
                        }
                        (None, Some(mi)) => {
                            crate::api::sbuf!(
                                format_seed_hours(min_h),
                                " min / ",
                                fmt_fixed0(mi),
                                "d idle max"
                            )
                        }
                        (None, None) => {
                            crate::api::fmt_suf(&(format_seed_hours(min_h)), " min / Permaseed")
                        }
                    };

                    let r_toggle = r.clone();
                    let id_del = id;
                    let rule_lbl = if disp.is_empty() {
                        domain.clone()
                    } else {
                        disp.clone()
                    };
                    let rule_lbl_pause = rule_lbl.clone();

                    let mut sub_row =
                        vec![d::span_t("field-hint mono sensitive-text", domain.clone())];
                    if !tag.is_empty() {
                        sub_row.push(d::span_t("badge mono sensitive-text", tag));
                    }

                    let mut prot_kids = Vec::new();
                    if enforce_hnr {
                        prot_kids.push(d::badge_icon("ok", "HnR".to_string(), IconKind::Shield));
                    }
                    if prot_bonus {
                        prot_kids.push(d::badge_icon(
                            "accent",
                            "Bonus".to_string(),
                            IconKind::Shield,
                        ));
                    }
                    prot_kids.push(d::span_t("badge", del_pol.to_string()));

                    d::tr_cells(vec![
                        d::td_v(
                            "",
                            d::el(
                                "stack g-2",
                                vec![
                                    d::strong_cls(
                                        "sensitive-text",
                                        if disp.is_empty() { domain } else { disp },
                                    ),
                                    d::el("flex wrap g-4", sub_row),
                                ],
                            ),
                        ),
                        d::td_t("mono", ratio_str),
                        d::td_t("mono", seed_str),
                        d::td_v("", d::el("flex wrap g-4", prot_kids)),
                        d::td_v(
                            "",
                            d::badge_icon(
                                if enabled { "ok" } else { "info" },
                                if enabled {
                                    "Enabled".to_string()
                                } else {
                                    "Paused".to_string()
                                },
                                if enabled {
                                    IconKind::Check
                                } else {
                                    IconKind::Pause
                                },
                            ),
                        ),
                        d::td_v(
                            "",
                            d::el(
                                "flex wrap",
                                vec![
                                    d::btn(
                                        "btn xs",
                                        if enabled { "Pause" } else { "Enable" },
                                        Box::new(move || {
                                            let mut updated = r_toggle.clone();
                                            if let Some(obj) = updated.as_object_mut() {
                                                obj.insert("enabled".to_string(), json!(!enabled));
                                                obj.remove("updated_at");
                                            }
                                            if enabled {
                                                app.danger_confirm.set(Some(DangerConfirmReq {
                                                    title: "Pause Tracker HnR Rule?".to_string(),
                                                    subtitle: rule_lbl_pause.clone(),
                                                    blast_summary: "Disables active HnR and ratio protection for matching transfers until re-enabled.".to_string(),
                                                    confirm_label: "Pause Rule".to_string(),
                                                    ack_label: Some("I understand matching transfers will lose this HnR rule protection.".to_string()),
                                                    endpoint: "/api/v1/guardian/rules/tracker".to_string(),
                                                    method: "POST".to_string(),
                                                    payload: updated,
                                                    on_done_msg: "Rule paused".to_string(),
                                                }));
                                                return;
                                            }
                                            spawn_req_cb(
                                                app,
                                                "POST",
                                                "/api/v1/guardian/rules/tracker".to_string(),
                                                Some(updated),
                                                None,
                                                "Update rule failed",
                                                Box::new(move |_| {
                                                    app.toast("ok", "Rule enabled");
                                                    app.trigger_refresh();
                                                }),
                                            );
                                        }),
                                    ),
                                    d::btn(
                                        "btn xs danger",
                                        "Delete",
                                        Box::new(move || {
                                            app.confirm_delete(
                                                "Delete Tracker Rule?",
                                                rule_lbl.clone(),
                                                "Deletes this tracker HnR & ratio rule. Matching transfers will revert to lower-priority or built-in defaults.".to_string(),
                                                "Delete Rule",
                                                crate::api::fmt_pre(
                                                    "/api/v1/guardian/rules/tracker/",
                                                    &(url_encode(&id_del)),
                                                ),
                                                "Tracker rule deleted",
                                            );
                                        }),
                                    ),
                                ],
                            ),
                        ),
                    ])
                })
                .collect();
            d::table_view(
                &[
                    "Rule Match",
                    "Min / Max Ratio",
                    "Min / Max Seed",
                    "Protections & Policy",
                    "Status",
                    "Actions",
                ],
                rows,
            )
        };

        let mut stack_kids = vec![tracker_view];

        // Share Limit Rules (qbit_manage style)
        if !share_rules.is_empty() {
            let sl_len = share_rules.len();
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
                        (true, false) => crate::api::fmt_pre("Categories: ", &(cats)),
                        (true, true) => "All transfers".to_string(),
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
                                &(format_seed_hours(m as f64 / 60.0)),
                                " max"
                            ))
                            .unwrap_or_default(),
                        max_r
                            .map(|mr| crate::api::fmt_pre(" / Ratio ", &(fmt_fixed2(mr))))
                            .unwrap_or_default()
                    );
                    let cleanup = b_field(&r, &["cleanup"]);
                    let enabled = b_field(&r, &["enabled"]);
                    let id_del = id;
                    let name_del = name.clone();

                    d::tr_cells(vec![
                        d::td_v("", d::strong_cls("sensitive-text", name)),
                        d::td_t("field-hint sensitive-text", scope),
                        d::td_t("mono", lim_str),
                        d::td_v(
                            "",
                            d::status_badge(
                                if cleanup { "warn" } else { "info" },
                                if cleanup {
                                    "Cleanup Enabled".to_string()
                                } else {
                                    "Tag / Limit Only".to_string()
                                },
                            ),
                        ),
                        d::td_v(
                            "",
                            d::status_badge(
                                if enabled { "ok" } else { "info" },
                                if enabled {
                                    "Enabled".to_string()
                                } else {
                                    "Paused".to_string()
                                },
                            ),
                        ),
                        d::td_v(
                            "",
                            d::btn(
                                "btn xs danger",
                                "Delete",
                                Box::new(move || {
                                    app.confirm_delete(
                                        "Delete Share Limit Rule?",
                                        name_del.clone(),
                                        "Deletes this share limit rule and stops enforcing its ratio and seed-time cleanup limits.".to_string(),
                                        "Delete Rule",
                                        crate::api::fmt_pre(
                                            "/api/v1/guardian/rules/share_limit/",
                                            &(url_encode(&id_del)),
                                        ),
                                        "Share limit rule deleted",
                                    );
                                }),
                            ),
                        ),
                    ])
                })
                .collect();
            stack_kids.push(d::el(
                "subbox stack",
                vec![
                    d::el(
                        "row",
                        vec![d::strong_cls(
                            "fs-sm",
                            crate::api::fmt_wrap("Share Limit Rules (", &(sl_len), ")"),
                        )],
                    ),
                    d::table_view(
                        &[
                            "Rule",
                            "Scope",
                            "Seed / Ratio Limits",
                            "Cleanup",
                            "Status",
                            "Actions",
                        ],
                        rows,
                    ),
                ],
            ));
        }

        // Tagging Automation Rules
        if !auto_rules.is_empty() {
            let ar_len = auto_rules.len();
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
                        (false, true) => crate::api::fmt_wrap("Add tag '", &(add_tag), "'"),
                        (true, false) => crate::api::fmt_wrap("Set category '", &(set_cat), "'"),
                        (true, true) => "Match only".to_string(),
                    };
                    let enabled = b_field(&r, &["enabled"]);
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
                                    "Enabled".to_string()
                                } else {
                                    "Paused".to_string()
                                },
                            ),
                        ),
                        d::td_v(
                            "",
                            d::btn(
                                "btn xs danger",
                                "Delete",
                                Box::new(move || {
                                    app.confirm_delete(
                                        "Delete Tag Automation Rule?",
                                        name_del.clone(),
                                        "Deletes this tag automation rule. Existing tags and categories on transfers are kept.".to_string(),
                                        "Delete Rule",
                                        crate::api::fmt_pre(
                                            "/api/v1/guardian/rules/automation/",
                                            &(url_encode(&id_del)),
                                        ),
                                        "Automation rule deleted",
                                    );
                                }),
                            ),
                        ),
                    ])
                })
                .collect();
            stack_kids.push(d::el(
                "subbox stack",
                vec![
                    d::strong_cls(
                        "fs-sm",
                        crate::api::fmt_wrap("Tag Automation Rules (", &(ar_len), ")"),
                    ),
                    d::table_view(&["Name", "Rule Type", "Action", "Status", "Actions"], rows),
                ],
            ));
        }

        stack_kids.push(d::raw_json(raw, "Inspect raw rules JSON"));
        d::el("stack", stack_kids)
    }));

    d::el(
        "stack",
        vec![d::el(
            "card",
            vec![head, auto_dry_callout, add_form, tables],
        )],
    )
}

fn orphans_tab(
    app: AppState,
    audit: RwSignal<Value>,
    orphans_val: RwSignal<Value>,
    orphan_scanning: RwSignal<bool>,
    orphan_scan_report: RwSignal<Option<Value>>,
    orphan_dry_purge_out: RwSignal<Option<Value>>,
) -> AnyView {
    let restoring_id = RwSignal::new(Option::<String>::None);
    let purging_dry = d::sig_bool(false);
    let show_history = d::sig_bool(false);

    let head = d::el(
        "card-head",
        vec![
            d::el(
                "",
                vec![
                    d::div_t("card-title", "Orphans & .RecycleBin Staging".to_string()),
                    d::div_t(
                        "card-sub",
                        "Review unlinked files before moving them to .RecycleBin. Permanent deletion is disabled."
                            .to_string(),
                    ),
                ],
            ),
            d::el(
                "ops-action-bar",
                vec![
                    d::btn_busy_lbl(
                        "btn sm primary",
                        "Scan Orphans",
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
                                            crate::api::fmt_wrap("Orphan scan complete: ", &(found), " candidate(s)"),
                                        );
                                    }
                                    app.trigger_refresh();
                                }),
                            );
                        }),
                    ),
                    d::btn_busy_lbl(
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
                    ),
                ],
            ),
        ],
    );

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
        d::el(
            cls,
            vec![
                d::el(
                    "flex wrap",
                    vec![
                        d::strong_t(
                            if aborted {
                                "Orphan Scan Fail-Closed Guard:"
                            } else {
                                "Latest Orphan Scan:"
                            }
                            .to_string(),
                        ),
                        detail,
                    ],
                ),
                d::btn_icon("btn xs ghost", IconKind::Close, 13, "Dismiss", move || {
                    orphan_scan_report.set(None);
                }),
            ],
        )
    }));

    // Dry-Run Purge Callout
    let dry_purge_callout = d::dyn_v_boxed(Box::new(move || {
        let Some(rep) = orphan_dry_purge_out.get() else {
            return d::empty();
        };
        let expired = arr_field(&rep, &["skipped"]).len();
        d::el(
            "ops-callout info",
            vec![
                d::span_t(
                    "f-260",
                    crate::api::fmt_wrap(
                        "Expired files kept for recovery (this check found ",
                        &expired,
                        ").",
                    ),
                ),
                d::btn_icon("btn xs ghost", IconKind::Close, 13, "Dismiss", move || {
                    orphan_dry_purge_out.set(None);
                }),
            ],
        )
    }));

    let body = d::dyn_v_boxed(Box::new(move || {
        let raw = orphans_val.get();
        let items = arr_field(&raw, &["items", "orphans"]).to_vec();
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

        // Detected Orphans Table
        let det_len = detected.len();
        let detected_body = if detected.is_empty() {
            if !audit_orphan_paths.is_empty() {
                d::el(
                    "ops-callout info",
                    vec![d::span_t(
                        "",
                        crate::api::fmt_wrap("Audit noted ", &(audit_orphan_paths.len()), " unlinked file(s) in download roots. Click Scan Orphans above to inspect inodes and enable staging."),
                    )],
                )
            } else {
                d::empty_state(
                    "No detected orphan files",
                    "Click Scan Orphans to scan download roots with fail-closed inode protection.",
                )
            }
        } else {
            let rows: Vec<AnyView> = detected
                .into_iter()
                .map(|o| {
                    let id = s_field(&o, &["id"]).to_string();
                    let path = s_field(&o, &["original_path", "path"]).to_string();
                    let sz = fmt_bytes(i_field(&o, &["size_bytes", "size"]).max(0) as u64);
                    let nlink = i_field(&o, &["nlink_at_scan", "nlink"]).max(1);
                    let seen = s_field(&o, &["first_seen_at", "modified_at", "updated_at"]);
                    d::tr_cells(vec![
                        d::td_v("mono", d::sensitive(path)),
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
                            d::btn(
                                "btn xs warning",
                                "Review staging",
                                Box::new(move || {
                                    app.danger_confirm.set(Some(DangerConfirmReq {
                                        title: "Move this file to .RecycleBin?".into(),
                                        subtitle: crate::api::fmt_pre("Orphan ID ", &id),
                                        blast_summary: "Guardian will check this file again before moving it. You can restore it from .RecycleBin.".into(),
                                        confirm_label: "Stage file".into(),
                                        ack_label: None,
                                        endpoint: "/api/v1/guardian/orphans/stage".into(),
                                        method: "POST".into(),
                                        payload: json!({ "ids": [id.clone()], "dry_run": false }),
                                        on_done_msg: "File staged in .RecycleBin".into(),
                                    }));
                                }),
                            ),
                        ),
                    ])
                })
                .collect();
            d::table_wrap(
                &[
                    "Original Path",
                    "Size",
                    "Disk Links",
                    "First Seen",
                    "Action",
                ],
                "scroll-md",
                rows,
            )
        };

        let detected_box = d::el(
            "subbox stack",
            vec![
                d::el(
                    "row",
                    vec![
                        d::strong_cls(
                            "fs-sm",
                            crate::api::fmt_wrap("Detected Orphan Files (", &(det_len), ")"),
                        ),
                        d::span_t(
                            "field-hint",
                            "Files on disk unreferenced by transfers, library, or cross-seeds"
                                .to_string(),
                        ),
                    ],
                ),
                detected_body,
            ],
        );

        // Staged .RecycleBin Table
        let stg_len = staged.len();
        let staged_body = if staged.is_empty() {
            d::empty_state(
                "No files staged in .RecycleBin",
                "Staged files remain available for restoration after their retention period.",
            )
        } else {
            let rows: Vec<AnyView> = staged
                .into_iter()
                .map(|o| {
                    let id = s_field(&o, &["id"]).to_string();
                    let id_act = id.clone();
                    let id_cmp = id;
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

        let staged_box = d::el(
            "subbox stack",
            vec![
                d::el(
                    "row",
                    vec![
                        d::strong_cls("fs-sm", crate::api::fmt_wrap(".RecycleBin Staged Files (", &(stg_len), ")")),
                        d::span_t(
                            "field-hint",
                            "Reversible staging — click Restore to move a file back to its original path"
                                .to_string(),
                        ),
                    ],
                ),
                staged_body,
            ],
        );

        let mut stack_kids = vec![detected_box, staged_box];

        // Optional History of Restored/Purged Records
        if !past.is_empty() {
            let past_len = past.len();
            let past_sv = StoredValue::new(past);
            stack_kids.push(d::el(
                "subbox stack",
                vec![
                    d::el(
                        "row",
                        vec![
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
                        ],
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
                                    let sz = fmt_bytes(
                                        i_field(&o, &["size_bytes", "size"]).max(0) as u64
                                    );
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
                ],
            ));
        }

        stack_kids.push(d::raw_json(raw, "Inspect raw orphans JSON"));
        d::el("stack", stack_kids)
    }));

    d::el(
        "stack",
        vec![d::el(
            "card",
            vec![head, scan_callout, dry_purge_callout, body],
        )],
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

    let sync_card_head = d::el(
        "card-head",
        vec![
            d::el(
                "",
                vec![
                    d::div_t("card-title", "BTN Account & H&R Live Sync".to_string()),
                    d::div_t(
                        "card-sub",
                        "Quota-guarded JSON-RPC sync (150/hr budget, zero HTML crawling)"
                            .to_string(),
                    ),
                ],
            ),
            d::el(
                "ops-action-bar",
                vec![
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
                ],
            ),
        ],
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
            kids.push(d::el(
                "ops-callout info",
                vec![d::span_t(
                    "",
                    "Configure secret `btn.api_key` in Settings → Secrets Vault to enable quota-guarded BTN H&R monitoring and intel feeds."
                        .to_string(),
                )],
            ));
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

        kids.push(d::el(
            "kpi-grid sensitive-text",
            vec![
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
            ],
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

        let mut head_left = vec![d::strong_cls("fs-sm", "BTN Site Intel".to_string())];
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
            view! {
                <button
                    type="button"
                    role="tab"
                    aria-selected=move || if intel_feed_tab.get() == key { "true" } else { "false" }
                    class=move || if intel_feed_tab.get() == key { "seg-btn active" } else { "seg-btn" }
                    on:click=move |_| intel_feed_tab.set(key.to_string())
                >{lbl}</button>
            }
            .into_any()
        })
        .collect();

        let mut box_kids = vec![d::el(
            "row",
            vec![
                d::el("flex wrap", head_left),
                d::el_role(
                    "segmented",
                    "tablist",
                    "BTN intel feeds".to_string(),
                    false,
                    seg_btns,
                ),
            ],
        )];

        if !errors_map.is_empty() {
            let mut err_kids = vec![d::strong_t("Feed Warnings".to_string())];
            for (ek, ev) in errors_map {
                err_kids.push(d::div_t(
                    "field-hint",
                    crate::api::sbuf!(humanize_token(&ek), ": ", ev.as_str().unwrap_or("")),
                ));
            }
            box_kids.push(d::el(
                "ops-callout warn",
                vec![d::el("stack g-4", err_kids)],
            ));
        }

        let feed_body = if active_tab == "inbox" {
            if convs.is_empty() {
                d::div_t(
                    "field-hint",
                    "No BTN inbox conversations returned.".to_string(),
                )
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
                            tags.push(d::status_badge("warn", "Unread".to_string()));
                        }
                        if is_sys {
                            tags.push(d::span_t("badge info", "System Notice".to_string()));
                        }
                        if is_sticky {
                            tags.push(d::span_t("badge", "Sticky".to_string()));
                        }
                        tags.push(d::span_t("field-hint mono", dt));
                        d::el(
                            "ops-job-row",
                            vec![d::el(
                                "row",
                                vec![
                                    d::strong_cls("sensitive-text", subj),
                                    d::el("flex wrap", tags),
                                ],
                            )],
                        )
                    })
                    .collect();
                d::el("ops-scroll-list", rows)
            }
        } else if posts.is_empty() {
            d::div_t("field-hint", "No posts returned for this feed.".to_string())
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
                    let mut row_kids = vec![d::el(
                        "row",
                        vec![
                            d::strong_cls("sensitive-text", title),
                            d::el("flex wrap", meta),
                        ],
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
            let mut stat_kids = vec![d::span_t("field-label", "Class Counts:".to_string())];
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
    let xseed_card = d::el(
        "card",
        vec![
            d::el(
                "card-head",
                vec![d::el(
                    "",
                    vec![
                        d::div_t(
                            "card-title",
                            "Pre-2023 BTN Infohash Cross-Seed Scanner".to_string(),
                        ),
                        d::div_t(
                            "card-sub",
                            "Checks SHA-1 hashes via BTN RPC and flags cross-tracker collisions that require an isolated client"
                                .to_string(),
                        ),
                    ],
                )],
            ),
            d::el(
                "ops-filter-bar",
                vec![
                    d::input_aria(
                        "text",
                        "f-280 maxw-none",
                        "Optional 40-char SHA-1 hashes (comma-separated, leave blank to scan seeding transfers)...",
                        "Infohashes to scan on BTN",
                        btn_xseed_hashes,
                        None,
                    ),
                    d::btn_busy_lbl(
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
                    ),
                ],
            ),
            d::dyn_v_boxed(Box::new(move || {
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
                    d::div_t(
                        "field-hint",
                        "No matching BTN releases found for the queried infohashes.".to_string(),
                    )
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

                d::el(
                    "stack",
                    vec![
                        summary_badges,
                        hits_view,
                        d::raw_json(out, "Inspect raw cross-seed scan JSON"),
                    ],
                )
            })),
        ],
    );

    d::el(
        "stack",
        vec![
            d::el("card", vec![sync_card_head, account_summary, intel_panel]),
            xseed_card,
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
        return d::span_t("field-hint", "—".to_string());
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

fn parse_non_neg_f64(raw: &str, default: f64) -> Result<f64, &'static str> {
    let s = raw.trim();
    if s.is_empty() {
        return Ok(default);
    }
    let val = s
        .parse::<f64>()
        .map_err(|_| "Enter a valid non-negative number")?;
    if !val.is_finite() || val < 0.0 {
        return Err("Numeric thresholds must be >= 0");
    }
    Ok(val)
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
