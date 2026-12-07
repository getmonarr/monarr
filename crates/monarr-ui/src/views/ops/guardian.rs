use crate::api::{
    api_delete, api_get, api_post, arr_field, b_field, f_field, fmt_bytes, format_local_time_parts,
    i_field, s_field, short_iso_time, url_encode,
};
use crate::components::icons::{Icon, IconKind};
use crate::components::primitives::{
    EmptyState, KpiCard, RawJsonDetails, SensitiveText, StatusBadge,
};
use crate::state::{AppState, DangerConfirmReq};
use leptos::prelude::*;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::spawn_local;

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
#[component]
pub fn GuardianWorkspace() -> impl IntoView {
    let app = expect_context::<AppState>();

    let sub = RwSignal::new("audit".to_string()); // audit | rules | orphans | btn
    let audit = RwSignal::new(Value::Null);
    let history = RwSignal::new(Vec::<Value>::new());
    let rules_val = RwSignal::new(Value::Null);
    let orphans_val = RwSignal::new(Value::Null);
    let btn_account = RwSignal::new(Value::Null);
    let refreshing = RwSignal::new(false);

    // Audit & Prune interactive state
    let search = RwSignal::new(String::new());
    let cls_filter = RwSignal::new("all".to_string());
    let show_all_ledger = RwSignal::new(false);
    let delete_policy = RwSignal::new("safe_hardlink".to_string());
    let selected_prunes = RwSignal::new(BTreeSet::<String>::new());
    let dry_run_result = RwSignal::new(Option::<Value>::None);
    let scanning = RwSignal::new(false);
    let inode_scanned = RwSignal::new(false);
    let dry_running = RwSignal::new(false);

    // Orphans interactive state
    let orphan_scanning = RwSignal::new(false);
    let orphan_scan_report = RwSignal::new(Option::<Value>::None);
    let orphan_dry_purge_out = RwSignal::new(Option::<Value>::None);

    // BTN Sync & Intel interactive state
    let btn_sync_out = RwSignal::new(Value::Null);
    let btn_intel_out = RwSignal::new(Value::Null);
    let btn_xseed_hashes = RwSignal::new(String::new());
    let btn_xseed_out = RwSignal::new(Value::Null);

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
            spawn_local(async move {
                if let Ok(v) = api_get("/api/v1/guardian/audit").await {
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
            });
        }
        {
            let rem = Arc::clone(&remaining);
            spawn_local(async move {
                if let Ok(v) = api_get("/api/v1/guardian/history").await {
                    let _ =
                        history.try_set(arr_field(&v, &["entries", "history", "items"]).to_vec());
                }
                done_one(&rem);
            });
        }
        {
            let rem = Arc::clone(&remaining);
            spawn_local(async move {
                if let Ok(v) = api_get("/api/v1/guardian/rules").await {
                    let _ = rules_val.try_set(v);
                }
                done_one(&rem);
            });
        }
        {
            let rem = Arc::clone(&remaining);
            spawn_local(async move {
                if let Ok(v) = api_get("/api/v1/guardian/orphans?limit=500").await {
                    let _ = orphans_val.try_set(v);
                }
                done_one(&rem);
            });
        }
        {
            let rem = Arc::clone(&remaining);
            spawn_local(async move {
                if let Ok(v) = api_get("/api/v1/guardian/btn-account").await {
                    let _ = btn_account.try_set(v);
                }
                done_one(&rem);
            });
        }
    });

    view! {
        <div class="page-wrap">
            <div class="ops-header-bar">
                <div class="segmented" role="tablist" aria-label="Guardian sections">
                    {move || {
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

                        [
                            ("audit", "Audit & Prune", eligible_cnt, if eligible_cnt > 0 { "warn" } else { "" }),
                            ("rules", "Share Limits & Rules", rules_cnt, ""),
                            ("orphans", "Orphans & RecycleBin", orphan_cnt, if orphan_cnt > 0 { "warn" } else { "" }),
                            ("btn", "BTN Sync & Intel", btn_hnr as usize, if btn_hnr > 0 { "danger" } else { "" }),
                        ]
                        .into_iter()
                        .map(|(key, lbl, count, tone)| {
                            let ks = key.to_string();
                            let kcmp = ks.clone();
                            let karia = ks.clone();
                            let badge_cls = if tone.is_empty() {
                                "badge mono".to_string()
                            } else {
                                format!("badge {tone} mono")
                            };
                            view! {
                                <button
                                    class=move || if sub.get() == kcmp { "seg-btn active" } else { "seg-btn" }
                                    style="display:inline-flex;align-items:center;gap:6px;"
                                    type="button"
                                    role="tab"
                                    aria-selected=move || if sub.get() == karia { "true" } else { "false" }
                                    on:click=move |_| sub.set(ks.clone())
                                >
                                    <span>{lbl}</span>
                                    {(count > 0).then(|| view! {
                                        <span class=badge_cls>{count.to_string()}</span>
                                    })}
                                </button>
                            }
                        })
                        .collect_view()
                    }}
                </div>

                <div class="ops-action-bar">
                    {move || {
                        let a = audit.get();
                        let gen_raw = s_field(&a, &["generated_at"]);
                        let disp = if gen_raw.is_empty() {
                            "Pending".to_string()
                        } else {
                            let short = short_iso_time(gen_raw);
                            if short.is_empty() { "Pending".to_string() } else { short }
                        };
                        let (_, _, tip) = format_local_time_parts(gen_raw);
                        view! {
                            <span class="field-hint mono" title=tip>
                                {format!("Last audited: {disp}")}
                            </span>
                        }
                    }}
                    <button
                        class="btn sm"
                        type="button"
                        disabled=move || refreshing.get()
                        on:click=move |_| app.trigger_refresh()
                    >
                        <Icon kind=IconKind::Refresh size=14 />
                        <span>{move || if refreshing.get() { "Refreshing..." } else { "Refresh" }}</span>
                    </button>
                </div>
            </div>

            {move || match sub.get().as_str() {
                "rules" => view! {
                    <RulesTab rules_val=rules_val />
                }.into_any(),
                "orphans" => view! {
                    <OrphansTab
                        audit=audit
                        orphans_val=orphans_val
                        orphan_scanning=orphan_scanning
                        orphan_scan_report=orphan_scan_report
                        orphan_dry_purge_out=orphan_dry_purge_out
                    />
                }.into_any(),
                "btn" => view! {
                    <BtnSyncIntelTab
                        btn_account=btn_account
                        btn_sync_out=btn_sync_out
                        btn_intel_out=btn_intel_out
                        btn_xseed_hashes=btn_xseed_hashes
                        btn_xseed_out=btn_xseed_out
                    />
                }.into_any(),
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
                    view! { <AuditPruneTab st=st /> }.into_any()
                }
            }}
        </div>
    }
}

