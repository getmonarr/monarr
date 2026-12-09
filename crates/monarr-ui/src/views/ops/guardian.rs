use crate::api::{
    arr_field, b_field, cap_first_lower_rest_ascii, f_field, fmt_bytes, fmt_fixed0, fmt_fixed1,
    fmt_fixed2, format_local_time_parts, i_field, s_field, short_iso_time, spawn_req_cb,
    spawn_req_res, url_encode,
};
use crate::components::dom::{self as d, IconKind};
use crate::json_lite::{json, Value};
use crate::state::{AppState, DangerConfirmReq};
use leptos::prelude::*;
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use wasm_bindgen::JsValue;

// ---------------------------------------------------------------------------
// Minimal non-generic leaf helpers for attributes not covered by shared kits
// ---------------------------------------------------------------------------

fn tab_btn_kids(
    selected: Box<dyn Fn() -> bool + Send + Sync>,
    on_click: Box<dyn Fn()>,
    kids: Vec<AnyView>,
) -> AnyView {
    let sel = Arc::new(selected);
    let s1 = sel.clone();
    view! {
        <button
            class=move || if sel() { "seg-btn active if-c g-6" } else { "seg-btn if-c g-6" }
            type="button"
            role="tab"
            aria-selected=move || if s1() { "true" } else { "false" }
            on:click=move |_| on_click()
        >{kids}</button>
    }
    .into_any()
}