#[component]
fn AuditPruneTab(st: AuditTabState) -> impl IntoView {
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
    let app = expect_context::<AppState>();

    view! {
        <div class="stack">
            // 3-Step Safety Workflow Strip
            <div class="ops-workflow-strip">
                <div class=move || if inode_scanned.get() { "ops-step done" } else { "ops-step" }>
                    <div class="ops-step-num">"1"</div>
                    <div class="ops-step-body">
                        <strong class="ops-step-title">"Scan Disk Inodes"</strong>
                        <span>"Verifies hardlink counts (nlink > 1) so shared library & cross-seed files stay protected."</span>
                        <div style="margin-top:4px;">
                            <button
                                class="btn sm"
                                type="button"
                                disabled=move || scanning.get()
                                on:click=move |_| {
                                    scanning.set(true);
                                    spawn_local(async move {
                                        let res = api_post("/api/v1/storage/scan", json!({})).await;
                                        let _ = scanning.try_set(false);
                                        match res {
                                            Ok(_) => {
                                                let _ = inode_scanned.try_set(true);
                                                app.toast("ok", "Disk inode scan complete");
                                                app.trigger_refresh();
                                            }
                                            Err(e) => app.toast("danger", format!("Inode scan failed: {e}")),
                                        }
                                    });
                                }
                            >
                                {move || if scanning.get() { "Scanning..." } else { "Scan Disk Inodes" }}
                            </button>
                        </div>
                    </div>
                </div>

                <div class=move || {
                    if dry_run_result.get().is_some() {
                        "ops-step done"
                    } else if inode_scanned.get() {
                        "ops-step active"
                    } else {
                        "ops-step"
                    }
                }>
                    <div class="ops-step-num">"2"</div>
                    <div class="ops-step-body">
                        <strong class="ops-step-title">"Preview Prune (Dry-Run)"</strong>
                        <span>"Safely simulates removals using your chosen delete policy without deleting anything."</span>
                        <div style="margin-top:4px;">
                            <button
                                class="btn sm primary"
                                type="button"
                                disabled=move || dry_running.get()
                                on:click=move |_| {
                                    let pol = delete_policy.get_untracked();
                                    dry_running.set(true);
                                    spawn_local(async move {
                                        let res = api_post(
                                            "/api/v1/guardian/prune",
                                            json!({ "dry_run": true, "delete_policy": pol }),
                                        )
                                        .await;
                                        let _ = dry_running.try_set(false);
                                        match res {
                                            Ok(v) => {
                                                let cnt = arr_field(&v, &["pruned", "items"]).len();
                                                let _ = dry_run_result.try_set(Some(v));
                                                app.toast("ok", format!("Dry-run complete: {cnt} transfer(s) eligible"));
                                                app.trigger_refresh();
                                            }
                                            Err(e) => app.toast("danger", format!("Dry-run prune failed: {e}")),
                                        }
                                    });
                                }
                            >
                                {move || if dry_running.get() { "Simulating..." } else { "Preview Prune (Dry-Run)" }}
                            </button>
                        </div>
                    </div>
                </div>

                <div class=move || {
                    let has_sel = !selected_prunes.get().is_empty();
                    let has_props = !collect_proposals(&audit.get()).is_empty();
                    if has_sel {
                        "ops-step warn"
                    } else if has_props {
                        "ops-step active"
                    } else {
                        "ops-step"
                    }
                }>
                    <div class="ops-step-num">"3"</div>
                    <div class="ops-step-body">
                        <strong class="ops-step-title">"Review & Approve Selected"</strong>
                        <span>"Select eligible rows below and confirm in the 2-phase approval modal. Nothing is auto-deleted."</span>
                        <div class="field-hint" style="margin-top:4px;">
                            {move || {
                                let sel_cnt = selected_prunes.get().len();
                                let prop_cnt = collect_proposals(&audit.get()).len();
                                if sel_cnt > 0 {
                                    format!("{sel_cnt} of {prop_cnt} eligible transfer(s) selected for approval")
                                } else if prop_cnt > 0 {
                                    format!("{prop_cnt} eligible transfer(s) awaiting manual selection")
                                } else {
                                    "0 eligible proposals pending".to_string()
                                }
                            }}
                        </div>
                    </div>
                </div>
            </div>

            // Dismissible Dry-Run Preview Callout
            {move || dry_run_result.get().map(|res| {
                let evaluated = i_field(&res, &["evaluated"]).max(0);
                let pruned_hashes = arr_field(&res, &["pruned"]).to_vec();
                let skipped_list = arr_field(&res, &["skipped"]).to_vec();
                let items = arr_field(&res, &["items"]).to_vec();
                let would_count = if !items.is_empty() { items.len() } else { pruned_hashes.len() };
                let policy_used = humanize_delete_policy(s_field(&res, &["policy_used"]));
                let tone_cls = if would_count > 0 { "ops-callout warn" } else { "ops-callout ok" };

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
                let sel_for_btn = selectable_hashes.clone();

                view! {
                    <div class=tone_cls role="region" aria-label="Dry-run prune preview">
                        <div class="stack" style="flex:1 1 100%;min-width:0;gap:10px;">
                            <div class="row">
                                <div class="flex wrap">
                                    <strong>
                                        {if would_count > 0 {
                                            format!("Dry-Run Preview: {would_count} transfer(s) would be pruned")
                                        } else {
                                            "Dry-Run Preview: All audited transfers are protected".to_string()
                                        }}
                                    </strong>
                                    <span class="badge info mono">{format!("Evaluated: {evaluated}")}</span>
                                    <span class={if would_count > 0 { "badge warn mono" } else { "badge ok mono" }}>
                                        {format!("Would Prune: {would_count}")}
                                    </span>
                                    <span class="badge mono">{format!("Skipped: {}", skipped_list.len())}</span>
                                    <span class="badge">{format!("Policy: {policy_used}")}</span>
                                </div>
                                <div class="ops-action-bar">
                                    {(!sel_for_btn.is_empty()).then(|| {
                                        let to_select = sel_for_btn.clone();
                                        view! {
                                            <button
                                                class="btn xs primary"
                                                type="button"
                                                on:click=move |_| {
                                                    let n = to_select.len();
                                                    selected_prunes.update(|s| {
                                                        for h in &to_select {
                                                            s.insert(h.clone());
                                                        }
                                                    });
                                                    app.toast("ok", format!("Selected {n} eligible transfer(s) in Proposals"));
                                                }
                                            >
                                                "Select Eligible in Proposals"
                                            </button>
                                        }
                                    })}
                                    <button
                                        class="btn xs ghost"
                                        type="button"
                                        on:click=move |_| dry_run_result.set(None)
                                    >
                                        <Icon kind=IconKind::Close size=13 />
                                        <span>"Dismiss"</span>
                                    </button>
                                </div>
                            </div>

                            {if items.is_empty() {
                                view! {
                                    <div class="field-hint">
                                        "No transfers met prune criteria under active HnR, bonus-point, tag, and hardlink safety rules."
                                    </div>
                                }.into_any()
                            } else {
                                view! {
                                    <div class="table-wrap" style="max-height:240px;">
                                        <table>
                                            <thead>
                                                <tr>
                                                    <th>"Release"</th>
                                                    <th>"Tracker"</th>
                                                    <th>"Action"</th>
                                                    <th>"Disk Links"</th>
                                                    <th>"Policy"</th>
                                                    <th>"Explanation"</th>
                                                </tr>
                                            </thead>
                                            <tbody>
                                                {items.into_iter().take(50).map(|it| {
                                                    let rel = s_field(&it, &["name", "release"]).to_string();
                                                    let trk = s_field(&it, &["tracker_domain", "tracker"]).to_string();
                                                    let act_raw = s_field(&it, &["action"]);
                                                    let (act_tone, act_icon, act_lbl) = humanize_history_action(act_raw);
                                                    let (is_shared, links_lbl) = format_disk_links(&it);
                                                    let pol_lbl = humanize_delete_policy(s_field(&it, &["policy_used"]));
                                                    let expl = {
                                                        let ex = s_field(&it, &["explanation"]);
                                                        if ex.is_empty() { s_field(&it, &["reason"]).to_string() } else { ex.to_string() }
                                                    };
                                                    view! {
                                                        <tr>
                                                            <td><SensitiveText text=rel /></td>
                                                            <td class="sensitive-text">{if trk.is_empty() { "—".to_string() } else { trk }}</td>
                                                            <td><StatusBadge tone=act_tone icon=act_icon label=act_lbl /></td>
                                                            <td class="mono">
                                                                <span class={if is_shared { "badge accent" } else { "badge" }}>{links_lbl}</span>
                                                            </td>
                                                            <td>{pol_lbl}</td>
                                                            <td class="field-hint sensitive-text">{expl}</td>
                                                        </tr>
                                                    }
                                                }).collect_view()}
                                            </tbody>
                                        </table>
                                    </div>
                                }.into_any()
                            }}
                        </div>
                    </div>
                }
            })}

            // 4-Card KPI Strip + Proposals + Ledger + Activity Log
            {move || {
                let a = audit.get();
                let entries = arr_field(&a, &["entries", "items", "transfers"]).to_vec();
                let proposals = collect_proposals(&a);

                let total_transfers = {
                    let t = i_field(&a, &["total_transfers"]).max(0) as usize;
                    if t > 0 { t } else { entries.len() }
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
                let all_selected = !proposal_hashes.is_empty() && {
                    let sel = selected_prunes.get();
                    proposal_hashes.iter().all(|h| sel.contains(h))
                };
                let all_hashes_for_toggle = proposal_hashes.clone();
                let all_hashes_for_prune = proposal_hashes.clone();
                let proposals_for_sel = StoredValue::new(proposals.clone());
                let proposals_for_all = StoredValue::new(proposals.clone());
                let prop_count = proposals.len();

                let q = search.get().trim().to_lowercase();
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
                        let (_, _, badge_lbl) = classification_badge(s_field(e, &["classification", "status"]));
                        format!(
                            "{} {} {} {} {}",
                            s_field(e, &["name", "release"]),
                            s_field(e, &["tracker_domain", "tracker"]),
                            s_field(e, &["classification", "status"]),
                            badge_lbl,
                            s_field(e, &["reason", "recommended_action", "action"])
                        )
                        .to_lowercase()
                        .contains(&q)
                    })
                    .collect();

                let matching_len = matching_entries.len();
                let limit_rows = if show_all_ledger.get() {
                    matching_len
                } else {
                    200
                };
                let displayed_entries: Vec<Value> =
                    matching_entries.into_iter().take(limit_rows).collect();
                let displayed_len = displayed_entries.len();

                let mut name_by_hash: HashMap<String, String> = HashMap::new();
                for e in arr_field(&a, &["entries", "items", "transfers"]) {
                    let ih = s_field(e, &["info_hash", "hash"]).trim().to_ascii_lowercase();
                    let nm = s_field(e, &["name", "release"]).trim();
                    if !ih.is_empty() && !nm.is_empty() {
                        name_by_hash.insert(ih, nm.to_string());
                    }
                }

                view! {
                    <div class="stack">
                        <div class="kpi-grid">
                            <KpiCard
                                label="Audited Transfers".to_string()
                                value=total_transfers.to_string()
                                detail=format!("{active_dl} downloading · {pending_reannounce} pending reannounce")
                            />
                            <KpiCard
                                label="Protected".to_string()
                                value=prot_total.to_string()
                                detail=format!("{hnr_cnt} HnR · {bonus_cnt} Bonus · {tag_cnt} Tag · {hl_cnt} Hardlink")
                                tone="ok"
                            />
                            <KpiCard
                                label="Eligible to Prune".to_string()
                                value=kpi_eligible.to_string()
                                detail=format!("{elig_cnt} limit met · {unreg_cnt} unregistered")
                                tone={if kpi_eligible > 0 { "warn" } else { "" }}
                            />
                            <KpiCard
                                label="Orphan Files".to_string()
                                value=orphan_files_cnt.to_string()
                                detail={if orphan_files_cnt > 0 {
                                    "Unlinked files in download roots".to_string()
                                } else {
                                    "Download roots clean".to_string()
                                }}
                                tone={if orphan_files_cnt > 0 { "warn" } else { "" }}
                            />
                        </div>

                        // Pending Prune Proposals Card
                        <div class="card">
                            <div class="card-head">
                                <div>
                                    <div class="card-title">{format!("Pending Prune Proposals ({prop_count})")}</div>
                                    <div class="card-sub">"Monarr never auto-deletes without explicit approval"</div>
                                </div>
                                <div class="ops-action-bar">
                                    <select
                                        class="input-sm"
                                        aria-label="Delete policy"
                                        style="max-width:100%;min-width:0;"
                                        prop:value=move || delete_policy.get()
                                        on:change=move |ev| delete_policy.set(event_target_value(&ev))
                                    >
                                        <option value="safe_hardlink">"Safe Hardlink — delete unshared files, keep library links"</option>
                                        <option value="torrent_only">"Torrent Entry Only — keep all files on disk"</option>
                                    </select>

                                    <button
                                        class="btn sm primary"
                                        type="button"
                                        disabled=move || selected_prunes.get().is_empty()
                                        on:click=move |_| {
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
                                                format!("Approve {cnt} Prune Proposal(s)"),
                                            );
                                        }
                                    >
                                        {move || format!("Approve Selected ({})", selected_prunes.get().len())}
                                    </button>

                                    {(prop_count > 0).then(|| {
                                        let hashes = all_hashes_for_prune.clone();
                                        view! {
                                            <button
                                                class="btn sm danger"
                                                type="button"
                                                on:click=move |_| {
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
                                                        format!("Prune All Eligible ({cnt})"),
                                                    );
                                                }
                                            >
                                                {format!("Prune All Eligible ({prop_count})")}
                                            </button>
                                        }
                                    })}
                                </div>
                            </div>

                            {if proposals.is_empty() {
                                view! {
                                    <EmptyState
                                        title="No transfers eligible for pruning".to_string()
                                        detail="All audited transfers are protected by HnR, bonus-point, tag, or hardlink rules.".to_string()
                                    />
                                }.into_any()
                            } else {
                                view! {
                                    <div class="table-wrap" style="max-height:320px;">
                                        <table>
                                            <thead>
                                                <tr>
                                                    <th style="width:40px;">
                                                        <input
                                                            type="checkbox"
                                                            aria-label="Select all eligible proposals"
                                                            prop:checked=all_selected
                                                            on:change=move |ev| {
                                                                let chk = event_target_checked(&ev);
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
                                                            }
                                                        />
                                                    </th>
                                                    <th>"Release"</th>
                                                    <th>"Tracker"</th>
                                                    <th>"Status"</th>
                                                    <th>"Seed Time"</th>
                                                    <th>"Ratio"</th>
                                                    <th title="Inode link count (nlink). >1 shared links remain protected under Safe Hardlink.">
                                                        "Disk Links"
                                                    </th>
                                                    <th>"Reason"</th>
                                                </tr>
                                            </thead>
                                            <tbody>
                                                {proposals.into_iter().map(|p| {
                                                    let h = s_field(&p, &["info_hash", "hash"]).to_string();
                                                    let h_chk = h.clone();
                                                    let h_row = h.clone();
                                                    let rel = s_field(&p, &["name", "release"]).to_string();
                                                    let trk = s_field(&p, &["tracker_domain", "tracker"]).to_string();
                                                    let (cls_tone, cls_icon, cls_lbl) = classification_badge(s_field(&p, &["classification", "status"]));
                                                    let seed_lbl = format_seed_hours(f_field(&p, &["seed_time_hours"]));
                                                    let ratio_lbl = format!("{:.2}", f_field(&p, &["ratio"]));
                                                    let (is_shared, links_lbl) = format_disk_links(&p);
                                                    let reason = s_field(&p, &["reason", "explanation"]).to_string();

                                                    view! {
                                                        <tr class=move || if selected_prunes.get().contains(&h_row) { "row-selected" } else { "" }>
                                                            <td>
                                                                <input
                                                                    type="checkbox"
                                                                    aria-label=format!("Select {}", if rel.is_empty() { &h } else { &rel })
                                                                    prop:checked=move || selected_prunes.get().contains(&h)
                                                                    on:change=move |ev| {
                                                                        let on = event_target_checked(&ev);
                                                                        selected_prunes.update(|s| {
                                                                            if on {
                                                                                s.insert(h_chk.clone());
                                                                            } else {
                                                                                s.remove(&h_chk);
                                                                            }
                                                                        });
                                                                    }
                                                                />
                                                            </td>
                                                            <td><SensitiveText text=rel /></td>
                                                            <td class="sensitive-text">{if trk.is_empty() { "—".to_string() } else { trk }}</td>
                                                            <td><StatusBadge tone=cls_tone icon=cls_icon label=cls_lbl /></td>
                                                            <td class="mono">{seed_lbl}</td>
                                                            <td class="mono sensitive-text">{ratio_lbl}</td>
                                                            <td class="mono">
                                                                <span class={if is_shared { "badge accent" } else { "badge" }}>{links_lbl}</span>
                                                            </td>
                                                            <td class="field-hint">{reason}</td>
                                                        </tr>
                                                    }
                                                }).collect_view()}
                                            </tbody>
                                        </table>
                                    </div>
                                }.into_any()
                            }}
                        </div>

                        // HnR Guardian & Inode Safety Ledger Table
                        <div class="card">
                            <div class="card-head">
                                <div>
                                    <div class="card-title">"HnR Guardian & Inode Safety Ledger"</div>
                                    <div class="card-sub">
                                        {format!("Showing {displayed_len} of {matching_len} matching transfers")}
                                    </div>
                                </div>
                                {(matching_len > 200).then(|| view! {
                                    <button
                                        class="btn xs"
                                        type="button"
                                        on:click=move |_| show_all_ledger.update(|v| *v = !*v)
                                    >
                                        {move || if show_all_ledger.get() { "Show Top 200" } else { "Show All" }}
                                    </button>
                                })}
                            </div>

                            <div class="ops-filter-bar">
                                <div class="chip-bar" role="group" aria-label="Filter transfers by classification">
                                    {[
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
                                        let ks = key.to_string();
                                        let kcmp = ks.clone();
                                        view! {
                                            <button
                                                class=move || if cls_filter.get() == kcmp { "chip active" } else { "chip" }
                                                type="button"
                                                on:click=move |_| cls_filter.set(ks.clone())
                                            >
                                                {lbl}
                                            </button>
                                        }
                                    })
                                    .collect_view()}
                                </div>

                                <input
                                    type="search"
                                    class="input-sm"
                                    placeholder="Filter release, tracker, or reason..."
                                    aria-label="Filter transfers"
                                    prop:value=move || search.get()
                                    on:input=move |ev| search.set(event_target_value(&ev))
                                />
                            </div>

                            {if displayed_entries.is_empty() {
                                view! {
                                    <EmptyState
                                        title="No matching transfers".to_string()
                                        detail="Adjust the classification chip or search filter above.".to_string()
                                    />
                                }.into_any()
                            } else {
                                view! {
                                    <div class="table-wrap" style="max-height:420px;">
                                        <table>
                                            <thead>
                                                <tr>
                                                    <th>"Release"</th>
                                                    <th>"Tracker"</th>
                                                    <th>"Classification"</th>
                                                    <th>"Seed Time"</th>
                                                    <th>"Ratio"</th>
                                                    <th title="Inode link count (nlink). Transfers with >1 shared links remain protected under Safe Hardlink so library files stay intact.">
                                                        "Disk Links"
                                                    </th>
                                                    <th>"Action / Reason"</th>
                                                </tr>
                                            </thead>
                                            <tbody>
                                                {displayed_entries.into_iter().map(|e| {
                                                    let rel = s_field(&e, &["name", "release"]).to_string();
                                                    let trk = s_field(&e, &["tracker_domain", "tracker"]).to_string();
                                                    let (tone, icon, cls_lbl) = classification_badge(s_field(&e, &["classification", "status"]));
                                                    let seed_lbl = format_seed_hours(f_field(&e, &["seed_time_hours"]));
                                                    let ratio_lbl = format!("{:.2}", f_field(&e, &["ratio"]));
                                                    let (is_shared, links_lbl) = format_disk_links(&e);
                                                    let rec_act = humanize_recommended_action(s_field(&e, &["recommended_action", "action"]));
                                                    let reason = s_field(&e, &["reason"]).to_string();
                                                    view! {
                                                        <tr>
                                                            <td><SensitiveText text=rel /></td>
                                                            <td class="sensitive-text">{if trk.is_empty() { "—".to_string() } else { trk }}</td>
                                                            <td><StatusBadge tone=tone icon=icon label=cls_lbl /></td>
                                                            <td class="mono">{seed_lbl}</td>
                                                            <td class="mono sensitive-text">{ratio_lbl}</td>
                                                            <td class="mono">
                                                                <span class={if is_shared { "badge accent" } else { "badge" }}>{links_lbl}</span>
                                                            </td>
                                                            <td>
                                                                <div class="stack" style="gap:2px;">
                                                                    {(!rec_act.is_empty() && rec_act != "—").then(|| view! {
                                                                        <span style="font-weight:600;font-size:var(--text-xs);color:var(--ink-1);">{rec_act}</span>
                                                                    })}
                                                                    {(!reason.is_empty()).then(|| view! {
                                                                        <span class="field-hint">{reason}</span>
                                                                    })}
                                                                </div>
                                                            </td>
                                                        </tr>
                                                    }
                                                }).collect_view()}
                                            </tbody>
                                        </table>
                                    </div>
                                }.into_any()
                            }}
                        </div>

                        // Pruning & Audit Activity Log
                        <div class="card">
                            <div class="card-head">
                                <div class="card-title">"Pruning & Audit Activity Log"</div>
                                <span class="badge mono">{format!("{} entries", history.get().len())}</span>
                            </div>
                            {move || {
                                let rows = history.get();
                                if rows.is_empty() {
                                    return view! {
                                        <EmptyState
                                            title="No audit activity recorded yet".to_string()
                                            detail="Dry-run simulations and approved prunes appear here with full reasons.".to_string()
                                        />
                                    }.into_any();
                                }
                                view! {
                                    <div class="table-wrap" style="max-height:280px;">
                                        <table>
                                            <thead>
                                                <tr>
                                                    <th>"Time"</th>
                                                    <th>"Action"</th>
                                                    <th>"Release"</th>
                                                    <th>"Reason"</th>
                                                </tr>
                                            </thead>
                                            <tbody>
                                                {rows.into_iter().take(50).map(|h| {
                                                    let ts_raw = s_field(&h, &["timestamp", "created_at"]);
                                                    let (act_tone, act_icon, act_lbl) = humanize_history_action(s_field(&h, &["action"]));
                                                    let ih = s_field(&h, &["info_hash"]).trim().to_string();
                                                    let rel_direct = s_field(&h, &["release", "name", "title"]).trim().to_string();
                                                    let resolved_name = if !rel_direct.is_empty() {
                                                        Some(rel_direct)
                                                    } else {
                                                        name_by_hash.get(&ih.to_ascii_lowercase()).cloned()
                                                    };
                                                    let reason = s_field(&h, &["reason", "explanation"]).to_string();

                                                    let rel_cell = match resolved_name {
                                                        Some(nm) => view! {
                                                            <span title=ih>
                                                                <SensitiveText text=nm />
                                                            </span>
                                                        }.into_any(),
                                                        None => view! {
                                                            <span class="mono" title=ih.clone()>
                                                                <SensitiveText text=short_hash_label(&ih) />
                                                            </span>
                                                        }.into_any(),
                                                    };

                                                    view! {
                                                        <tr>
                                                            <td>{time_cell(ts_raw)}</td>
                                                            <td><StatusBadge tone=act_tone icon=act_icon label=act_lbl /></td>
                                                            <td>{rel_cell}</td>
                                                            <td class="field-hint">{reason}</td>
                                                        </tr>
                                                    }
                                                }).collect_view()}
                                            </tbody>
                                        </table>
                                    </div>
                                }.into_any()
                            }}
                        </div>
                    </div>
                }
            }}
        </div>
    }
}