fn btn_expanded_kids(
    cls: &'static str,
    expanded: Box<dyn Fn() -> bool + Send + Sync>,
    on_click: Box<dyn Fn()>,
    kids: Vec<AnyView>,
) -> AnyView {
    view! {
        <button
            class=cls
            type="button"
            aria-expanded=move || if expanded() { "true" } else { "false" }
            on:click=move |_| on_click()
        >{kids}</button>
    }
    .into_any()
}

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

    let sub = d::sig_str("audit"); // audit | rules | orphans | btn
    let audit = d::sig_null();
    let history = d::sig_vals();
    let rules_val = d::sig_null();
    let orphans_val = d::sig_null();
    let btn_account = d::sig_null();
    let refreshing = d::sig_bool(false);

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

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let _ = refreshing.try_set(true);
        let remaining = Arc::new(AtomicU8::new(5));

        let done_one = move |rem: &Arc<AtomicU8>| {
            if rem.fetch_sub(1, Ordering::AcqRel) == 1 {
                let _ = refreshing.try_set(false);
            }
        };

        {
            let rem = Arc::clone(&remaining);
            spawn_req_res(
                "GET",
                "/api/v1/guardian/audit".to_string(),
                None,
                Box::new(move |res| {
                    if let Ok(v) = res {
                        let valid_hashes: BTreeSet<String> = collect_proposals(&v)
                            .iter()
                            .map(|p| s_field(p, &["info_hash", "hash"]).to_ascii_lowercase())
                            .filter(|h| !h.is_empty())
                            .collect();
                        let _ = selected_prunes.try_update(|sel| {
                            sel.retain(|h| valid_hashes.contains(&h.to_ascii_lowercase()));
                        });
                        let _ = audit.try_set(v);
                    }
                    done_one(&rem);
                }),
            );
        }
        {
            let rem = Arc::clone(&remaining);
            spawn_req_res(
                "GET",
                "/api/v1/guardian/history".to_string(),
                None,
                Box::new(move |res| {
                    if let Ok(v) = res {
                        let _ = history
                            .try_set(arr_field(&v, &["entries", "history", "items"]).to_vec());
                    }
                    done_one(&rem);
                }),
            );
        }
        {
            let rem = Arc::clone(&remaining);
            spawn_req_res(
                "GET",
                "/api/v1/guardian/rules".to_string(),
                None,
                Box::new(move |res| {
                    if let Ok(v) = res {
                        let _ = rules_val.try_set(v);
                    }
                    done_one(&rem);
                }),
            );
        }
        {
            let rem = Arc::clone(&remaining);
            spawn_req_res(
                "GET",
                "/api/v1/guardian/orphans?limit=500".to_string(),
                None,
                Box::new(move |res| {
                    if let Ok(v) = res {
                        let _ = orphans_val.try_set(v);
                    }
                    done_one(&rem);
                }),
            );
        }
        {
            let rem = Arc::clone(&remaining);
            spawn_req_res(
                "GET",
                "/api/v1/guardian/btn-account".to_string(),
                None,
                Box::new(move |res| {
                    if let Ok(v) = res {
                        let _ = btn_account.try_set(v);
                    }
                    done_one(&rem);
                }),
            );
        }
    });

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
            (
                "audit",
                "Audit & Prune",
                eligible_cnt,
                if eligible_cnt > 0 {
                    "badge warn mono"
                } else {
                    "badge mono"
                },
            ),
            ("rules", "Share Limits & Rules", rules_cnt, "badge mono"),
            (
                "orphans",
                "Orphans & RecycleBin",
                orphan_cnt,
                if orphan_cnt > 0 {
                    "badge warn mono"
                } else {
                    "badge mono"
                },
            ),
            (
                "btn",
                "BTN Sync & Intel",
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
            tab_btn_kids(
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
        let disp = if gen_raw.is_empty() {
            "Pending".to_string()
        } else {
            let short = short_iso_time(gen_raw);
            if short.is_empty() {
                "Pending".to_string()
            } else {
                short
            }
        };
        let (_, _, tip) = format_local_time_parts(gen_raw);
        d::span_t_title(
            "field-hint mono",
            tip,
            crate::api::fmt_pre("Last audited: ", &(disp)),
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
        "rules" => rules_tab(app, rules_val),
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
        "page-wrap",
        vec![
            d::el(
                "ops-header-bar",
                vec![
                    d::el_role(
                        "segmented",
                        "tablist",
                        "Guardian sections".to_string(),
                        false,
                        vec![tabs],
                    ),
                    d::el("ops-action-bar", vec![last_audited, refresh_btn]),
                ],
            ),
            body,
        ],
    )
}

fn audit_prune_tab(app: AppState, st: AuditTabState) -> AnyView {
    let AuditTabState {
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
    } = st;

    // 3-Step Safety Workflow Strip
    let step1 = d::el_cls_dyn(
        move || {
            if inode_scanned.get() {
                "ops-step done"
            } else {
                "ops-step"
            }
        },
        vec![
            d::div_t("ops-step-num", "1".to_string()),
            d::el(
                "ops-step-body",
                vec![
                    d::strong_cls("ops-step-title", "Scan Disk Inodes".to_string()),
                    d::span_t(
                        "",
                        "Verifies hardlink counts (nlink > 1) so shared library & cross-seed files stay protected."
                            .to_string(),
                    ),
                    d::el(
                        "mt-4",
                        vec![d::btn_busy_lbl(
                            "btn sm",
                            "Scan Disk Inodes",
                            "Scanning...",
                            Box::new(move || scanning.get()),
                            Box::new(move || {
                                spawn_req_cb(
                                    app,
                                    "POST",
                                    "/api/v1/storage/scan".to_string(),
                                    Some(json!({})),
                                    Some(scanning),
                                    "Inode scan failed",
                                    Box::new(move |_| {
                                        let _ = inode_scanned.try_set(true);
                                        app.toast("ok", "Disk inode scan complete");
                                        app.trigger_refresh();
                                    }),
                                );
                            }),
                        )],
                    ),
                ],
            ),
        ],
    );

    let step2 = d::el_cls_dyn(
        move || {
            if dry_run_result.get().is_some() {
                "ops-step done"
            } else if inode_scanned.get() {
                "ops-step active"
            } else {
                "ops-step"
            }
        },
        vec![
            d::div_t("ops-step-num", "2".to_string()),
            d::el(
                "ops-step-body",
                vec![
                    d::strong_cls("ops-step-title", "Preview Prune (Dry-Run)".to_string()),
                    d::span_t(
                        "",
                        "Safely simulates removals using your chosen delete policy without deleting anything."
                            .to_string(),
                    ),
                    d::el(
                        "mt-4",
                        vec![d::btn_busy_lbl(
                            "btn sm primary",
                            "Preview Prune (Dry-Run)",
                            "Simulating...",
                            Box::new(move || dry_running.get()),
                            Box::new(move || {
                                let pol = delete_policy.get_untracked();
                                spawn_req_cb(
                                    app,
                                    "POST",
                                    "/api/v1/guardian/prune".to_string(),
                                    Some(json!({ "dry_run": true, "delete_policy": pol })),
                                    Some(dry_running),
                                    "Dry-run prune failed",
                                    Box::new(move |v| {
                                        let cnt = arr_field(&v, &["pruned", "items"]).len();
                                        let _ = dry_run_result.try_set(Some(v));
                                        app.toast(
                                            "ok",
                                            crate::api::fmt_wrap("Dry-run complete: ", &(cnt), " transfer(s) eligible"),
                                        );
                                        app.trigger_refresh();
                                    }),
                                );
                            }),
                        )],
                    ),
                ],
            ),
        ],
    );

    let step3 = d::el_cls_dyn(
        move || {
            let has_sel = !selected_prunes.get().is_empty();
            let has_props = !collect_proposals(&audit.get()).is_empty();
            if has_sel {
                "ops-step warn"
            } else if has_props {
                "ops-step active"
            } else {
                "ops-step"
            }
        },
        vec![
            d::div_t("ops-step-num", "3".to_string()),
            d::el(
                "ops-step-body",
                vec![
                    d::strong_cls("ops-step-title", "Review & Approve Selected".to_string()),
                    d::span_t(
                        "",
                        "Select eligible rows below and confirm in the 2-phase approval modal. Nothing is auto-deleted."
                            .to_string(),
                    ),
                    d::el(
                        "field-hint mt-4",
                        vec![d::dyn_v_boxed(Box::new(move || {
                            let sel_cnt = selected_prunes.get().len();
                            let prop_cnt = collect_proposals(&audit.get()).len();
                            if sel_cnt > 0 {
                                crate::api::sbuf!(sel_cnt, " of ", prop_cnt, " eligible transfer(s) selected for approval")
                            } else if prop_cnt > 0 {
                                crate::api::fmt_suf(&(prop_cnt), " eligible transfer(s) awaiting manual selection")
                            } else {
                                "0 eligible proposals pending".to_string()
                            }
                            .into_any()
                        }))],
                    ),
                ],
            ),
        ],
    );

    let workflow_strip = d::el("ops-workflow-strip", vec![step1, step2, step3]);

    // Dismissible Dry-Run Preview Callout
    let dry_run_callout = d::dyn_v_boxed(Box::new(move || {
        let Some(res) = dry_run_result.get() else {
            return d::empty();
        };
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
            "ops-callout ok"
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
                "Select Eligible in Proposals",
                Box::new(move || {
                    let n = to_select.len();
                    selected_prunes.update(|s| {
                        for h in &to_select {
                            s.insert(h.clone());
                        }
                    });
                    app.toast(
                        "ok",
                        crate::api::fmt_wrap(
                            "Selected ",
                            &(n),
                            " eligible transfer(s) in Proposals",
                        ),
                    );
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
                            crate::api::fmt_wrap(
                                "Dry-Run Preview: ",
                                &(would_count),
                                " transfer(s) would be pruned",
                            )
                        } else {
                            "Dry-Run Preview: All audited transfers are protected".to_string()
                        }),
                        d::span_t(
                            "badge info mono",
                            crate::api::fmt_pre("Evaluated: ", &(evaluated)),
                        ),
                        d::span_t(
                            if would_count > 0 {
                                "badge warn mono"
                            } else {
                                "badge ok mono"
                            },
                            crate::api::fmt_pre("Would Prune: ", &(would_count)),
                        ),
                        d::span_t(
                            "badge mono",
                            crate::api::fmt_pre("Skipped: ", &(skipped_list.len())),
                        ),
                        d::span_t("badge", crate::api::fmt_pre("Policy: ", &(policy_used))),
                    ],
                ),
                d::el("ops-action-bar", action_btns),
            ],
        );

        let items_view = if items.is_empty() {
            d::div_t(
                "field-hint",
                "No transfers met prune criteria under active HnR, bonus-point, tag, and hardlink safety rules."
                    .to_string(),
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
                    let (is_shared, links_lbl) = format_disk_links(&it);
                    let pol_lbl = humanize_delete_policy(s_field(&it, &["policy_used"]));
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
                        d::td_v(
                            "mono",
                            d::span_t(if is_shared { "badge accent" } else { "badge" }, links_lbl),
                        ),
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
                    "Disk Links",
                    "Policy",
                    "Explanation",
                ],
                "scroll-sm",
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

    // 4-Card KPI Strip + Proposals + Ledger + Activity Log
    let main_body = d::dyn_v_boxed(Box::new(move || {
        let a = audit.get();
        let entries = arr_field(&a, &["entries", "items", "transfers"]).to_vec();
        let proposals = collect_proposals(&a);

        let total_transfers = {
            let t = i_field(&a, &["total_transfers"]).max(0) as usize;
            if t > 0 {
                t
            } else {
                entries.len()
            }
        };
        let hnr_cnt = i_field(&a, &["protected_hnr_count"]).max(0);
        let bonus_cnt = i_field(&a, &["protected_bonus_count"]).max(0);
        let tag_cnt = i_field(&a, &["protected_tag_count"]).max(0);
        let hl_cnt = i_field(&a, &["protected_hardlink_count"]).max(0);
        let prot_total = hnr_cnt + bonus_cnt + tag_cnt + hl_cnt;

        let elig_cnt = i_field(&a, &["eligible_prune_count"]).max(0) as usize;
        let unreg_cnt = i_field(&a, &["unregistered_count"]).max(0) as usize;
        let kpi_eligible = if elig_cnt + unreg_cnt > 0 {
            elig_cnt + unreg_cnt
        } else {
            proposals.len()
        };
        let pending_reannounce = i_field(&a, &["pending_reannounce_count"]).max(0);
        let active_dl = i_field(&a, &["active_downloading_count"]).max(0);
        let orphan_files_cnt = arr_field(&a, &["orphan_files"]).len();

        let proposal_hashes: Vec<String> = proposals
            .iter()
            .map(|p| s_field(p, &["info_hash", "hash"]).to_string())
            .filter(|h| !h.is_empty())
            .collect();
        let all_hashes_for_chk = proposal_hashes.clone();
        let all_hashes_for_toggle = proposal_hashes.clone();
        let all_hashes_for_prune = proposal_hashes;
        let proposals_for_sel = StoredValue::new(proposals.clone());
        let proposals_for_all = StoredValue::new(proposals.clone());
        let prop_count = proposals.len();

        let q = search.get().trim().to_ascii_lowercase();
        let chip = cls_filter.get();
        let matching_entries: Vec<Value> = entries
            .into_iter()
            .filter(|e| {
                let cls_key = normalize_cls_key(s_field(e, &["classification", "status"]));
                let chip_ok = match chip.as_str() {
                    "eligible" => matches!(cls_key, "eligible_for_prune" | "unregistered"),
                    "hnr" => cls_key == "protected_hnr",
                    "bonus" => cls_key == "protected_bonus",
                    "tag" => cls_key == "protected_tag",
                    "hardlink" => cls_key == "protected_hardlink",
                    "active" => matches!(cls_key, "active_downloading" | "pending_reannounce"),
                    _ => true,
                };
                if !chip_ok {
                    return false;
                }
                if q.is_empty() {
                    return true;
                }
                let (_, _, badge_lbl) =
                    classification_badge(s_field(e, &["classification", "status"]));
                crate::api::sbuf!(
                    s_field(e, &["name", "release"]),
                    " ",
                    s_field(e, &["tracker_domain", "tracker"]),
                    " ",
                    s_field(e, &["classification", "status"]),
                    " ",
                    badge_lbl,
                    " ",
                    s_field(e, &["reason", "recommended_action", "action"])
                )
                .to_ascii_lowercase()
                .contains(&q)
            })
            .collect();

        let matching_len = matching_entries.len();
        let limit_rows = if show_all_ledger.get() {
            matching_len
        } else {
            200
        };
        let displayed_entries: Vec<Value> = matching_entries.into_iter().take(limit_rows).collect();
        let displayed_len = displayed_entries.len();

        let mut name_by_hash: HashMap<String, String> = HashMap::new();
        for e in arr_field(&a, &["entries", "items", "transfers"]) {
            let ih = s_field(e, &["info_hash", "hash"])
                .trim()
                .to_ascii_lowercase();
            let nm = s_field(e, &["name", "release"]).trim();
            if !ih.is_empty() && !nm.is_empty() {
                name_by_hash.insert(ih, nm.to_string());
            }
        }

        let kpis = d::el(
            "kpi-grid",
            vec![
                d::kpi_card(
                    "Audited Transfers",
                    total_transfers.to_string(),
                    crate::api::sbuf!(
                        active_dl,
                        " downloading · ",
                        pending_reannounce,
                        " pending reannounce"
                    ),
                ),
                d::kpi_tone(
                    "Protected",
                    prot_total.to_string(),
                    crate::api::sbuf!(
                        hnr_cnt,
                        " HnR · ",
                        bonus_cnt,
                        " Bonus · ",
                        tag_cnt,
                        " Tag · ",
                        hl_cnt,
                        " Hardlink"
                    ),
                    "ok",
                ),
                d::kpi_tone(
                    "Eligible to Prune",
                    kpi_eligible.to_string(),
                    crate::api::sbuf!(elig_cnt, " limit met · ", unreg_cnt, " unregistered"),
                    if kpi_eligible > 0 { "warn" } else { "" },
                ),
                d::kpi_tone(
                    "Orphan Files",
                    orphan_files_cnt.to_string(),
                    if orphan_files_cnt > 0 {
                        "Unlinked files in download roots".to_string()
                    } else {
                        "Download roots clean".to_string()
                    },
                    if orphan_files_cnt > 0 { "warn" } else { "" },
                ),
            ],
        );

        // Pending Prune Proposals Card
        let mut prop_actions = vec![
            d::select_static(
                "input-sm maxw-full mw-0",
                "Delete policy",
                delete_policy,
                &[
                    (
                        "safe_hardlink",
                        "Safe Hardlink — delete unshared files, keep library links",
                    ),
                    (
                        "torrent_only",
                        "Torrent Entry Only — keep all files on disk",
                    ),
                ],
            ),
            d::btn_dyn(
                || "btn sm primary",
                move || selected_prunes.get().is_empty(),
                move || {
                    crate::api::fmt_wrap("Approve Selected (", &(selected_prunes.get().len()), ")")
                },
                move || {
                    let hashes: Vec<String> = selected_prunes.get_untracked().into_iter().collect();
                    if hashes.is_empty() {
                        return;
                    }
                    let pol = delete_policy.get_untracked();
                    let cnt = hashes.len();
                    let props = proposals_for_sel.get_value();
                    open_prune_confirm(
                        app,
                        hashes,
                        pol,
                        &props,
                        hl_cnt,
                        crate::api::fmt_wrap("Approve ", &(cnt), " Prune Proposal(s)"),
                    );
                },
            ),
        ];

        if prop_count > 0 {
            let hashes = all_hashes_for_prune;
            prop_actions.push(d::btn_s(
                "btn sm danger",
                crate::api::fmt_wrap("Prune All Eligible (", &(prop_count), ")"),
                move || {
                    if hashes.is_empty() {
                        return;
                    }
                    let pol = delete_policy.get_untracked();
                    let cnt = hashes.len();
                    let props = proposals_for_all.get_value();
                    open_prune_confirm(
                        app,
                        hashes.clone(),
                        pol,
                        &props,
                        hl_cnt,
                        crate::api::fmt_wrap("Prune All Eligible (", &(cnt), ")"),
                    );
                },
            ));
        }

        let prop_body = if proposals.is_empty() {
            d::empty_state(
                "No transfers eligible for pruning",
                "All audited transfers are protected by HnR, bonus-point, tag, or hardlink rules.",
            )
        } else {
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
            let ths = vec![
                d::th_cell("w-40", "", select_all_chk),
                d::th_cell("", "", "Release".into_any()),
                d::th_cell("", "", "Tracker".into_any()),
                d::th_cell("", "", "Status".into_any()),
                d::th_cell("", "", "Seed Time".into_any()),
                d::th_cell("", "", "Ratio".into_any()),
                d::th_cell(
                    "",
                    "Inode link count (nlink). >1 shared links remain protected under Safe Hardlink.",
                    "Disk Links".into_any(),
                ),
                d::th_cell("", "", "Reason".into_any()),
            ];
            let rows: Vec<AnyView> = proposals
                .into_iter()
                .map(|p| {
                    let h = s_field(&p, &["info_hash", "hash"]).to_string();
                    let h_chk = h.clone();
                    let h_row = h.clone();
                    let rel = s_field(&p, &["name", "release"]).to_string();
                    let trk = s_field(&p, &["tracker_domain", "tracker"]).to_string();
                    let (cls_tone, cls_icon, cls_lbl) =
                        classification_badge(s_field(&p, &["classification", "status"]));
                    let seed_lbl = format_seed_hours(f_field(&p, &["seed_time_hours"]));
                    let ratio_lbl = fmt_fixed2(f_field(&p, &["ratio"]));
                    let (is_shared, links_lbl) = format_disk_links(&p);
                    let reason = s_field(&p, &["reason", "explanation"]).to_string();

                    let row_chk = d::checkbox_aria(
                        crate::api::fmt_pre("Select ", &(if rel.is_empty() { &h } else { &rel })),
                        Box::new(move || selected_prunes.get().contains(&h)),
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

                    tr_cls_dyn(
                        Box::new(move || {
                            if selected_prunes.get().contains(&h_row) {
                                "row-selected"
                            } else {
                                ""
                            }
                        }),
                        vec![
                            d::td_v("", row_chk),
                            d::td_v("", d::sensitive(rel)),
                            d::td_t(
                                "sensitive-text",
                                if trk.is_empty() {
                                    "—".to_string()
                                } else {
                                    trk
                                },
                            ),
                            d::td_v("", d::badge_icon(cls_tone, cls_lbl, cls_icon)),
                            d::td_t("mono", seed_lbl),
                            d::td_t("mono sensitive-text", ratio_lbl),
                            d::td_v(
                                "mono",
                                d::span_t(
                                    if is_shared { "badge accent" } else { "badge" },
                                    links_lbl,
                                ),
                            ),
                            d::td_t("field-hint", reason),
                        ],
                    )
                })
                .collect();
            d::table_custom(ths, "scroll-md", rows)
        };

        let proposals_card = d::el(
            "card",
            vec![
                d::el(
                    "card-head",
                    vec![
                        d::el(
                            "",
                            vec![
                                d::div_t(
                                    "card-title",
                                    crate::api::fmt_wrap(
                                        "Pending Prune Proposals (",
                                        &(prop_count),
                                        ")",
                                    ),
                                ),
                                d::div_t(
                                    "card-sub",
                                    "Monarr never auto-deletes without explicit approval"
                                        .to_string(),
                                ),
                            ],
                        ),
                        d::el("ops-action-bar", prop_actions),
                    ],
                ),
                prop_body,
            ],
        );

        // HnR Guardian & Inode Safety Ledger Table
        let mut ledger_head_kids = vec![d::el(
            "",
            vec![
                d::div_t(
                    "card-title",
                    "HnR Guardian & Inode Safety Ledger".to_string(),
                ),
                d::div_t(
                    "card-sub",
                    crate::api::sbuf!(
                        "Showing ",
                        displayed_len,
                        " of ",
                        matching_len,
                        " matching transfers"
                    ),
                ),
            ],
        )];
        if matching_len > 200 {
            ledger_head_kids.push(d::btn_dyn(
                || "btn xs",
                || false,
                move || {
                    if show_all_ledger.get() {
                        "Show Top 200"
                    } else {
                        "Show All"
                    }
                    .to_string()
                },
                move || show_all_ledger.update(|v| *v = !*v),
            ));
        }

        let chip_btns: Vec<AnyView> = [
            ("all", "All"),
            ("eligible", "Eligible / Unregistered"),
            ("hnr", "HnR Protected"),
            ("bonus", "Bonus Permaseed"),
            ("tag", "Protected Tag"),
            ("hardlink", "Hardlink Protected"),
            ("active", "Active"),
        ]
        .into_iter()
        .map(|(key, lbl)| {
            d::chip_btn_dyn(
                Box::new(move || cls_filter.get() == key),
                Box::new(move || lbl.to_string()),
                Box::new(move || cls_filter.set(key.to_string())),
            )
        })
        .collect();

        let filter_bar = d::el(
            "ops-filter-bar",
            vec![
                d::el_role(
                    "chip-bar",
                    "group",
                    "Filter transfers by classification".to_string(),
                    false,
                    chip_btns,
                ),
                d::input_aria(
                    "search",
                    "input-sm",
                    "Filter release, tracker, or reason...",
                    "Filter transfers",
                    search,
                    None,
                ),
            ],
        );

        let ledger_body = if displayed_entries.is_empty() {
            d::empty_state(
                "No matching transfers",
                "Adjust the classification chip or search filter above.",
            )
        } else {
            let ths = vec![
                d::th_cell("", "", "Release".into_any()),
                d::th_cell("", "", "Tracker".into_any()),
                d::th_cell("", "", "Classification".into_any()),
                d::th_cell("", "", "Seed Time".into_any()),
                d::th_cell("", "", "Ratio".into_any()),
                d::th_cell(
                    "",
                    "Inode link count (nlink). Transfers with >1 shared links remain protected under Safe Hardlink so library files stay intact.",
                    "Disk Links".into_any(),
                ),
                d::th_cell("", "", "Action / Reason".into_any()),
            ];
            let rows: Vec<AnyView> = displayed_entries
                .into_iter()
                .map(|e| {
                    let rel = s_field(&e, &["name", "release"]).to_string();
                    let trk = s_field(&e, &["tracker_domain", "tracker"]).to_string();
                    let (tone, icon, cls_lbl) =
                        classification_badge(s_field(&e, &["classification", "status"]));
                    let seed_lbl = format_seed_hours(f_field(&e, &["seed_time_hours"]));
                    let ratio_lbl = fmt_fixed2(f_field(&e, &["ratio"]));
                    let (is_shared, links_lbl) = format_disk_links(&e);
                    let rec_act =
                        humanize_recommended_action(s_field(&e, &["recommended_action", "action"]));
                    let reason = s_field(&e, &["reason"]).to_string();

                    let mut act_kids = Vec::new();
                    if !rec_act.is_empty() && rec_act != "—" {
                        act_kids.push(d::span_t("fw-600 fs-xs fg-1", rec_act));
                    }
                    if !reason.is_empty() {
                        act_kids.push(d::span_t("field-hint", reason));
                    }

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
                        d::td_v("", d::badge_icon(tone, cls_lbl, icon)),
                        d::td_t("mono", seed_lbl),
                        d::td_t("mono sensitive-text", ratio_lbl),
                        d::td_v(
                            "mono",
                            d::span_t(if is_shared { "badge accent" } else { "badge" }, links_lbl),
                        ),
                        d::td_v("", d::el("stack g-2", act_kids)),
                    ])
                })
                .collect();
            d::table_custom(ths, "scroll-lg", rows)
        };

        let ledger_card = d::el(
            "card",
            vec![
                d::el("card-head", ledger_head_kids),
                filter_bar,
                ledger_body,
            ],
        );

        // Pruning & Audit Activity Log
        let history_card = d::el(
            "card",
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
                                Some(nm) => d::span_t_title("sensitive-text", ih, nm),
                                None => {
                                    let short = short_hash_label(&ih);
                                    d::span_t_title("mono sensitive-text", ih, short)
                                }
                            };

                            d::tr_cells(vec![
                                d::td_v("", time_cell(ts_raw)),
                                d::td_v("", d::badge_icon(act_tone, act_lbl, act_icon)),
                                d::td_v("", rel_cell),
                                d::td_t("field-hint", reason),
                            ])
                        })
                        .collect();
                    d::table_wrap(&["Time", "Action", "Release", "Reason"], "scroll-sm", trs)
                })),
            ],
        );

        d::el(
            "stack",
            vec![kpis, proposals_card, ledger_card, history_card],
        )
    }));

    d::el("stack", vec![workflow_strip, dry_run_callout, main_body])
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
                    d::div_t(
                        "card-title",
                        "Guardian Tracker Share Limits & Rules".to_string(),
                    ),
                    d::div_t(
                        "card-sub",
                        "Enforces private tracker HnR windows, bonus-point permaseed locks, and cleanup thresholds"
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
                    btn_expanded_kids(
                        "btn sm primary",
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
                                            let prio = f_priority
                                                .get_untracked()
                                                .trim()
                                                .parse::<i32>()
                                                .unwrap_or(10);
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
                                            let min_mins = sl_min_seed_mins
                                                .get_untracked()
                                                .trim()
                                                .parse::<i64>()
                                                .unwrap_or(1440)
                                                .max(0);
                                            let max_mins: Option<i64> = {
                                                let t = sl_max_seed_mins.get_untracked();
                                                let s = t.trim();
                                                if s.is_empty() {
                                                    None
                                                } else {
                                                    s.parse::<i64>().ok().filter(|v| *v >= 0)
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
                                                "priority": f_priority.get_untracked().trim().parse::<i32>().unwrap_or(10),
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

                    let mut sub_row =
                        vec![d::span_t("field-hint mono sensitive-text", domain.clone())];
                    if !tag.is_empty() {
                        sub_row.push(d::span_t("badge mono", tag));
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
                                            spawn_req_cb(
                                                app,
                                                "POST",
                                                "/api/v1/guardian/rules/tracker".to_string(),
                                                Some(updated),
                                                None,
                                                "Update rule failed",
                                                Box::new(move |_| {
                                                    app.toast(
                                                        "ok",
                                                        if enabled {
                                                            "Rule paused"
                                                        } else {
                                                            "Rule enabled"
                                                        },
                                                    );
                                                    app.trigger_refresh();
                                                }),
                                            );
                                        }),
                                    ),
                                    d::btn(
                                        "btn xs danger",
                                        "Delete",
                                        Box::new(move || {
                                            spawn_req_cb(
                                                app,
                                                "DELETE",
                                                crate::api::fmt_pre(
                                                    "/api/v1/guardian/rules/tracker/",
                                                    &(url_encode(&id_del)),
                                                ),
                                                None,
                                                None,
                                                "Delete rule failed",
                                                Box::new(move |_| {
                                                    app.toast("ok", "Tracker rule deleted");
                                                    app.trigger_refresh();
                                                }),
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
                                    spawn_req_cb(
                                        app,
                                        "DELETE",
                                        crate::api::fmt_pre(
                                            "/api/v1/guardian/rules/share_limit/",
                                            &(url_encode(&id_del)),
                                        ),
                                        None,
                                        None,
                                        "Delete share limit failed",
                                        Box::new(move |_| {
                                            app.toast("ok", "Share limit rule deleted");
                                            app.trigger_refresh();
                                        }),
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

                    d::tr_cells(vec![
                        d::td_v("", d::strong_t(name)),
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
                                    spawn_req_cb(
                                        app,
                                        "DELETE",
                                        crate::api::fmt_pre(
                                            "/api/v1/guardian/rules/automation/",
                                            &(url_encode(&id_del)),
                                        ),
                                        None,
                                        None,
                                        "Delete automation rule failed",
                                        Box::new(move |_| {
                                            app.toast("ok", "Automation rule deleted");
                                            app.trigger_refresh();
                                        }),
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
    let staging_id = RwSignal::new(Option::<String>::None);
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
                        "Unlinked files (nlink ≤ 1) in download roots are staged safely to .RecycleBin before TTL expiry purge"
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
                        "Preview Expired Purge",
                        "Checking...",
                        Box::new(move || purging_dry.get()),
                        Box::new(move || {
                            spawn_req_cb(
                                app,
                                "POST",
                                "/api/v1/guardian/orphans/purge".to_string(),
                                Some(json!({ "dry_run": true })),
                                Some(purging_dry),
                                "Dry-run purge failed",
                                Box::new(move |v| {
                                    let cnt = arr_field(&v, &["purged"]).len();
                                    let _ = orphan_dry_purge_out.try_set(Some(v));
                                    app.toast(
                                        "ok",
                                        crate::api::fmt_wrap("Dry-run purge: ", &(cnt), " expired file(s) ready"),
                                    );
                                }),
                            );
                        }),
                    ),
                    d::btn(
                        "btn sm danger",
                        "Purge .RecycleBin",
                        Box::new(move || {
                            let items =
                                arr_field(&orphans_val.get_untracked(), &["items", "orphans"])
                                    .to_vec();
                            let staged_cnt = items
                                .iter()
                                .filter(|o| s_field(o, &["state"]).eq_ignore_ascii_case("staged"))
                                .count();
                            app.danger_confirm.set(Some(DangerConfirmReq {
                                title: "Purge Expired .RecycleBin Files".to_string(),
                                subtitle: crate::api::fmt_suf(&(staged_cnt), " file(s) currently staged in .RecycleBin"),
                                blast_summary: "Permanently deletes staged .RecycleBin orphan files whose retention TTL has expired. Each file is re-checked for nlink <= 1 before unlinking.".to_string(),
                                confirm_label: "Purge .RecycleBin".to_string(),
                                ack_label: None,
                                endpoint: "/api/v1/guardian/orphans/purge".to_string(),
                                method: "POST".to_string(),
                                payload: json!({ "dry_run": false }),
                                on_done_msg: "Expired .RecycleBin files purged".to_string(),
                            }));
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
        let purged = arr_field(&rep, &["purged"]).to_vec();
        let skipped = arr_field(&rep, &["skipped"]).len();
        let mut inner = vec![d::el(
            "flex wrap",
            vec![
                d::strong_t("Expired .RecycleBin Purge Preview (Dry-Run):".to_string()),
                d::span_t(
                    "badge mono",
                    crate::api::fmt_pre("Would purge: ", &(purged.len())),
                ),
                d::span_t("badge mono", crate::api::fmt_pre("Skipped: ", &(skipped))),
            ],
        )];
        if !purged.is_empty() {
            inner.push(d::div_t(
                "field-hint mono sensitive-text",
                purged
                    .iter()
                    .filter_map(Value::as_str)
                    .take(5)
                    .collect::<Vec<_>>()
                    .join(" · "),
            ));
        }
        d::el(
            if purged.is_empty() {
                "ops-callout ok"
            } else {
                "ops-callout warn"
            },
            vec![
                d::el("stack f-260 g-4", inner),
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
                    let id_act = id.clone();
                    let id_cmp = id;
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
                            d::btn_busy_lbl(
                                "btn xs warning",
                                "Stage to .RecycleBin",
                                "Staging...",
                                Box::new(move || {
                                    staging_id.get().as_deref() == Some(id_cmp.as_str())
                                }),
                                Box::new(move || {
                                    let oid = id_act.clone();
                                    staging_id.set(Some(oid.clone()));
                                    spawn_req_res(
                                        "POST",
                                        "/api/v1/guardian/orphans/stage".to_string(),
                                        Some(json!({ "ids": [oid], "dry_run": false })),
                                        Box::new(move |res| {
                                            let _ = staging_id.try_set(None);
                                            match res {
                                                Ok(v) => {
                                                    let staged_n = arr_field(&v, &["staged"]).len();
                                                    let skipped_n =
                                                        arr_field(&v, &["skipped"]).len();
                                                    if b_field(&v, &["dry_run"]) {
                                                        app.toast(
                                                            "warn",
                                                            crate::api::sbuf!(
                                                                "Dry-run policy active: ",
                                                                staged_n,
                                                                " would stage, ",
                                                                skipped_n,
                                                                " skipped"
                                                            ),
                                                        );
                                                    } else if staged_n > 0 {
                                                        app.toast(
                                                            "ok",
                                                            crate::api::fmt_wrap(
                                                                "Staged ",
                                                                &(staged_n),
                                                                " file(s) to .RecycleBin",
                                                            ),
                                                        );
                                                        app.trigger_refresh();
                                                    } else {
                                                        let first_skip =
                                                            arr_field(&v, &["skipped"])
                                                                .first()
                                                                .and_then(Value::as_str)
                                                                .unwrap_or(
                                                                    "file protected or skipped",
                                                                );
                                                        app.toast(
                                                            "warn",
                                                            crate::api::fmt_pre(
                                                                "Skipped: ",
                                                                &(first_skip),
                                                            ),
                                                        );
                                                    }
                                                }
                                                Err(e) => app.toast(
                                                    "danger",
                                                    crate::api::fmt_pre("Stage failed: ", &(e)),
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
                "Staged orphans wait here until their retention TTL expires or you restore them.",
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
                    "Purge After",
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
                                    let _ = btn_intel_out.try_set(v);
                                    app.toast("ok", "BTN intel loaded");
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
            "kpi-grid",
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
            d::btn_dyn(
                move || {
                    if intel_feed_tab.get() == key {
                        "seg-btn active"
                    } else {
                        "seg-btn"
                    }
                },
                || false,
                move || lbl.clone(),
                move || intel_feed_tab.set(key.to_string()),
            )
        })
        .collect();

        let mut box_kids = vec![d::el(
            "row",
            vec![d::el("flex wrap", head_left), d::el("segmented", seg_btns)],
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
                        meta.push(d::span_t("badge", author));
                    }
                    if !ts.is_empty() {
                        meta.push(d::span_t("field-hint mono", ts));
                    }
                    let mut row_kids = vec![d::el(
                        "row",
                        vec![d::strong_t(title), d::el("flex wrap", meta)],
                    )];
                    if !excerpt.is_empty() {
                        row_kids.push(d::div_t("field-hint", excerpt));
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
                                d::td_ex("mono", ih, vec![d::sensitive(short_ih)]),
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
            " approved transfer(s) with zero HnR obligations. Effective policy: ",
            policy_desc,
            ".",
            hl_warn
        ),
        confirm_label: crate::api::fmt_wrap("Approve & Prune (", &(cnt), ")"),
        ack_label: None,
        endpoint: "/api/v1/guardian/prune".to_string(),
        method: "POST".to_string(),
        payload: json!({ "dry_run": false, "info_hashes": hashes, "delete_policy": pol }),
        on_done_msg: crate::api::fmt_wrap("Approved ", &(cnt), " prune(s) executed"),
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
        "keep_seeding" => "Keep Seeding".to_string(),
        "keep_tag" => "Protected by Tag".to_string(),
        "keep_bonus" => "Bonus Permaseed".to_string(),
        "remove_torrent_only_or_keep" => "Keep Shared Hardlinks".to_string(),
        "wait_tracker_outage" => "Wait (Tracker Outage)".to_string(),
        "wait_reannounce" => "Wait (Grace Window)".to_string(),
        "remove_unregistered" => "Ready to Prune (Unregistered)".to_string(),
        "prune" => "Ready to Prune".to_string(),
        "keep" => "Keep (In Progress)".to_string(),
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

fn format_disk_links(v: &Value) -> (bool, String) {
    let shared = i_field(v, &["shared_hardlinks"]).max(0);
    let nlink = i_field(v, &["nlink", "links"]).max(0);
    if shared > 0 {
        (true, crate::api::fmt_suf(&(shared), " (shared)"))
    } else if nlink > 1 {
        (true, crate::api::fmt_suf(&(nlink), " (shared)"))
    } else {
        (false, "1 (unshared)".to_string())
    }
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