#[component]
fn RulesTab(rules_val: RwSignal<Value>) -> impl IntoView {
    let app = expect_context::<AppState>();
    let add_open = RwSignal::new(false);
    let busy = RwSignal::new(false);
    let auto_dry_out = RwSignal::new(Option::<Value>::None);
    let auto_running = RwSignal::new(false);

    // Inline Add Rule form state
    let rule_kind = RwSignal::new("tracker".to_string()); // tracker | share_limit
    let f_domain = RwSignal::new(String::new());
    let f_display_name = RwSignal::new(String::new());
    let f_tag = RwSignal::new(String::new());
    let f_min_seed_hrs = RwSignal::new("24".to_string());
    let f_min_ratio = RwSignal::new("1.0".to_string());
    let f_max_seed_days = RwSignal::new(String::new());
    let f_max_ratio = RwSignal::new(String::new());
    let f_max_inactive_days = RwSignal::new(String::new());
    let f_delete_policy = RwSignal::new("safe_hardlink".to_string());
    let f_priority = RwSignal::new("10".to_string());
    let f_enforce_hnr = RwSignal::new(true);
    let f_protect_bonus = RwSignal::new(true);
    let f_enabled = RwSignal::new(true);

    // Share-limit specific fields
    let sl_name = RwSignal::new(String::new());
    let sl_domains = RwSignal::new(String::new());
    let sl_inc_cats = RwSignal::new(String::new());
    let sl_exc_tags = RwSignal::new(String::new());
    let sl_min_seed_mins = RwSignal::new("1440".to_string());
    let sl_max_seed_mins = RwSignal::new(String::new());
    let sl_cleanup = RwSignal::new(false);
    let sl_resume = RwSignal::new(true);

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

    view! {
        <div class="stack">
            <div class="card">
                <div class="card-head">
                    <div>
                        <div class="card-title">"Guardian Tracker Share Limits & Rules"</div>
                        <div class="card-sub">"Enforces private tracker HnR windows, bonus-point permaseed locks, and cleanup thresholds"</div>
                    </div>
                    <div class="ops-action-bar">
                        <button
                            class="btn sm"
                            type="button"
                            disabled=move || auto_running.get()
                            on:click=move |_| {
                                auto_running.set(true);
                                spawn_local(async move {
                                    let res = api_post("/api/v1/guardian/automation/run", json!({ "dry_run": true })).await;
                                    let _ = auto_running.try_set(false);
                                    match res {
                                        Ok(v) => {
                                            let _ = auto_dry_out.try_set(Some(v));
                                            app.toast("ok", "Automation dry-run evaluation complete");
                                        }
                                        Err(e) => app.toast("danger", format!("Automation dry-run failed: {e}")),
                                    }
                                });
                            }
                        >
                            {move || if auto_running.get() { "Evaluating..." } else { "Preview Tag Automation" }}
                        </button>
                        <button
                            class="btn sm primary"
                            type="button"
                            aria-expanded=move || if add_open.get() { "true" } else { "false" }
                            on:click=move |_| add_open.update(|v| *v = !*v)
                        >
                            <Icon kind={if add_open.get() { IconKind::Close } else { IconKind::Plus }} size=14 />
                            <span>{move || if add_open.get() { "Close Form" } else { "Add Rule" }}</span>
                        </button>
                    </div>
                </div>

                {move || auto_dry_out.get().map(|rep| {
                    let evaluated = i_field(&rep, &["evaluated", "transfers_evaluated"]).max(0);
                    let diffs = arr_field(&rep, &["diffs", "changes", "updates"]).len();
                    view! {
                        <div class="ops-callout info">
                            <div class="flex wrap">
                                <strong>"Tag Automation Dry-Run:"</strong>
                                <span class="badge mono">{format!("Evaluated: {evaluated}")}</span>
                                <span class="badge accent mono">{format!("Planned updates: {diffs}")}</span>
                            </div>
                            <button class="btn xs ghost" type="button" on:click=move |_| auto_dry_out.set(None)>
                                <Icon kind=IconKind::Close size=13 />
                                <span>"Dismiss"</span>
                            </button>
                        </div>
                    }
                })}

                <Show when=move || add_open.get()>
                    <div class="subbox stack">
                        <div class="row">
                            <strong style="font-size:var(--text-sm);">"Create Guardian Rule"</strong>
                            <div class="segmented">
                                <button
                                    class=move || if rule_kind.get() == "tracker" { "seg-btn active" } else { "seg-btn" }
                                    type="button"
                                    on:click=move |_| rule_kind.set("tracker".to_string())
                                >"Tracker HnR & Ratio Rule"</button>
                                <button
                                    class=move || if rule_kind.get() == "share_limit" { "seg-btn active" } else { "seg-btn" }
                                    type="button"
                                    on:click=move |_| rule_kind.set("share_limit".to_string())
                                >"Share Limit Rule"</button>
                            </div>
                        </div>

                        {move || if rule_kind.get() == "tracker" {
                            view! {
                                <div class="stack">
                                    <div class="two-col">
                                        <div class="field">
                                            <label class="field-label">"Tracker Domain *"</label>
                                            <input
                                                type="text"
                                                placeholder="broadcasthe.net"
                                                prop:value=move || f_domain.get()
                                                on:input=move |ev| f_domain.set(event_target_value(&ev))
                                            />
                                        </div>
                                        <div class="field">
                                            <label class="field-label">"Display Name"</label>
                                            <input
                                                type="text"
                                                placeholder="BTN (defaults to domain)"
                                                prop:value=move || f_display_name.get()
                                                on:input=move |ev| f_display_name.set(event_target_value(&ev))
                                            />
                                        </div>
                                    </div>
                                    <div class="three-col">
                                        <div class="field">
                                            <label class="field-label">"Min Seed Hours"</label>
                                            <input
                                                type="number"
                                                step="0.5"
                                                min="0"
                                                prop:value=move || f_min_seed_hrs.get()
                                                on:input=move |ev| f_min_seed_hrs.set(event_target_value(&ev))
                                            />
                                        </div>
                                        <div class="field">
                                            <label class="field-label">"Min Ratio"</label>
                                            <input
                                                type="number"
                                                step="0.1"
                                                min="0"
                                                prop:value=move || f_min_ratio.get()
                                                on:input=move |ev| f_min_ratio.set(event_target_value(&ev))
                                            />
                                        </div>
                                        <div class="field">
                                            <label class="field-label">"Delete Policy"</label>
                                            <select
                                                prop:value=move || f_delete_policy.get()
                                                on:change=move |ev| f_delete_policy.set(event_target_value(&ev))
                                            >
                                                <option value="safe_hardlink">"Safe Hardlink — preserve shared links"</option>
                                                <option value="torrent_only">"Torrent Entry Only — keep disk files"</option>
                                            </select>
                                        </div>
                                    </div>
                                    <div class="three-col">
                                        <div class="field">
                                            <label class="field-label">"Max Seed Days (optional)"</label>
                                            <input
                                                type="number"
                                                step="0.5"
                                                min="0"
                                                placeholder="e.g. 30"
                                                prop:value=move || f_max_seed_days.get()
                                                on:input=move |ev| f_max_seed_days.set(event_target_value(&ev))
                                            />
                                        </div>
                                        <div class="field">
                                            <label class="field-label">"Max Ratio (optional)"</label>
                                            <input
                                                type="number"
                                                step="0.1"
                                                min="0"
                                                placeholder="e.g. 4.0"
                                                prop:value=move || f_max_ratio.get()
                                                on:input=move |ev| f_max_ratio.set(event_target_value(&ev))
                                            />
                                        </div>
                                        <div class="field">
                                            <label class="field-label">"Max Inactive Days (optional)"</label>
                                            <input
                                                type="number"
                                                step="1"
                                                min="0"
                                                placeholder="e.g. 14"
                                                prop:value=move || f_max_inactive_days.get()
                                                on:input=move |ev| f_max_inactive_days.set(event_target_value(&ev))
                                            />
                                        </div>
                                    </div>
                                    <div class="two-col">
                                        <div class="field">
                                            <label class="field-label">"Tracker Tag (optional)"</label>
                                            <input
                                                type="text"
                                                placeholder="e.g. btn"
                                                prop:value=move || f_tag.get()
                                                on:input=move |ev| f_tag.set(event_target_value(&ev))
                                            />
                                        </div>
                                        <div class="field">
                                            <label class="field-label">"Priority (lower runs first)"</label>
                                            <input
                                                type="number"
                                                step="1"
                                                prop:value=move || f_priority.get()
                                                on:input=move |ev| f_priority.set(event_target_value(&ev))
                                            />
                                        </div>
                                    </div>
                                    <div class="flex wrap" style="gap:14px;">
                                        <label class="check-row">
                                            <input type="checkbox" prop:checked=move || f_enforce_hnr.get() on:change=move |ev| f_enforce_hnr.set(event_target_checked(&ev)) />
                                            <span>"Enforce HnR"</span>
                                        </label>
                                        <label class="check-row">
                                            <input type="checkbox" prop:checked=move || f_protect_bonus.get() on:change=move |ev| f_protect_bonus.set(event_target_checked(&ev)) />
                                            <span>"Protect Bonus Points (Permaseed)"</span>
                                        </label>
                                        <label class="check-row">
                                            <input type="checkbox" prop:checked=move || f_enabled.get() on:change=move |ev| f_enabled.set(event_target_checked(&ev)) />
                                            <span>"Enabled"</span>
                                        </label>
                                    </div>
                                    <div class="ops-action-bar">
                                        <button
                                            class="btn sm primary"
                                            type="button"
                                            disabled=move || busy.get()
                                            on:click=move |_| {
                                                let domain = f_domain.get_untracked().trim().to_ascii_lowercase();
                                                if domain.is_empty() {
                                                    app.toast("warn", "Enter a tracker domain (e.g. broadcasthe.net)");
                                                    return;
                                                }
                                                let disp = {
                                                    let d = f_display_name.get_untracked().trim().to_string();
                                                    if d.is_empty() { domain.clone() } else { d }
                                                };
                                                let min_h = match parse_non_neg_f64(&f_min_seed_hrs.get_untracked(), 24.0) {
                                                    Ok(v) => v,
                                                    Err(msg) => { app.toast("warn", msg); return; }
                                                };
                                                let min_r = match parse_non_neg_f64(&f_min_ratio.get_untracked(), 1.0) {
                                                    Ok(v) => v,
                                                    Err(msg) => { app.toast("warn", msg); return; }
                                                };
                                                let max_sd = match parse_opt_non_neg_f64(&f_max_seed_days.get_untracked()) {
                                                    Ok(v) => v,
                                                    Err(msg) => { app.toast("warn", msg); return; }
                                                };
                                                let max_r = match parse_opt_non_neg_f64(&f_max_ratio.get_untracked()) {
                                                    Ok(v) => v,
                                                    Err(msg) => { app.toast("warn", msg); return; }
                                                };
                                                let max_inact = match parse_opt_non_neg_f64(&f_max_inactive_days.get_untracked()) {
                                                    Ok(v) => v,
                                                    Err(msg) => { app.toast("warn", msg); return; }
                                                };
                                                let prio = f_priority.get_untracked().trim().parse::<i32>().unwrap_or(10);
                                                let tag_opt = {
                                                    let t = f_tag.get_untracked().trim().to_string();
                                                    if t.is_empty() { Value::Null } else { json!(t) }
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
                                                busy.set(true);
                                                spawn_local(async move {
                                                    let res = api_post("/api/v1/guardian/rules/tracker", body).await;
                                                    let _ = busy.try_set(false);
                                                    match res {
                                                        Ok(_) => {
                                                            reset_form();
                                                            let _ = add_open.try_set(false);
                                                            app.toast("ok", "Tracker rule saved");
                                                            app.trigger_refresh();
                                                        }
                                                        Err(e) => app.toast("danger", format!("Failed to save rule: {e}")),
                                                    }
                                                });
                                            }
                                        >
                                            {move || if busy.get() { "Saving..." } else { "Save Tracker Rule" }}
                                        </button>
                                        <button class="btn sm" type="button" on:click=move |_| add_open.set(false)>"Cancel"</button>
                                    </div>
                                </div>
                            }.into_any()
                        } else {
                            view! {
                                <div class="stack">
                                    <div class="two-col">
                                        <div class="field">
                                            <label class="field-label">"Rule Name *"</label>
                                            <input
                                                type="text"
                                                placeholder="e.g. Public Trackers Cap"
                                                prop:value=move || sl_name.get()
                                                on:input=move |ev| sl_name.set(event_target_value(&ev))
                                            />
                                        </div>
                                        <div class="field">
                                            <label class="field-label">"Tracker Domains (comma-separated)"</label>
                                            <input
                                                type="text"
                                                placeholder="e.g. tracker.example.org"
                                                prop:value=move || sl_domains.get()
                                                on:input=move |ev| sl_domains.set(event_target_value(&ev))
                                            />
                                        </div>
                                    </div>
                                    <div class="two-col">
                                        <div class="field">
                                            <label class="field-label">"Include Categories (comma-separated)"</label>
                                            <input
                                                type="text"
                                                placeholder="e.g. tv, movies"
                                                prop:value=move || sl_inc_cats.get()
                                                on:input=move |ev| sl_inc_cats.set(event_target_value(&ev))
                                            />
                                        </div>
                                        <div class="field">
                                            <label class="field-label">"Exclude Tags (comma-separated)"</label>
                                            <input
                                                type="text"
                                                placeholder="e.g. keep, permaseed"
                                                prop:value=move || sl_exc_tags.get()
                                                on:input=move |ev| sl_exc_tags.set(event_target_value(&ev))
                                            />
                                        </div>
                                    </div>
                                    <div class="three-col">
                                        <div class="field">
                                            <label class="field-label">"Min Seed Minutes"</label>
                                            <input
                                                type="number"
                                                min="0"
                                                prop:value=move || sl_min_seed_mins.get()
                                                on:input=move |ev| sl_min_seed_mins.set(event_target_value(&ev))
                                            />
                                        </div>
                                        <div class="field">
                                            <label class="field-label">"Max Seed Minutes (optional)"</label>
                                            <input
                                                type="number"
                                                min="0"
                                                placeholder="e.g. 20160"
                                                prop:value=move || sl_max_seed_mins.get()
                                                on:input=move |ev| sl_max_seed_mins.set(event_target_value(&ev))
                                            />
                                        </div>
                                        <div class="field">
                                            <label class="field-label">"Max Ratio (optional)"</label>
                                            <input
                                                type="number"
                                                step="0.1"
                                                min="0"
                                                placeholder="e.g. 2.0"
                                                prop:value=move || f_max_ratio.get()
                                                on:input=move |ev| f_max_ratio.set(event_target_value(&ev))
                                            />
                                        </div>
                                    </div>
                                    <div class="flex wrap" style="gap:14px;">
                                        <label class="check-row">
                                            <input type="checkbox" prop:checked=move || sl_cleanup.get() on:change=move |ev| sl_cleanup.set(event_target_checked(&ev)) />
                                            <span>"Eligible for Cleanup When Met"</span>
                                        </label>
                                        <label class="check-row">
                                            <input type="checkbox" prop:checked=move || sl_resume.get() on:change=move |ev| sl_resume.set(event_target_checked(&ev)) />
                                            <span>"Resume Torrent After Change"</span>
                                        </label>
                                        <label class="check-row">
                                            <input type="checkbox" prop:checked=move || f_enabled.get() on:change=move |ev| f_enabled.set(event_target_checked(&ev)) />
                                            <span>"Enabled"</span>
                                        </label>
                                    </div>
                                    <div class="ops-action-bar">
                                        <button
                                            class="btn sm primary"
                                            type="button"
                                            disabled=move || busy.get()
                                            on:click=move |_| {
                                                let name = sl_name.get_untracked().trim().to_string();
                                                if name.is_empty() {
                                                    app.toast("warn", "Enter a share limit rule name");
                                                    return;
                                                }
                                                let min_mins = sl_min_seed_mins.get_untracked().trim().parse::<i64>().unwrap_or(1440).max(0);
                                                let max_mins: Option<i64> = {
                                                    let t = sl_max_seed_mins.get_untracked();
                                                    let s = t.trim();
                                                    if s.is_empty() { None } else { s.parse::<i64>().ok().filter(|v| *v >= 0) }
                                                };
                                                let max_r = match parse_opt_non_neg_f64(&f_max_ratio.get_untracked()) {
                                                    Ok(v) => v,
                                                    Err(msg) => { app.toast("warn", msg); return; }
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
                                                busy.set(true);
                                                spawn_local(async move {
                                                    let res = api_post("/api/v1/guardian/rules/share_limit", body).await;
                                                    let _ = busy.try_set(false);
                                                    match res {
                                                        Ok(_) => {
                                                            reset_form();
                                                            let _ = add_open.try_set(false);
                                                            app.toast("ok", "Share limit rule saved");
                                                            app.trigger_refresh();
                                                        }
                                                        Err(e) => app.toast("danger", format!("Failed to save rule: {e}")),
                                                    }
                                                });
                                            }
                                        >
                                            {move || if busy.get() { "Saving..." } else { "Save Share Limit Rule" }}
                                        </button>
                                        <button class="btn sm" type="button" on:click=move |_| add_open.set(false)>"Cancel"</button>
                                    </div>
                                </div>
                            }.into_any()
                        }}
                    </div>
                </Show>

                // Tracker Rules Table
                {move || {
                    let raw = rules_val.get();
                    let (tracker_rules, share_rules, auto_rules) = split_rule_groups(&raw);

                    view! {
                        <div class="stack">
                            {if tracker_rules.is_empty() {
                                view! {
                                    <EmptyState
                                        title="No tracker rules configured".to_string()
                                        detail="Built-in defaults apply until you add a custom tracker rule above.".to_string()
                                    />
                                }.into_any()
                            } else {
                                view! {
                                    <div class="table-wrap">
                                        <table>
                                            <thead>
                                                <tr>
                                                    <th>"Rule Match"</th>
                                                    <th>"Min / Max Ratio"</th>
                                                    <th>"Min / Max Seed"</th>
                                                    <th>"Protections & Policy"</th>
                                                    <th>"Status"</th>
                                                    <th>"Actions"</th>
                                                </tr>
                                            </thead>
                                            <tbody>
                                                {tracker_rules.into_iter().map(|r| {
                                                    let id = {
                                                        let s = s_field(&r, &["id"]).to_string();
                                                        if s.is_empty() { s_field(&r, &["tracker_domain"]).to_string() } else { s }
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
                                                        Some(mr) => format!("≥ {min_r:.2} / Max {mr:.2}"),
                                                        None => format!("≥ {min_r:.2} / No cap"),
                                                    };
                                                    let seed_str = match (max_d, max_inact) {
                                                        (Some(md), Some(mi)) => format!("{} min / {md:.1}d max ({mi:.0}d idle)", format_seed_hours(min_h)),
                                                        (Some(md), None) => format!("{} min / {md:.1}d max", format_seed_hours(min_h)),
                                                        (None, Some(mi)) => format!("{} min / {mi:.0}d idle max", format_seed_hours(min_h)),
                                                        (None, None) => format!("{} min / Permaseed", format_seed_hours(min_h)),
                                                    };

                                                    let r_toggle = r.clone();
                                                    let id_del = id;

                                                    view! {
                                                        <tr>
                                                            <td>
                                                                <div class="stack" style="gap:2px;">
                                                                    <strong><SensitiveText text={if disp.is_empty() { domain.clone() } else { disp }} /></strong>
                                                                    <div class="flex wrap" style="gap:4px;">
                                                                        <span class="field-hint mono sensitive-text">{domain}</span>
                                                                        {(!tag.is_empty()).then(|| view! { <span class="badge mono">{tag}</span> })}
                                                                    </div>
                                                                </div>
                                                            </td>
                                                            <td class="mono">{ratio_str}</td>
                                                            <td class="mono">{seed_str}</td>
                                                            <td>
                                                                <div class="flex wrap" style="gap:4px;">
                                                                    {enforce_hnr.then(|| view! { <StatusBadge tone="ok" icon=IconKind::Shield label="HnR".to_string() /> })}
                                                                    {prot_bonus.then(|| view! { <StatusBadge tone="accent" icon=IconKind::Shield label="Bonus".to_string() /> })}
                                                                    <span class="badge">{del_pol}</span>
                                                                </div>
                                                            </td>
                                                            <td>
                                                                <StatusBadge
                                                                    tone={if enabled { "ok" } else { "info" }}
                                                                    icon={if enabled { IconKind::Check } else { IconKind::Pause }}
                                                                    label={if enabled { "Enabled".to_string() } else { "Paused".to_string() }}
                                                                />
                                                            </td>
                                                            <td>
                                                                <div class="flex wrap">
                                                                    <button
                                                                        class="btn xs"
                                                                        type="button"
                                                                        on:click=move |_| {
                                                                            let mut updated = r_toggle.clone();
                                                                            if let Some(obj) = updated.as_object_mut() {
                                                                                obj.insert("enabled".to_string(), json!(!enabled));
                                                                                obj.remove("updated_at");
                                                                            }
                                                                            spawn_local(async move {
                                                                                match api_post("/api/v1/guardian/rules/tracker", updated).await {
                                                                                    Ok(_) => {
                                                                                        app.toast("ok", if enabled { "Rule paused" } else { "Rule enabled" });
                                                                                        app.trigger_refresh();
                                                                                    }
                                                                                    Err(e) => app.toast("danger", e.to_string()),
                                                                                }
                                                                            });
                                                                        }
                                                                    >
                                                                        {if enabled { "Pause" } else { "Enable" }}
                                                                    </button>
                                                                    <button
                                                                        class="btn xs danger"
                                                                        type="button"
                                                                        on:click=move |_| {
                                                                            let del_id = id_del.clone();
                                                                            spawn_local(async move {
                                                                                match api_delete(&format!("/api/v1/guardian/rules/tracker/{}", url_encode(&del_id))).await {
                                                                                    Ok(_) => {
                                                                                        app.toast("ok", "Tracker rule deleted");
                                                                                        app.trigger_refresh();
                                                                                    }
                                                                                    Err(e) => app.toast("danger", e.to_string()),
                                                                                }
                                                                            });
                                                                        }
                                                                    >
                                                                        "Delete"
                                                                    </button>
                                                                </div>
                                                            </td>
                                                        </tr>
                                                    }
                                                }).collect_view()}
                                            </tbody>
                                        </table>
                                    </div>
                                }.into_any()
                            }}

                            // Share Limit Rules (qbit_manage style)
                            {(!share_rules.is_empty()).then(|| view! {
                                <div class="subbox stack">
                                    <div class="row">
                                        <strong style="font-size:var(--text-sm);">{format!("Share Limit Rules ({})", share_rules.len())}</strong>
                                    </div>
                                    <div class="table-wrap">
                                        <table>
                                            <thead>
                                                <tr>
                                                    <th>"Rule"</th>
                                                    <th>"Scope"</th>
                                                    <th>"Seed / Ratio Limits"</th>
                                                    <th>"Cleanup"</th>
                                                    <th>"Status"</th>
                                                    <th>"Actions"</th>
                                                </tr>
                                            </thead>
                                            <tbody>
                                                {share_rules.into_iter().map(|r| {
                                                    let id = {
                                                        let s = s_field(&r, &["id"]).to_string();
                                                        if s.is_empty() { s_field(&r, &["name"]).to_string() } else { s }
                                                    };
                                                    let name = s_field(&r, &["name"]).to_string();
                                                    let doms = join_str_arr(&r, "tracker_domains");
                                                    let cats = join_str_arr(&r, "include_categories");
                                                    let scope = match (doms.is_empty(), cats.is_empty()) {
                                                        (false, false) => format!("{doms} · {cats}"),
                                                        (false, true) => doms,
                                                        (true, false) => format!("Categories: {cats}"),
                                                        (true, true) => "All transfers".to_string(),
                                                    };
                                                    let min_m = i_field(&r, &["min_seeding_time_mins"]).max(0) as f64 / 60.0;
                                                    let max_m = r.get("max_seeding_time_mins").and_then(Value::as_i64);
                                                    let max_r = r.get("max_ratio").and_then(Value::as_f64);
                                                    let lim_str = format!(
                                                        "{} min{}{}",
                                                        format_seed_hours(min_m),
                                                        max_m.map(|m| format!(" / {} max", format_seed_hours(m as f64 / 60.0))).unwrap_or_default(),
                                                        max_r.map(|mr| format!(" / Ratio {mr:.2}")).unwrap_or_default(),
                                                    );
                                                    let cleanup = b_field(&r, &["cleanup"]);
                                                    let enabled = b_field(&r, &["enabled"]);
                                                    let id_del = id;

                                                    view! {
                                                        <tr>
                                                            <td><strong><SensitiveText text=name /></strong></td>
                                                            <td class="field-hint sensitive-text">{scope}</td>
                                                            <td class="mono">{lim_str}</td>
                                                            <td>
                                                                <StatusBadge
                                                                    tone={if cleanup { "warn" } else { "info" }}
                                                                    label={if cleanup { "Cleanup Enabled".to_string() } else { "Tag / Limit Only".to_string() }}
                                                                />
                                                            </td>
                                                            <td>
                                                                <StatusBadge
                                                                    tone={if enabled { "ok" } else { "info" }}
                                                                    label={if enabled { "Enabled".to_string() } else { "Paused".to_string() }}
                                                                />
                                                            </td>
                                                            <td>
                                                                <button
                                                                    class="btn xs danger"
                                                                    type="button"
                                                                    on:click=move |_| {
                                                                        let del_id = id_del.clone();
                                                                        spawn_local(async move {
                                                                            match api_delete(&format!("/api/v1/guardian/rules/share_limit/{}", url_encode(&del_id))).await {
                                                                                Ok(_) => {
                                                                                    app.toast("ok", "Share limit rule deleted");
                                                                                    app.trigger_refresh();
                                                                                }
                                                                                Err(e) => app.toast("danger", e.to_string()),
                                                                            }
                                                                        });
                                                                    }
                                                                >"Delete"</button>
                                                            </td>
                                                        </tr>
                                                    }
                                                }).collect_view()}
                                            </tbody>
                                        </table>
                                    </div>
                                </div>
                            })}

                            // Tagging Automation Rules
                            {(!auto_rules.is_empty()).then(|| view! {
                                <div class="subbox stack">
                                    <strong style="font-size:var(--text-sm);">{format!("Tag Automation Rules ({})", auto_rules.len())}</strong>
                                    <div class="table-wrap">
                                        <table>
                                            <thead>
                                                <tr>
                                                    <th>"Name"</th>
                                                    <th>"Rule Type"</th>
                                                    <th>"Action"</th>
                                                    <th>"Status"</th>
                                                    <th>"Actions"</th>
                                                </tr>
                                            </thead>
                                            <tbody>
                                                {auto_rules.into_iter().map(|r| {
                                                    let id = {
                                                        let s = s_field(&r, &["id"]).to_string();
                                                        if s.is_empty() { s_field(&r, &["name"]).to_string() } else { s }
                                                    };
                                                    let name = s_field(&r, &["name"]).to_string();
                                                    let kind = humanize_token(s_field(&r, &["rule_kind", "kind"]));
                                                    let add_tag = r.get("action").map(|a| s_field(a, &["add_tag"])).unwrap_or("");
                                                    let set_cat = r.get("action").map(|a| s_field(a, &["set_category"])).unwrap_or("");
                                                    let act_desc = match (add_tag.is_empty(), set_cat.is_empty()) {
                                                        (false, false) => format!("Tag '{add_tag}' · Category '{set_cat}'"),
                                                        (false, true) => format!("Add tag '{add_tag}'"),
                                                        (true, false) => format!("Set category '{set_cat}'"),
                                                        (true, true) => "Match only".to_string(),
                                                    };
                                                    let enabled = b_field(&r, &["enabled"]);
                                                    let id_del = id;

                                                    view! {
                                                        <tr>
                                                            <td><strong>{name}</strong></td>
                                                            <td><span class="badge">{kind}</span></td>
                                                            <td class="field-hint sensitive-text">{act_desc}</td>
                                                            <td>
                                                                <StatusBadge
                                                                    tone={if enabled { "ok" } else { "info" }}
                                                                    label={if enabled { "Enabled".to_string() } else { "Paused".to_string() }}
                                                                />
                                                            </td>
                                                            <td>
                                                                <button
                                                                    class="btn xs danger"
                                                                    type="button"
                                                                    on:click=move |_| {
                                                                        let del_id = id_del.clone();
                                                                        spawn_local(async move {
                                                                            match api_delete(&format!("/api/v1/guardian/rules/automation/{}", url_encode(&del_id))).await {
                                                                                Ok(_) => {
                                                                                    app.toast("ok", "Automation rule deleted");
                                                                                    app.trigger_refresh();
                                                                                }
                                                                                Err(e) => app.toast("danger", e.to_string()),
                                                                            }
                                                                        });
                                                                    }
                                                                >"Delete"</button>
                                                            </td>
                                                        </tr>
                                                    }
                                                }).collect_view()}
                                            </tbody>
                                        </table>
                                    </div>
                                </div>
                            })}

                            <RawJsonDetails value=raw label="Inspect raw rules JSON" />
                        </div>
                    }
                }}
            </div>
        </div>
    }
}

#[component]
fn OrphansTab(
    audit: RwSignal<Value>,
    orphans_val: RwSignal<Value>,
    orphan_scanning: RwSignal<bool>,
    orphan_scan_report: RwSignal<Option<Value>>,
    orphan_dry_purge_out: RwSignal<Option<Value>>,
) -> impl IntoView {
    let app = expect_context::<AppState>();
    let staging_id = RwSignal::new(Option::<String>::None);
    let restoring_id = RwSignal::new(Option::<String>::None);
    let purging_dry = RwSignal::new(false);
    let show_history = RwSignal::new(false);

    view! {
        <div class="stack">
            <div class="card">
                <div class="card-head">
                    <div>
                        <div class="card-title">"Orphans & .RecycleBin Staging"</div>
                        <div class="card-sub">"Unlinked files (nlink ≤ 1) in download roots are staged safely to .RecycleBin before TTL expiry purge"</div>
                    </div>
                    <div class="ops-action-bar">
                        <button
                            class="btn sm primary"
                            type="button"
                            disabled=move || orphan_scanning.get()
                            on:click=move |_| {
                                orphan_scanning.set(true);
                                spawn_local(async move {
                                    let res = api_post("/api/v1/guardian/orphans/scan", json!({})).await;
                                    let _ = orphan_scanning.try_set(false);
                                    match res {
                                        Ok(v) => {
                                            let aborted = b_field(&v, &["aborted"]);
                                            let found = i_field(&v, &["total_candidates", "found"]).max(0);
                                            let _ = orphan_scan_report.try_set(Some(v));
                                            if aborted {
                                                app.toast("warn", "Orphan scan aborted safely (fail-closed guard)");
                                            } else {
                                                app.toast("ok", format!("Orphan scan complete: {found} candidate(s)"));
                                            }
                                            app.trigger_refresh();
                                        }
                                        Err(e) => app.toast("danger", format!("Orphan scan failed: {e}")),
                                    }
                                });
                            }
                        >
                            {move || if orphan_scanning.get() { "Scanning..." } else { "Scan Orphans" }}
                        </button>
                        <button
                            class="btn sm"
                            type="button"
                            disabled=move || purging_dry.get()
                            on:click=move |_| {
                                purging_dry.set(true);
                                spawn_local(async move {
                                    let res = api_post("/api/v1/guardian/orphans/purge", json!({ "dry_run": true })).await;
                                    let _ = purging_dry.try_set(false);
                                    match res {
                                        Ok(v) => {
                                            let cnt = arr_field(&v, &["purged"]).len();
                                            let _ = orphan_dry_purge_out.try_set(Some(v));
                                            app.toast("ok", format!("Dry-run purge: {cnt} expired file(s) ready"));
                                        }
                                        Err(e) => app.toast("danger", format!("Dry-run purge failed: {e}")),
                                    }
                                });
                            }
                        >
                            {move || if purging_dry.get() { "Checking..." } else { "Preview Expired Purge" }}
                        </button>
                        <button
                            class="btn sm danger"
                            type="button"
                            on:click=move |_| {
                                let items = arr_field(&orphans_val.get_untracked(), &["items", "orphans"]).to_vec();
                                let staged_cnt = items
                                    .iter()
                                    .filter(|o| s_field(o, &["state"]).eq_ignore_ascii_case("staged"))
                                    .count();
                                app.danger_confirm.set(Some(DangerConfirmReq {
                                    title: "Purge Expired .RecycleBin Files".to_string(),
                                    subtitle: format!("{staged_cnt} file(s) currently staged in .RecycleBin"),
                                    blast_summary: "Permanently deletes staged .RecycleBin orphan files whose retention TTL has expired. Each file is re-checked for nlink <= 1 before unlinking.".to_string(),
                                    confirm_label: "Purge .RecycleBin".to_string(),
                                    ack_label: None,
                                    endpoint: "/api/v1/guardian/orphans/purge".to_string(),
                                    method: "POST".to_string(),
                                    payload: json!({ "dry_run": false }),
                                    on_done_msg: "Expired .RecycleBin files purged".to_string(),
                                }));
                            }
                        >
                            "Purge .RecycleBin"
                        </button>
                    </div>
                </div>

                // Scan Report Callout
                {move || orphan_scan_report.get().map(|rep| {
                    let aborted = b_field(&rep, &["aborted"]);
                    let reason = s_field(&rep, &["abort_reason"]).to_string();
                    let total = i_field(&rep, &["total_candidates", "found"]).max(0);
                    let empty_dirs = arr_field(&rep, &["empty_dirs"]).len();
                    let cls = if aborted { "ops-callout warn" } else { "ops-callout info" };
                    view! {
                        <div class=cls>
                            <div class="flex wrap">
                                <strong>{if aborted { "Orphan Scan Fail-Closed Guard:" } else { "Latest Orphan Scan:" }}</strong>
                                {if aborted {
                                    view! { <span>{if reason.is_empty() { "Backend hydration incomplete; scan aborted to protect active transfers.".to_string() } else { reason }}</span> }.into_any()
                                } else {
                                    view! {
                                        <span class="flex wrap">
                                            <span class="badge mono">{format!("Candidates: {total}")}</span>
                                            <span class="badge mono">{format!("Empty dirs: {empty_dirs}")}</span>
                                        </span>
                                    }.into_any()
                                }}
                            </div>
                            <button class="btn xs ghost" type="button" on:click=move |_| orphan_scan_report.set(None)>
                                <Icon kind=IconKind::Close size=13 />
                                <span>"Dismiss"</span>
                            </button>
                        </div>
                    }
                })}

                // Dry-Run Purge Callout
                {move || orphan_dry_purge_out.get().map(|rep| {
                    let purged = arr_field(&rep, &["purged"]).to_vec();
                    let skipped = arr_field(&rep, &["skipped"]).len();
                    view! {
                        <div class={if purged.is_empty() { "ops-callout ok" } else { "ops-callout warn" }}>
                            <div class="stack" style="flex:1 1 260px;gap:4px;">
                                <div class="flex wrap">
                                    <strong>"Expired .RecycleBin Purge Preview (Dry-Run):"</strong>
                                    <span class="badge mono">{format!("Would purge: {}", purged.len())}</span>
                                    <span class="badge mono">{format!("Skipped: {skipped}")}</span>
                                </div>
                                {(!purged.is_empty()).then(|| view! {
                                    <div class="field-hint mono sensitive-text">
                                        {purged.iter().filter_map(Value::as_str).take(5).collect::<Vec<_>>().join(" · ")}
                                    </div>
                                })}
                            </div>
                            <button class="btn xs ghost" type="button" on:click=move |_| orphan_dry_purge_out.set(None)>
                                <Icon kind=IconKind::Close size=13 />
                                <span>"Dismiss"</span>
                            </button>
                        </div>
                    }
                })}

                {move || {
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

                    view! {
                        <div class="stack">
                            // Detected Orphans Table
                            <div class="subbox stack">
                                <div class="row">
                                    <strong style="font-size:var(--text-sm);">{format!("Detected Orphan Files ({})", detected.len())}</strong>
                                    <span class="field-hint">"Files on disk unreferenced by transfers, library, or cross-seeds"</span>
                                </div>
                                {if detected.is_empty() {
                                    if !audit_orphan_paths.is_empty() {
                                        view! {
                                            <div class="ops-callout info">
                                                <span>{format!("Audit noted {} unlinked file(s) in download roots. Click Scan Orphans above to inspect inodes and enable staging.", audit_orphan_paths.len())}</span>
                                            </div>
                                        }.into_any()
                                    } else {
                                        view! {
                                            <EmptyState
                                                title="No detected orphan files".to_string()
                                                detail="Click Scan Orphans to scan download roots with fail-closed inode protection.".to_string()
                                            />
                                        }.into_any()
                                    }
                                } else {
                                    view! {
                                        <div class="table-wrap" style="max-height:320px;">
                                            <table>
                                                <thead>
                                                    <tr>
                                                        <th>"Original Path"</th>
                                                        <th>"Size"</th>
                                                        <th>"Disk Links"</th>
                                                        <th>"First Seen"</th>
                                                        <th>"Action"</th>
                                                    </tr>
                                                </thead>
                                                <tbody>
                                                    {detected.into_iter().map(|o| {
                                                        let id = s_field(&o, &["id"]).to_string();
                                                        let id_act = id.clone();
                                                        let id_lbl = id.clone();
                                                        let id_cmp = id;
                                                        let path = s_field(&o, &["original_path", "path"]).to_string();
                                                        let sz = fmt_bytes(i_field(&o, &["size_bytes", "size"]).max(0) as u64);
                                                        let nlink = i_field(&o, &["nlink_at_scan", "nlink"]).max(1);
                                                        let seen = s_field(&o, &["first_seen_at", "modified_at", "updated_at"]);
                                                        view! {
                                                            <tr>
                                                                <td class="mono"><SensitiveText text=path /></td>
                                                                <td class="mono">{sz}</td>
                                                                <td class="mono">{format!("{nlink} ({})", if nlink > 1 { "shared" } else { "unshared" })}</td>
                                                                <td>{time_cell(seen)}</td>
                                                                <td>
                                                                    <button
                                                                        class="btn xs warning"
                                                                        type="button"
                                                                        disabled=move || staging_id.get().as_deref() == Some(id_cmp.as_str())
                                                                        on:click=move |_| {
                                                                            let oid = id_act.clone();
                                                                            staging_id.set(Some(oid.clone()));
                                                                            spawn_local(async move {
                                                                                let res = api_post(
                                                                                    "/api/v1/guardian/orphans/stage",
                                                                                    json!({ "ids": [oid], "dry_run": false }),
                                                                                )
                                                                                .await;
                                                                                let _ = staging_id.try_set(None);
                                                                                match res {
                                                                                    Ok(v) => {
                                                                                        let staged_n = arr_field(&v, &["staged"]).len();
                                                                                        let skipped_n = arr_field(&v, &["skipped"]).len();
                                                                                        if b_field(&v, &["dry_run"]) {
                                                                                            app.toast("warn", format!("Dry-run policy active: {staged_n} would stage, {skipped_n} skipped"));
                                                                                        } else if staged_n > 0 {
                                                                                            app.toast("ok", format!("Staged {staged_n} file(s) to .RecycleBin"));
                                                                                            app.trigger_refresh();
                                                                                        } else {
                                                                                            let first_skip = arr_field(&v, &["skipped"])
                                                                                                .first()
                                                                                                .and_then(Value::as_str)
                                                                                                .unwrap_or("file protected or skipped");
                                                                                            app.toast("warn", format!("Skipped: {first_skip}"));
                                                                                        }
                                                                                    }
                                                                                    Err(e) => app.toast("danger", format!("Stage failed: {e}")),
                                                                                }
                                                                            });
                                                                        }
                                                                    >
                                                                        {move || {
                                                                            if staging_id.get().as_deref() == Some(id_lbl.as_str()) {
                                                                                "Staging..."
                                                                            } else {
                                                                                "Stage to .RecycleBin"
                                                                            }
                                                                        }}
                                                                    </button>
                                                                </td>
                                                            </tr>
                                                        }
                                                    }).collect_view()}
                                                </tbody>
                                            </table>
                                        </div>
                                    }.into_any()
                                }}
                            </div>

                            // Staged .RecycleBin Table
                            <div class="subbox stack">
                                <div class="row">
                                    <strong style="font-size:var(--text-sm);">{format!(".RecycleBin Staged Files ({})", staged.len())}</strong>
                                    <span class="field-hint">"Reversible staging — click Restore to move a file back to its original path"</span>
                                </div>
                                {if staged.is_empty() {
                                    view! {
                                        <EmptyState
                                            title="No files staged in .RecycleBin".to_string()
                                            detail="Staged orphans wait here until their retention TTL expires or you restore them.".to_string()
                                        />
                                    }.into_any()
                                } else {
                                    view! {
                                        <div class="table-wrap" style="max-height:320px;">
                                            <table>
                                                <thead>
                                                    <tr>
                                                        <th>"Original Path"</th>
                                                        <th>"Staged Path"</th>
                                                        <th>"Size"</th>
                                                        <th>"Staged"</th>
                                                        <th>"Purge After"</th>
                                                        <th>"Action"</th>
                                                    </tr>
                                                </thead>
                                                <tbody>
                                                    {staged.into_iter().map(|o| {
                                                        let id = s_field(&o, &["id"]).to_string();
                                                        let id_act = id.clone();
                                                        let id_lbl = id.clone();
                                                        let id_cmp = id;
                                                        let orig = s_field(&o, &["original_path"]).to_string();
                                                        let stg = s_field(&o, &["staged_path"]).to_string();
                                                        let sz = fmt_bytes(i_field(&o, &["size_bytes", "size"]).max(0) as u64);
                                                        let staged_at = s_field(&o, &["staged_at"]);
                                                        let purge_after = s_field(&o, &["purge_after"]);
                                                        view! {
                                                            <tr>
                                                                <td class="mono"><SensitiveText text=orig /></td>
                                                                <td class="mono"><SensitiveText text={if stg.is_empty() { "—".to_string() } else { stg }} /></td>
                                                                <td class="mono">{sz}</td>
                                                                <td>{time_cell(staged_at)}</td>
                                                                <td>{time_cell(purge_after)}</td>
                                                                <td>
                                                                    <button
                                                                        class="btn xs primary"
                                                                        type="button"
                                                                        disabled=move || restoring_id.get().as_deref() == Some(id_cmp.as_str())
                                                                        on:click=move |_| {
                                                                            let oid = id_act.clone();
                                                                            restoring_id.set(Some(oid.clone()));
                                                                            spawn_local(async move {
                                                                                let res = api_post(
                                                                                    &format!("/api/v1/guardian/orphans/{}/restore", url_encode(&oid)),
                                                                                    json!({}),
                                                                                )
                                                                                .await;
                                                                                let _ = restoring_id.try_set(None);
                                                                                match res {
                                                                                    Ok(_) => {
                                                                                        app.toast("ok", "Orphan restored to original path");
                                                                                        app.trigger_refresh();
                                                                                    }
                                                                                    Err(e) => app.toast("danger", format!("Restore failed: {e}")),
                                                                                }
                                                                            });
                                                                        }
                                                                    >
                                                                        {move || {
                                                                            if restoring_id.get().as_deref() == Some(id_lbl.as_str()) {
                                                                                "Restoring..."
                                                                            } else {
                                                                                "Restore"
                                                                            }
                                                                        }}
                                                                    </button>
                                                                </td>
                                                            </tr>
                                                        }
                                                    }).collect_view()}
                                                </tbody>
                                            </table>
                                        </div>
                                    }.into_any()
                                }}
                            </div>

                            // Optional History of Restored/Purged Records
                            {(!past.is_empty()).then(|| {
                                let past_len = past.len();
                                let past_sv = StoredValue::new(past);
                                view! {
                                    <div class="subbox stack">
                                        <div class="row">
                                            <span class="field-hint">{format!("{past_len} completed orphan record(s) (restored / purged)")}</span>
                                            <button class="btn xs" type="button" on:click=move |_| show_history.update(|v| *v = !*v)>
                                                {move || if show_history.get() { "Hide History" } else { "Show History" }}
                                            </button>
                                        </div>
                                        <Show when=move || show_history.get()>
                                            <div class="table-wrap" style="max-height:220px;">
                                                <table>
                                                    <thead><tr><th>"Original Path"</th><th>"State"</th><th>"Size"</th><th>"Updated"</th></tr></thead>
                                                    <tbody>
                                                        {past_sv.get_value().into_iter().take(50).map(|o| {
                                                            let path = s_field(&o, &["original_path"]).to_string();
                                                            let (st_tone, st_icon, st_lbl) = humanize_orphan_state(s_field(&o, &["state"]));
                                                            let sz = fmt_bytes(i_field(&o, &["size_bytes", "size"]).max(0) as u64);
                                                            let upd = s_field(&o, &["updated_at"]).to_string();
                                                            view! {
                                                                <tr>
                                                                    <td class="mono"><SensitiveText text=path /></td>
                                                                    <td><StatusBadge tone=st_tone icon=st_icon label=st_lbl /></td>
                                                                    <td class="mono">{sz}</td>
                                                                    <td>{time_cell(&upd)}</td>
                                                                </tr>
                                                            }
                                                        }).collect_view()}
                                                    </tbody>
                                                </table>
                                            </div>
                                        </Show>
                                    </div>
                                }
                            })}

                            <RawJsonDetails value=raw label="Inspect raw orphans JSON" />
                        </div>
                    }
                }}
            </div>
        </div>
    }
}

#[component]
fn BtnSyncIntelTab(
    btn_account: RwSignal<Value>,
    btn_sync_out: RwSignal<Value>,
    btn_intel_out: RwSignal<Value>,
    btn_xseed_hashes: RwSignal<String>,
    btn_xseed_out: RwSignal<Value>,
) -> impl IntoView {
    let app = expect_context::<AppState>();
    let syncing = RwSignal::new(false);
    let intel_loading = RwSignal::new(false);
    let xseed_scanning = RwSignal::new(false);
    let intel_feed_tab = RwSignal::new("news".to_string()); // news | tv_news | blog | inbox

    view! {
        <div class="stack">
            // BTN Account & H&R Live Sync Card
            <div class="card">
                <div class="card-head">
                    <div>
                        <div class="card-title">"BTN Account & H&R Live Sync"</div>
                        <div class="card-sub">"Quota-guarded JSON-RPC sync (150/hr budget, zero HTML crawling)"</div>
                    </div>
                    <div class="ops-action-bar">
                        <button
                            class="btn sm primary"
                            type="button"
                            disabled=move || syncing.get()
                            on:click=move |_| {
                                syncing.set(true);
                                spawn_local(async move {
                                    let res = api_post("/api/v1/guardian/btn-sync", json!({})).await;
                                    let _ = syncing.try_set(false);
                                    match res {
                                        Ok(v) => {
                                            let _ = btn_sync_out.try_set(v);
                                            if let Ok(acc) = api_get("/api/v1/guardian/btn-account").await {
                                                let _ = btn_account.try_set(acc);
                                            }
                                            app.toast("ok", "BTN account & H&R synced");
                                        }
                                        Err(e) => app.toast("danger", e.to_string()),
                                    }
                                });
                            }
                        >
                            {move || if syncing.get() { "Syncing..." } else { "Sync Account Now" }}
                        </button>
                        <button
                            class="btn sm"
                            type="button"
                            disabled=move || intel_loading.get()
                            on:click=move |_| {
                                intel_loading.set(true);
                                spawn_local(async move {
                                    let res = api_get("/api/v1/guardian/btn-intel").await;
                                    let _ = intel_loading.try_set(false);
                                    match res {
                                        Ok(v) => {
                                            let _ = btn_intel_out.try_set(v);
                                            app.toast("ok", "BTN intel loaded");
                                        }
                                        Err(e) => app.toast("danger", e.to_string()),
                                    }
                                });
                            }
                        >
                            {move || if intel_loading.get() { "Loading Intel..." } else { "Load BTN Intel" }}
                        </button>
                    </div>
                </div>

                {move || {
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
                        acc_obj.map(|a| i_field(a, &["hnr_count"]).max(0)).unwrap_or(0)
                    };
                    let bonus_points = if !sync_rep.is_null() && sync_rep.get("bonus_points").is_some() {
                        f_field(&sync_rep, &["bonus_points"])
                    } else {
                        acc_obj.map(|a| f_field(a, &["bonus_points"])).unwrap_or(0.0)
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

                    view! {
                        <div class="stack">
                            <div class="flex wrap" style="gap:6px;">
                                <StatusBadge
                                    tone={if configured { "ok" } else { "warn" }}
                                    icon={if configured { IconKind::Check } else { IconKind::Warn }}
                                    label={if configured { "BTN API Key Configured".to_string() } else { "BTN API Key Not Set (btn.api_key)".to_string() }}
                                />
                                <StatusBadge
                                    tone={if horizon_ok { "ok" } else { "info" }}
                                    label={if horizon_ok { "Horizon RPC Ready".to_string() } else { "Horizon RPC Offline".to_string() }}
                                />
                                <StatusBadge
                                    tone={if xseed_ok { "ok" } else { "info" }}
                                    label={if xseed_ok { "Cross-Seed RPC Ready".to_string() } else { "Cross-Seed RPC Offline".to_string() }}
                                />
                                {(!synced_at.is_empty()).then(|| view! {
                                    <span class="badge mono">{format!("Last synced: {}", short_iso_time(&synced_at))}</span>
                                })}
                            </div>

                            {(!acc_resp.is_null() && !configured).then(|| view! {
                                <div class="ops-callout info">
                                    <span>"Configure secret `btn.api_key` in Settings → Secrets Vault to enable quota-guarded BTN H&R monitoring and intel feeds."</span>
                                </div>
                            })}

                            {(!alerts.is_empty()).then(|| view! {
                                <div class="ops-callout danger" role="alert">
                                    <div class="stack" style="gap:4px;">
                                        <strong>{format!("Active BTN Alerts ({})", alerts.len())}</strong>
                                        {alerts.into_iter().filter_map(|v| v.as_str().map(ToString::to_string)).map(|msg| {
                                            view! { <div class="sensitive-text">{msg}</div> }
                                        }).collect_view()}
                                    </div>
                                </div>
                            })}

                            <div class="kpi-grid">
                                <KpiCard
                                    label="User Class".to_string()
                                    value=user_class
                                    detail="broadcasthe.net".to_string()
                                />
                                <KpiCard
                                    label="Active H&Rs".to_string()
                                    value=hnr_count.to_string()
                                    detail={if hnr_count == 0 {
                                        "Good standing".to_string()
                                    } else if hnr_count > 15 {
                                        "CRITICAL: >15 disables account".to_string()
                                    } else {
                                        "Halts BP earning until cleared".to_string()
                                    }}
                                    tone={if hnr_count > 15 { "danger" } else if hnr_count > 0 { "warn" } else { "ok" }}
                                />
                                <KpiCard
                                    label="Bonus Points".to_string()
                                    value=fmt_grouped_int(bonus_points.round() as i64)
                                    detail=format!("{} lumens", fmt_grouped_int(lumens.round() as i64))
                                />
                                <KpiCard
                                    label="Recent Snatches".to_string()
                                    value=snatches.to_string()
                                    detail="Tracked in Monarr DB".to_string()
                                />
                            </div>
                        </div>
                    }
                }}

                // BTN Intel Feeds Panel
                {move || {
                    let intel = btn_intel_out.get();
                    if intel.is_null() {
                        return ().into_any();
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

                    view! {
                        <div class="subbox stack">
                            <div class="row">
                                <div class="flex wrap">
                                    <strong style="font-size:var(--text-sm);">"BTN Site Intel"</strong>
                                    {(!fetched_at.is_empty()).then(|| view! {
                                        <span class="field-hint mono">{format!("Fetched {}", short_iso_time(&fetched_at))}</span>
                                    })}
                                </div>
                                <div class="segmented">
                                    {[
                                        ("news", format!("News ({})", news.len())),
                                        ("tv_news", format!("TV News ({})", tv_news.len())),
                                        ("blog", format!("Blog ({})", blog.len())),
                                        ("inbox", format!("Inbox ({unread} unread)")),
                                    ]
                                    .into_iter()
                                    .map(|(k, lbl)| {
                                        let ks = k.to_string();
                                        let kcmp = ks.clone();
                                        view! {
                                            <button
                                                class=move || if intel_feed_tab.get() == kcmp { "seg-btn active" } else { "seg-btn" }
                                                type="button"
                                                on:click=move |_| intel_feed_tab.set(ks.clone())
                                            >{lbl}</button>
                                        }
                                    })
                                    .collect_view()}
                                </div>
                            </div>

                            {(!errors_map.is_empty()).then(|| view! {
                                <div class="ops-callout warn">
                                    <div class="stack" style="gap:4px;">
                                        <strong>"Feed Warnings"</strong>
                                        {errors_map.into_iter().map(|(k, v)| {
                                            view! {
                                                <div class="field-hint">{format!("{}: {}", humanize_token(&k), v.as_str().unwrap_or(""))}</div>
                                            }
                                        }).collect_view()}
                                    </div>
                                </div>
                            })}

                            {if active_tab == "inbox" {
                                if convs.is_empty() {
                                    view! { <div class="field-hint">"No BTN inbox conversations returned."</div> }.into_any()
                                } else {
                                    view! {
                                        <div class="ops-scroll-list">
                                            {convs.into_iter().map(|c| {
                                                let subj = s_field(&c, &["subject"]).to_string();
                                                let is_unread = b_field(&c, &["unread"]);
                                                let is_sys = b_field(&c, &["is_system_notice"]);
                                                let is_sticky = b_field(&c, &["sticky"]);
                                                let dt = c.get("date_unix").and_then(Value::as_i64).map(format_unix_ts).unwrap_or_else(|| "—".to_string());
                                                view! {
                                                    <div class="ops-job-row">
                                                        <div class="row">
                                                            <strong class="sensitive-text">{subj}</strong>
                                                            <div class="flex wrap">
                                                                {is_unread.then(|| view! { <StatusBadge tone="warn" label="Unread".to_string() /> })}
                                                                {is_sys.then(|| view! { <span class="badge info">"System Notice"</span> })}
                                                                {is_sticky.then(|| view! { <span class="badge">"Sticky"</span> })}
                                                                <span class="field-hint mono">{dt}</span>
                                                            </div>
                                                        </div>
                                                    </div>
                                                }
                                            }).collect_view()}
                                        </div>
                                    }.into_any()
                                }
                            } else if posts.is_empty() {
                                view! { <div class="field-hint">"No posts returned for this feed."</div> }.into_any()
                            } else {
                                view! {
                                    <div class="ops-scroll-list">
                                        {posts.into_iter().map(|p| {
                                            let title = s_field(&p, &["title"]).to_string();
                                            let excerpt = s_field(&p, &["excerpt"]).to_string();
                                            let author = s_field(&p, &["author"]).to_string();
                                            let ts = p.get("time_unix").and_then(Value::as_i64).map(format_unix_ts).unwrap_or_default();
                                            view! {
                                                <div class="ops-job-row">
                                                    <div class="row">
                                                        <strong>{title}</strong>
                                                        <div class="flex wrap">
                                                            {(!author.is_empty()).then(|| view! { <span class="badge">{author}</span> })}
                                                            {(!ts.is_empty()).then(|| view! { <span class="field-hint mono">{ts}</span> })}
                                                        </div>
                                                    </div>
                                                    {(!excerpt.is_empty()).then(|| view! { <div class="field-hint">{excerpt}</div> })}
                                                </div>
                                            }
                                        }).collect_view()}
                                    </div>
                                }.into_any()
                            }}

                            {(!user_stats.is_empty()).then(|| view! {
                                <div class="flex wrap" style="gap:6px;">
                                    <span class="field-label">"Class Counts:"</span>
                                    {user_stats.into_iter().map(|us| {
                                        let cls_name = s_field(&us, &["class"]).to_string();
                                        let cnt = i_field(&us, &["count"]).max(0);
                                        view! { <span class="badge mono">{format!("{cls_name}: {cnt}")}</span> }
                                    }).collect_view()}
                                </div>
                            })}

                            <RawJsonDetails value=intel label="Inspect raw BTN intel JSON" />
                        </div>
                    }.into_any()
                }}
            </div>

            // Pre-2023 BTN Infohash Cross-Seed Scanner
            <div class="card">
                <div class="card-head">
                    <div>
                        <div class="card-title">"Pre-2023 BTN Infohash Cross-Seed Scanner"</div>
                        <div class="card-sub">"Checks SHA-1 hashes via BTN RPC and flags cross-tracker collisions that require an isolated client"</div>
                    </div>
                </div>
                <div class="ops-filter-bar">
                    <input
                        type="text"
                        style="flex:1 1 280px;max-width:none;"
                        placeholder="Optional 40-char SHA-1 hashes (comma-separated, leave blank to scan seeding transfers)..."
                        aria-label="Infohashes to scan on BTN"
                        prop:value=move || btn_xseed_hashes.get()
                        on:input=move |ev| btn_xseed_hashes.set(event_target_value(&ev))
                    />
                    <button
                        class="btn sm primary"
                        type="button"
                        disabled=move || xseed_scanning.get()
                        on:click=move |_| {
                            let h = btn_xseed_hashes.get_untracked();
                            xseed_scanning.set(true);
                            spawn_local(async move {
                                let hashes: Vec<String> = h
                                    .split(|c: char| c == ',' || c.is_whitespace())
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(ToString::to_string)
                                    .collect();
                                let res = api_post("/api/v1/crossseed/btn-hashes", json!({ "hashes": hashes })).await;
                                let _ = xseed_scanning.try_set(false);
                                match res {
                                    Ok(v) => {
                                        let _ = btn_xseed_out.try_set(v);
                                        app.toast("ok", "BTN infohash scan complete");
                                    }
                                    Err(e) => app.toast("danger", e.to_string()),
                                }
                            });
                        }
                    >
                        {move || if xseed_scanning.get() { "Scanning..." } else { "Scan Transfers" }}
                    </button>
                </div>

                {move || {
                    let out = btn_xseed_out.get();
                    if out.is_null() {
                        return view! {
                            <EmptyState
                                title="Ready to scan BTN infohashes".to_string()
                                detail="Enter 40-char SHA-1 infohashes above or run a full scan across active seeding transfers.".to_string()
                            />
                        }.into_any();
                    }
                    let queried = i_field(&out, &["queried_hashes"]).max(0);
                    let matched = i_field(&out, &["matched_on_btn"]).max(0);
                    let safe = i_field(&out, &["safe_candidates"]).max(0);
                    let snatched = i_field(&out, &["already_snatched"]).max(0);
                    let collisions = i_field(&out, &["collision_blocked"]).max(0);
                    let hits = arr_field(&out, &["hits"]).to_vec();

                    view! {
                        <div class="stack">
                            <div class="flex wrap" style="gap:6px;">
                                <span class="badge mono">{format!("Queried: {queried}")}</span>
                                <span class="badge info mono">{format!("Matched: {matched}")}</span>
                                <span class="badge ok mono">{format!("Safe Candidates: {safe}")}</span>
                                <span class="badge mono">{format!("Already Snatched: {snatched}")}</span>
                                <span class={if collisions > 0 { "badge danger mono" } else { "badge mono" }}>
                                    {format!("Collisions Blocked: {collisions}")}
                                </span>
                            </div>

                            {if hits.is_empty() {
                                view! { <div class="field-hint">"No matching BTN releases found for the queried infohashes."</div> }.into_any()
                            } else {
                                view! {
                                    <div class="table-wrap" style="max-height:340px;">
                                        <table>
                                            <thead>
                                                <tr>
                                                    <th>"Release / Series"</th>
                                                    <th>"Infohash"</th>
                                                    <th>"Size / Seeders"</th>
                                                    <th>"Disposition"</th>
                                                    <th>"Notes"</th>
                                                </tr>
                                            </thead>
                                            <tbody>
                                                {hits.into_iter().map(|hit| {
                                                    let rel = s_field(&hit, &["release_name", "series"]).to_string();
                                                    let series = s_field(&hit, &["series"]).to_string();
                                                    let ih = s_field(&hit, &["info_hash"]).to_string();
                                                    let sz = fmt_bytes(i_field(&hit, &["size_bytes"]).max(0) as u64);
                                                    let seeders = hit.get("seeders").and_then(Value::as_u64);
                                                    let (d_tone, d_icon, d_lbl) = humanize_xseed_disposition(s_field(&hit, &["disposition"]));
                                                    let note = s_field(&hit, &["note"]).to_string();
                                                    let conflict_trk = s_field(&hit, &["conflicting_tracker"]).to_string();
                                                    let conflict_bkd = s_field(&hit, &["conflicting_backend"]).to_string();

                                                    view! {
                                                        <tr>
                                                            <td>
                                                                <div class="stack" style="gap:2px;">
                                                                    <SensitiveText text=rel />
                                                                    {(!series.is_empty()).then(|| view! {
                                                                        <span class="field-hint sensitive-text">{series}</span>
                                                                    })}
                                                                </div>
                                                            </td>
                                                            <td class="mono" title=ih.clone()>
                                                                <SensitiveText text=short_hash_label(&ih) />
                                                            </td>
                                                            <td class="mono">
                                                                {match seeders {
                                                                    Some(s) => format!("{sz} · {s} seeders"),
                                                                    None => sz,
                                                                }}
                                                            </td>
                                                            <td><StatusBadge tone=d_tone icon=d_icon label=d_lbl /></td>
                                                            <td>
                                                                <div class="stack" style="gap:2px;">
                                                                    {(!conflict_trk.is_empty()).then(|| view! {
                                                                        <span class="badge danger sensitive-text">{format!("{conflict_trk} ({conflict_bkd})")}</span>
                                                                    })}
                                                                    <span class="field-hint sensitive-text">{note}</span>
                                                                </div>
                                                            </td>
                                                        </tr>
                                                    }
                                                }).collect_view()}
                                            </tbody>
                                        </table>
                                    </div>
                                }.into_any()
                            }}

                            <RawJsonDetails value=out label="Inspect raw cross-seed scan JSON" />
                        </div>
                    }.into_any()
                }}
            </div>
        </div>
    }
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
        format!(
            " Hardlink warning: {hardlink_cnt} of {cnt} selected transfer(s) report shared hardlinks (nlink > 1); {total_hl_prot} hardlink-protected transfer(s) in audit."
        )
    } else if total_hl_prot > 0 {
        format!(
            " Hardlink safety: 0 selected transfer(s) report shared links; {total_hl_prot} hardlink-protected transfer(s) remain untouched."
        )
    } else {
        " Hardlink safety: shared library/cross-seed inodes (nlink > 1) are verified before unlinking.".to_string()
    };

    app.danger_confirm.set(Some(DangerConfirmReq {
        title,
        subtitle: format!("Targets: {cnt} selected transfer(s) · Policy: {policy_label}"),
        blast_summary: format!(
            "Scope: {cnt} approved transfer(s) with zero HnR obligations. Effective policy: {policy_desc}.{hl_warn}"
        ),
        confirm_label: format!("Approve & Prune ({cnt})"),
        ack_label: None,
        endpoint: "/api/v1/guardian/prune".to_string(),
        method: "POST".to_string(),
        payload: json!({ "dry_run": false, "info_hashes": hashes, "delete_policy": pol }),
        on_done_msg: format!("Approved {cnt} prune(s) executed"),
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
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => {
                    first.to_uppercase().collect::<String>() + &chars.as_str().to_ascii_lowercase()
                }
                None => String::new(),
            }
        })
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
            format!("{d}d {h}h")
        } else {
            format!("{d}d")
        }
    } else if hours >= 1.0 {
        format!("{hours:.1}h")
    } else {
        let mins = (hours * 60.0).round().max(1.0) as u64;
        format!("{mins}m")
    }
}

fn format_disk_links(v: &Value) -> (bool, String) {
    let shared = i_field(v, &["shared_hardlinks"]).max(0);
    let nlink = i_field(v, &["nlink", "links"]).max(0);
    if shared > 0 {
        (true, format!("{shared} (shared)"))
    } else if nlink > 1 {
        (true, format!("{nlink} (shared)"))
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
        format!("{prefix}...")
    } else {
        t.to_string()
    }
}

fn format_unix_ts(secs: i64) -> String {
    if secs <= 0 {
        return "—".to_string();
    }
    let d = js_sys::Date::new(&JsValue::from_f64((secs as f64) * 1000.0));
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        d.get_full_year(),
        d.get_month() + 1,
        d.get_date(),
        d.get_hours(),
        d.get_minutes(),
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
        return view! { <span class="field-hint">"—"</span> }.into_any();
    }
    view! {
        <div class="time-cell" title=tip>
            {(!rel.is_empty()).then(|| view! { <span class="time-rel">{rel}</span> })}
            {(!local.is_empty()).then(|| view! { <span class="time-local">{local}</span> })}
        </div>
    }
    .into_any()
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
