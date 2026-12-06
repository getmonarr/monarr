use crate::api::{
    api_get, api_patch, api_post, arr_field, b_field, f_field, i_field, s_field, short_iso_time,
    url_encode,
};
use crate::components::modals::ui_kit as k;
use crate::components::primitives::{
    EmptyState, KpiCard, SensitiveText, StatusBadge, StructuredData,
};
use crate::state::{AppState, DangerConfirmReq, LiveTvSubTab, OpsTab, Route, SettingsTab};
use leptos::prelude::*;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use wasm_bindgen_futures::spawn_local;

#[component]
pub fn OpsView(tab: Signal<OpsTab>) -> impl IntoView {
    let app = expect_context::<AppState>();

    view! {
        <div>
            <div class="subnav-bar">
                <div class="subnav-tabs">
                    {[(OpsTab::Guardian, "HnR Guardian & BTN"),
                      (OpsTab::Automation, "Automation, IRC & Retention"),
                      (OpsTab::Plex, "Plex Server")]
                        .into_iter()
                        .map(|(t, lbl)| {
                            view! {
                                <button
                                    class=move || if tab.get() == t { "subnav-tab active" } else { "subnav-tab" }
                                    type="button"
                                    on:click=move |_| app.navigate(Route::Ops(t))
                                >{lbl}</button>
                            }
                        })
                        .collect_view()}
                    <Show when=move || app.is_module_compiled("live-tv")>
                        <button
                            class=move || {
                                if matches!(tab.get(), OpsTab::LiveTv(_)) {
                                    "subnav-tab active"
                                } else {
                                    "subnav-tab"
                                }
                            }
                            type="button"
                            on:click=move |_| app.navigate(Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Dashboard)))
                        >"Live TV"</button>
                    </Show>
                </div>
            </div>

            {move || match tab.get() {
                OpsTab::Guardian => view! { <GuardianWorkspace /> }.into_any(),
                OpsTab::Automation => view! { <AutomationWorkspace /> }.into_any(),
                OpsTab::Plex => view! { <PlexWorkspace /> }.into_any(),
                OpsTab::LiveTv(sub) => {
                    if !app.is_module_compiled("live-tv") {
                        if app.modules.get().is_empty() {
                            return view! {
                                <div class="page-wrap">
                                    <EmptyState
                                        title="Checking Live TV module status...".to_string()
                                        detail="Waiting for runtime module manifest before initializing Live TV.".to_string()
                                    />
                                </div>
                            }
                            .into_any();
                        }
                        return view! {
                            <div class="page-wrap">
                                <div class="banner warn" role="alert">
                                    <div class="flex wrap">
                                        <StatusBadge tone="warn" label="Live TV Not Compiled".to_string() />
                                        <span class="field-hint">
                                            "This build excludes the live-tv module. Live TV streams, EPG, and HDHomeRun/XC endpoints are offline."
                                        </span>
                                    </div>
                                    <button
                                        class="btn sm primary"
                                        type="button"
                                        on:click=move |_| app.navigate(Route::Settings(SettingsTab::Setup))
                                    >
                                        "Open Setup & Modules"
                                    </button>
                                </div>
                                <EmptyState
                                    title="Live TV module is not compiled in this build".to_string()
                                    detail="Use HnR Guardian, Automation, or Plex Server above, or deploy a build with the live-tv feature enabled.".to_string()
                                />
                            </div>
                        }
                        .into_any();
                    }
                    let sub_sig = Signal::derive(move || match tab.get() {
                        OpsTab::LiveTv(cur) => cur,
                        _ => sub,
                    });
                    view! { <crate::views::livetv::LiveTvWorkspace sub=sub_sig /> }.into_any()
                }
            }}
        </div>
    }
}

#[component]
fn GuardianWorkspace() -> impl IntoView {
    let app = expect_context::<AppState>();
    let audit = RwSignal::new(Value::Null);
    let history = RwSignal::new(Vec::<Value>::new());
    let rules_val = RwSignal::new(Value::Null);
    let orphans_val = RwSignal::new(Value::Null);
    let sub = RwSignal::new("audit".to_string()); // audit | rules | orphans | btn
    let search = RwSignal::new(String::new());
    let delete_policy = RwSignal::new("safe_hardlink".to_string());
    let selected_prunes = RwSignal::new(BTreeSet::<String>::new());
    let btn_sync_out = RwSignal::new(Value::Null);
    let btn_intel_out = RwSignal::new(Value::Null);
    let btn_xseed_hashes = RwSignal::new(String::new());
    let btn_xseed_out = RwSignal::new(Value::Null);

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/guardian/audit").await {
                audit.set(v);
            }
            if let Ok(v) = api_get("/api/v1/guardian/history").await {
                history.set(arr_field(&v, &["entries", "history", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/guardian/rules").await {
                rules_val.set(v);
            }
            if let Ok(v) = api_get("/api/v1/guardian/orphans").await {
                orphans_val.set(v);
            }
        });
    });

    view! {
        <div class="page-wrap">
            <div class="toolbar">
                <div class="toolbar-group">
                    <div class="segmented">
                        {["audit", "rules", "orphans", "btn"].into_iter().map(|s| {
                            let ss = s.to_string();
                            let scmp = ss.clone();
                            let lbl = match s { "rules" => "Share Limits & Rules", "orphans" => "Orphans & RecycleBin", "btn" => "BTN Sync & Intel", _ => "Audit & Prune" };
                            view! { <button class=move || if sub.get() == scmp { "seg-btn active" } else { "seg-btn" } type="button" on:click=move |_| sub.set(ss.clone())>{lbl}</button> }
                        }).collect_view()}
                    </div>
                    <button class="btn sm" type="button" on:click=move |_| {
                        spawn_local(async move {
                            match api_post("/api/v1/storage/scan", json!({})).await {
                                Ok(_) => {
                                    app.toast("ok", "Disk inode scan complete");
                                    app.trigger_refresh();
                                }
                                Err(e) => app.toast("danger", format!("Inode scan failed: {e}")),
                            }
                        });
                    }>"Scan Inodes"</button>
                    <button class="btn sm" type="button" on:click=move |_| {
                        let pol = delete_policy.get_untracked();
                        spawn_local(async move {
                            match api_post("/api/v1/guardian/prune", json!({ "dry_run": true, "delete_policy": pol })).await {
                                Ok(_) => {
                                    app.toast("ok", "Dry-run prune complete");
                                    app.trigger_refresh();
                                }
                                Err(e) => app.toast("danger", format!("Dry-run prune failed: {e}")),
                            }
                        });
                    }>"Dry-Run Prune"</button>
                    <button class="btn sm danger" type="button" on:click=move |_| {
                        let pol = delete_policy.get_untracked();
                        let a = audit.get_untracked();
                        let proposals = arr_field(&a, &["proposals", "pending_prunes"]);
                        let target_cnt = proposals.len();
                        let proposal_hl_cnt = proposals
                            .iter()
                            .filter(|p| i_field(p, &["shared_hardlinks", "nlink", "links"]) > 1)
                            .count();
                        let total_hl_prot = i_field(&a, &["protected_hardlink_count"]);
                        let policy_desc = match pol.as_str() {
                            "torrent_only" => "torrent_only (removes torrent entries only; keeps all disk files)",
                            "force_delete" => "force_delete (deletes torrent and disk files)",
                            _ => "safe_hardlink (removes torrent and unshared files; preserves shared nlink > 1 inodes)",
                        };
                        let hl_warn = if proposal_hl_cnt > 0 {
                            format!(
                                " Hardlink warning: {proposal_hl_cnt} proposal(s) have shared hardlinks (nlink > 1); {total_hl_prot} hardlink-protected transfer(s) in audit."
                            )
                        } else if total_hl_prot > 0 {
                            format!(
                                " Hardlink safety: {total_hl_prot} transfer(s) with nlink > 1 remain protected from disk unlinking."
                            )
                        } else {
                            " Hardlink safety: shared library/cross-seed inodes (nlink > 1) are verified before unlinking.".to_string()
                        };
                        app.danger_confirm.set(Some(DangerConfirmReq {
                            title: format!("Execute Live HnR Guardian Prune ({target_cnt} eligible)"),
                            subtitle: format!("Targets: {target_cnt} eligible proposal(s) · Effective policy: {pol}"),
                            blast_summary: format!(
                                "Scope: {target_cnt} eligible transfer(s) with zero HnR obligations and met share limits. Effective DeletePolicy: {policy_desc}.{hl_warn}"
                            ),
                            confirm_label: "Execute Live Prune".to_string(),
                            endpoint: "/api/v1/guardian/prune".to_string(),
                            method: "POST".to_string(),
                            payload: json!({ "dry_run": false, "delete_policy": pol }),
                            on_done_msg: "Live prune executed".to_string(),
                        }));
                    }>"Live Prune"</button>
                </div>
                <input type="search" class="input-sm" style="width:200px;" placeholder="Filter torrent or tracker..." prop:value=move || search.get() on:input=move |ev| search.set(event_target_value(&ev)) />
            </div>

            {move || match sub.get().as_str() {
                "rules" => view! {
                    <div class="card">
                        <div class="card-title">"Guardian Tracker Share Limits & Rules"</div>
                        {move || view! { <StructuredData value=rules_val.get() empty_hint="No tracker share limit rules configured.".to_string() /> }}
                    </div>
                }.into_any(),
                "orphans" => view! {
                    <div class="card">
                        <div class="card-title">"Orphans & .RecycleBin Staging"</div>
                        {move || view! { <StructuredData value=orphans_val.get() empty_hint="No orphaned files detected.".to_string() /> }}
                    </div>
                }.into_any(),
                "btn" => view! {
                    <div class="stack">
                        <div class="card">
                            <div class="card-head">
                                <div>
                                    <div class="card-title">"BTN Account & H&R Live Sync"</div>
                                    <div class="card-sub">"Quota-guarded JSON-RPC sync (150/hr budget, zero HTML crawling)"</div>
                                </div>
                                <div class="flex">
                                    <button class="btn sm primary" type="button" on:click=move |_| {
                                        spawn_local(async move {
                                            match api_post("/api/v1/guardian/btn-sync", json!({})).await {
                                                Ok(v) => { btn_sync_out.set(v); app.toast("ok", "BTN account & H&R synced"); }
                                                Err(e) => app.toast("danger", e.to_string()),
                                            }
                                        });
                                    }>"Sync Account Now"</button>
                                    <button class="btn sm" type="button" on:click=move |_| {
                                        spawn_local(async move {
                                            match api_get("/api/v1/guardian/btn-intel").await {
                                                Ok(v) => { btn_intel_out.set(v); app.toast("ok", "BTN intel loaded"); }
                                                Err(e) => app.toast("danger", e.to_string()),
                                            }
                                        });
                                    }>"Load BTN Intel"</button>
                                </div>
                            </div>
                            {move || view! { <StructuredData value=btn_sync_out.get() empty_hint="Click Sync Account Now to fetch quota-guarded BTN RPC status.".to_string() /> }}
                            {move || {
                                let v = btn_intel_out.get();
                                (!v.is_null()).then(|| view! { <StructuredData value=v /> })
                            }}
                        </div>
                        <div class="card">
                            <div class="card-title">"Pre-2023 BTN Infohash Cross-Seed Scanner"</div>
                            <div class="flex">
                                <input type="text" style="flex:1;" placeholder="Optional 40-char SHA-1 hashes (comma-separated)..." prop:value=move || btn_xseed_hashes.get() on:input=move |ev| btn_xseed_hashes.set(event_target_value(&ev)) />
                                <button class="btn sm primary" type="button" on:click=move |_| {
                                    let h = btn_xseed_hashes.get_untracked();
                                    spawn_local(async move {
                                        let hashes: Vec<String> = h
                                            .split(|c: char| c == ',' || c.is_whitespace())
                                            .map(str::trim)
                                            .filter(|s| !s.is_empty())
                                            .map(ToString::to_string)
                                            .collect();
                                        match api_post("/api/v1/crossseed/btn-hashes", json!({ "hashes": hashes })).await {
                                            Ok(v) => btn_xseed_out.set(v),
                                            Err(e) => app.toast("danger", e.to_string()),
                                        }
                                    });
                                }>"Scan Transfers"</button>
                            </div>
                            {move || view! { <StructuredData value=btn_xseed_out.get() empty_hint="Enter infohashes or run a full scan across seeding transfers.".to_string() /> }}
                        </div>
                    </div>
                }.into_any(),
                _ => {
                    let a = audit.get();
                    let entries = arr_field(&a, &["entries", "items", "transfers"]).to_vec();
                    let proposals = arr_field(&a, &["proposals", "pending_prunes"]).to_vec();
                    let q = search.get().trim().to_lowercase();
                    let filtered_entries: Vec<Value> = entries.into_iter().filter(|e| {
                        q.is_empty()
                            || format!(
                                "{} {} {}",
                                s_field(e, &["name", "release"]),
                                s_field(e, &["tracker_domain", "tracker"]),
                                s_field(e, &["classification", "reason"])
                            )
                            .to_lowercase()
                            .contains(&q)
                    }).collect();
                    let hnr_cnt = i_field(&a, &["protected_hnr_count"]);
                    let bonus_cnt = i_field(&a, &["protected_bonus_count"]);
                    let tag_cnt = i_field(&a, &["protected_tag_count"]);
                    let hl_cnt = i_field(&a, &["protected_hardlink_count"]);
                    let prot_total = hnr_cnt + bonus_cnt + tag_cnt + hl_cnt;

                    view! {
                        <div class="stack">
                            <div class="kpi-grid">
                                <KpiCard label="Audited Transfers".to_string() value=filtered_entries.len().to_string() />
                                <KpiCard label="Protected".to_string() value=prot_total.to_string() detail=format!("{hnr_cnt} HnR · {bonus_cnt} bonus · {tag_cnt} tag") />
                                <KpiCard label="Pending Prune Proposals".to_string() value=proposals.len().to_string() detail="Manual approval required".to_string() />
                            </div>

                            <div class="card">
                                <div class="card-head">
                                    <div>
                                        <div class="card-title">"Pending Prune Proposals"</div>
                                        <div class="card-sub">"Monarr never auto-deletes without explicit approval"</div>
                                    </div>
                                    <div class="flex wrap" style="min-width:0;max-width:100%;">
                                        <select
                                            class="input-sm"
                                            style="max-width:100%;min-width:0;"
                                            prop:value=move || delete_policy.get()
                                            on:change=move |ev| delete_policy.set(event_target_value(&ev))
                                        >
                                            <option value="safe_hardlink">"safe_hardlink (preserve shared library inodes)"</option>
                                            <option value="torrent_only">"torrent_only (keep disk files)"</option>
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
                                                let a = audit.get_untracked();
                                                let proposals = arr_field(&a, &["proposals", "pending_prunes"]);
                                                let hardlink_cnt = proposals
                                                    .iter()
                                                    .filter(|p| {
                                                        let h = s_field(p, &["info_hash", "hash"]);
                                                        hashes.iter().any(|sel| sel == h)
                                                            && i_field(p, &["shared_hardlinks", "nlink", "links"]) > 1
                                                    })
                                                    .count();
                                                let policy_desc = match pol.as_str() {
                                                    "torrent_only" => "torrent_only (removes torrent entries only; keeps all disk files)",
                                                    "force_delete" => "force_delete (deletes torrent and disk files)",
                                                    _ => "safe_hardlink (deletes only unshared files; preserves nlink > 1 shared inodes)",
                                                };
                                                let hl_warn = if hardlink_cnt > 0 {
                                                    format!(
                                                        " Hardlink warning: {hardlink_cnt} of {cnt} selected transfer(s) report shared hardlinks (nlink > 1)."
                                                    )
                                                } else {
                                                    " Hardlink safety: 0 selected transfer(s) report nlink > 1; shared library/cross-seed inodes remain protected.".to_string()
                                                };
                                                app.danger_confirm.set(Some(DangerConfirmReq {
                                                    title: format!("Approve {cnt} Prune Proposal(s)"),
                                                    subtitle: format!("Selected targets: {cnt} · Effective policy: {pol}"),
                                                    blast_summary: format!(
                                                        "Targets: {cnt} selected info_hash(es). Effective DeletePolicy: {policy_desc}.{hl_warn}"
                                                    ),
                                                    confirm_label: format!("Approve & Prune ({cnt})"),
                                                    endpoint: "/api/v1/guardian/prune".to_string(),
                                                    method: "POST".to_string(),
                                                    payload: json!({ "dry_run": false, "info_hashes": hashes, "delete_policy": pol }),
                                                    on_done_msg: format!("Approved {cnt} prune(s) executed"),
                                                }));
                                            }
                                        >{move || format!("Approve Selected ({})", selected_prunes.get().len())}</button>
                                    </div>
                                </div>
                                {if proposals.is_empty() {
                                    view! { <EmptyState title="No torrents pending prune approval".to_string() detail="All audited transfers are protected by HnR, bonus-point, or hardlink rules.".to_string() /> }.into_any()
                                } else {
                                    view! {
                                        <div class="table-wrap">
                                            <table>
                                                <thead><tr><th></th><th>"Release"</th><th>"Tracker"</th><th>"Reason"</th><th>"Links"</th></tr></thead>
                                                <tbody>
                                                    {proposals.into_iter().map(|p| {
                                                        let h = s_field(&p, &["info_hash", "hash"]).to_string();
                                                        let h_chk = h.clone();
                                                        let checked = selected_prunes.get().contains(&h);
                                                        view! {
                                                            <tr>
                                                                <td><input type="checkbox" prop:checked=checked on:change=move |_| {
                                                                    selected_prunes.update(|s| { if s.contains(&h_chk) { s.remove(&h_chk); } else { s.insert(h_chk.clone()); } });
                                                                } /></td>
                                                                <td><SensitiveText text=s_field(&p, &["name", "release"]).to_string() /></td>
                                                                <td class="sensitive-text">{s_field(&p, &["tracker_domain", "tracker"]).to_string()}</td>
                                                                <td>{s_field(&p, &["reason", "explanation"]).to_string()}</td>
                                                                <td class="mono">{i_field(&p, &["shared_hardlinks", "nlink", "links"]).to_string()}</td>
                                                            </tr>
                                                        }
                                                    }).collect_view()}
                                                </tbody>
                                            </table>
                                        </div>
                                    }.into_any()
                                }}
                            </div>

                            <div class="card">
                                <div class="card-title">"HnR Guardian & Inode Safety Ledger"</div>
                                <div class="table-wrap" style="max-height:380px;">
                                    <table>
                                        <thead><tr><th>"Release"</th><th>"Tracker"</th><th>"Classification"</th><th>"Ratio"</th><th>"nlink"</th><th>"Action / Reason"</th></tr></thead>
                                        <tbody>
                                            {filtered_entries.into_iter().take(200).map(|e| {
                                                let cls = s_field(&e, &["classification", "status"]).to_string();
                                                let tone = if cls.contains("protect") || cls.contains("hnr") { "ok" } else if cls.contains("prune") { "warn" } else { "info" };
                                                view! {
                                                    <tr>
                                                        <td><SensitiveText text=s_field(&e, &["name", "release"]).to_string() /></td>
                                                        <td class="sensitive-text">{s_field(&e, &["tracker_domain", "tracker"]).to_string()}</td>
                                                        <td><StatusBadge tone=tone label=cls /></td>
                                                        <td class="mono sensitive-text">{format!("{:.2}", f_field(&e, &["ratio"]))}</td>
                                                        <td class="mono">{i_field(&e, &["shared_hardlinks", "nlink", "links"]).to_string()}</td>
                                                        <td class="field-hint">{s_field(&e, &["reason", "action"]).to_string()}</td>
                                                    </tr>
                                                }
                                            }).collect_view()}
                                        </tbody>
                                    </table>
                                </div>
                            </div>

                            <div class="card">
                                <div class="card-title">"Pruning & Audit Activity Log"</div>
                                <div class="table-wrap" style="max-height:240px;">
                                    <table>
                                        <thead><tr><th>"Time"</th><th>"Action"</th><th>"Release"</th><th>"Reason"</th></tr></thead>
                                        <tbody>
                                            {history.get().into_iter().take(50).map(|h| {
                                                let rel = s_field(&h, &["release", "name", "title"]);
                                                let rel_disp = if !rel.is_empty() {
                                                    rel.to_string()
                                                } else {
                                                    s_field(&h, &["info_hash"]).chars().take(12).collect::<String>()
                                                };
                                                view! {
                                                    <tr>
                                                        <td class="mono">{short_iso_time(s_field(&h, &["timestamp", "created_at"]))}</td>
                                                        <td><span class="badge">{s_field(&h, &["action"]).to_string()}</span></td>
                                                        <td class="mono"><SensitiveText text=rel_disp /></td>
                                                        <td class="field-hint">{s_field(&h, &["reason", "explanation"]).to_string()}</td>
                                                    </tr>
                                                }
                                            }).collect_view()}
                                        </tbody>
                                    </table>
                                </div>
                            </div>
                        </div>
                    }.into_any()
                }
            }}
        </div>
    }
}

#[component]
fn AutomationWorkspace() -> impl IntoView {
    let app = expect_context::<AppState>();
    let out = RwSignal::new(Value::Null);
    let transcode_jobs = RwSignal::new(Vec::<Value>::new());
    let racer_st = RwSignal::new(Value::Null);
    let jobs = RwSignal::new(Vec::<Value>::new());
    let retention_q = RwSignal::new(Vec::<Value>::new());
    let bundles = RwSignal::new(Vec::<Value>::new());
    let notifs = RwSignal::new(Vec::<Value>::new());

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/racer/status").await {
                racer_st.set(v);
            }
            if let Ok(v) = api_get("/api/v1/retention/queue").await {
                retention_q.set(arr_field(&v, &["queue", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/policy/bundles").await {
                bundles.set(arr_field(&v, &["bundles", "items"]).to_vec());
            }
        });
    });

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let notif_ok = app.is_module_running("notifications");
        let pp_ok = app.has_postprocess_worker();
        spawn_local(async move {
            if notif_ok {
                if let Ok(v) = api_get("/api/v1/notifications").await {
                    notifs.set(arr_field(&v, &["channels", "notifications", "items"]).to_vec());
                }
            } else {
                notifs.set(Vec::new());
            }
            if pp_ok {
                if let Ok(v) = api_get("/api/v1/postprocess/jobs").await {
                    jobs.set(arr_field(&v, &["jobs", "items"]).to_vec());
                }
            } else {
                jobs.set(Vec::new());
            }
        });
    });

    let run_dry = move |ep: &'static str, body: Value, lbl: &'static str| {
        spawn_local(async move {
            match api_post(ep, body).await {
                Ok(v) => {
                    if ep == "/api/v1/transcode/plan" {
                        transcode_jobs.set(arr_field(&v, &["jobs"]).to_vec());
                    }
                    out.set(v);
                    app.toast("ok", format!("{lbl} complete"));
                }
                Err(e) => app.toast("danger", e.to_string()),
            }
        });
    };

    let open_transcode_confirm = move |mut job_payload: Value| {
        let src = s_field(&job_payload, &["source_path"]).to_string();
        let codec = s_field(&job_payload, &["target_codec"]).to_string();
        let jid = s_field(&job_payload, &["job_id", "id"]).to_string();
        if let Some(obj) = job_payload.as_object_mut() {
            obj.insert("dry_run".to_string(), json!(false));
        }
        let target_desc = if !src.is_empty() {
            format!(
                "{src} -> {}",
                if codec.is_empty() {
                    "target codec"
                } else {
                    &codec
                }
            )
        } else {
            format!("job {jid}")
        };
        app.danger_confirm.set(Some(DangerConfirmReq {
            title: "Execute Transcode Job (Live)".to_string(),
            subtitle: target_desc,
            blast_summary: "Runs live ffmpeg transcode with hardlink/HnR safety (copy-on-write when nlink > 1 or HnR locked).".to_string(),
            confirm_label: "Execute Transcode".to_string(),
            endpoint: "/api/v1/transcode/execute".to_string(),
            method: "POST".to_string(),
            payload: job_payload,
            on_done_msg: "Live transcode executed".to_string(),
        }));
    };

    view! {
        <div class="page-wrap">
            <div class="toolbar">
                <div class="toolbar-group">
                    <button class="btn sm" type="button" on:click=move |_| run_dry("/api/v1/hygiene/evaluate", json!({ "dry_run": true }), "Queue Hygiene")>"Queue Hygiene"</button>
                    <button class="btn sm" type="button" on:click=move |_| run_dry("/api/v1/subtitles/scan", json!({ "dry_run": true }), "Subtitle Scan")>"Subtitle Scan"</button>
                    {move || {
                        [
                            (
                                "transcode",
                                "Transcode Plan",
                                "Plan transcodes",
                                "Disabled: transcode module is disabled",
                                "/api/v1/transcode/plan",
                                true,
                            ),
                            (
                                "integrity",
                                "Integrity Scan",
                                "Run integrity scan",
                                "Disabled: integrity module is disabled",
                                "/api/v1/integrity/scan",
                                false,
                            ),
                        ]
                        .into_iter()
                        .filter(|(mod_id, ..)| app.is_module_compiled(mod_id))
                        .map(|(mod_id, label, ok_title, off_title, ep, dry)| {
                            let running = app.is_module_running(mod_id);
                            view! {
                                <button
                                    class="btn sm"
                                    type="button"
                                    disabled=!running
                                    title=if running { ok_title } else { off_title }
                                    on:click=move |_| {
                                        let body = if dry { json!({ "dry_run": true }) } else { json!({}) };
                                        run_dry(ep, body, label);
                                    }
                                >{label}</button>
                            }
                        })
                        .collect_view()
                    }}
                    <Show when=move || app.is_module_compiled("transcode")>
                        <button
                            class="btn sm danger"
                            type="button"
                            disabled=move || !app.is_module_running("transcode")
                            title=move || if app.is_module_running("transcode") { "Execute transcode job (live)" } else { "Disabled: transcode module is disabled" }
                            on:click=move |_| {
                                if let Some(first) = transcode_jobs.get_untracked().into_iter().next() {
                                    open_transcode_confirm(first);
                                    return;
                                }
                                if let Some(qjob) = jobs.get_untracked().into_iter().find(|j| {
                                    s_field(j, &["job_kind", "kind", "job_type"]) == "transcode"
                                }) {
                                    let jid = s_field(&qjob, &["id"]).to_string();
                                    if !jid.is_empty() {
                                        open_transcode_confirm(json!({ "job_id": jid, "dry_run": false }));
                                        return;
                                    }
                                }
                                spawn_local(async move {
                                    match api_post("/api/v1/transcode/plan", json!({ "dry_run": true })).await {
                                        Ok(v) => {
                                            let planned = arr_field(&v, &["jobs"]).to_vec();
                                            out.set(v);
                                            if let Some(first) = planned.first().cloned() {
                                                transcode_jobs.set(planned);
                                                open_transcode_confirm(first);
                                            } else {
                                                transcode_jobs.set(Vec::new());
                                                app.toast("info", "No transcode jobs planned");
                                            }
                                        }
                                        Err(e) => app.toast("danger", e.to_string()),
                                    }
                                });
                            }
                        >"Transcode Execute"</button>
                    </Show>
                    <button class="btn sm danger" type="button" on:click=move |_| {
                        app.danger_confirm.set(Some(DangerConfirmReq {
                            title: "Execute Retention Queue (Live)".to_string(),
                            subtitle: "Applies retention removals to due items".to_string(),
                            blast_summary: "Enforces HnR & hardlink safety before unlinking expired retention items.".to_string(),
                            confirm_label: "Execute Retention".to_string(),
                            endpoint: "/api/v1/retention/queue/execute".to_string(),
                            method: "POST".to_string(),
                            payload: json!({ "dry_run": false }),
                            on_done_msg: "Retention queue executed".to_string(),
                        }));
                    }>"Execute Retention"</button>
                </div>
            </div>

            <div class="two-col">
                <div class="card">
                    <div class="card-title">"Live IRC Announce Monitor & Speech Guard"</div>
                    {move || view! { <StructuredData value=racer_st.get() empty_hint="IRC announcer inactive or connecting...".to_string() /> }}
                </div>
                <div class="card">
                    <div class="card-title">"Maintenance Output (Dry-Run)"</div>
                    {move || view! { <StructuredData value=out.get() empty_hint="Run any dry-run scan above to inspect results.".to_string() /> }}
                </div>
            </div>

            {k::show_if(
                Box::new(move || app.is_module_compiled("transcode") && !transcode_jobs.get().is_empty()),
                Box::new(move || {
                    let rows: Vec<Vec<AnyView>> = transcode_jobs.get().into_iter().map(|tj| {
                        let src = s_field(&tj, &["source_path"]).to_string();
                        let codec = s_field(&tj, &["target_codec"]).to_string();
                        let cow = b_field(&tj, &["copy_on_write_required"]);
                        let st = s_field(&tj, &["status"]).to_string();
                        let tj_exec = tj;
                        vec![
                            k::span("mono trunc sensitive-text", src),
                            k::span("badge mono", codec),
                            k::span(if cow { "badge warn" } else { "badge ok" }, if cow { "CoW Required".to_string() } else { "In-Place Safe".to_string() }),
                            k::span("badge info", st),
                            k::btn_dis(
                                "btn xs danger",
                                "Execute (Live)",
                                Box::new(move || !app.is_module_running("transcode")),
                                "",
                                Box::new(move || open_transcode_confirm(tj_exec.clone())),
                            ),
                        ]
                    }).collect();
                    k::div(
                        "card",
                        vec![
                            k::card_head(
                                format!("Planned Transcode Jobs ({})", rows.len()),
                                k::btn("btn xs", "Clear", Box::new(move || transcode_jobs.set(Vec::new()))),
                            ),
                            k::table(&["Source Path", "Codec", "Safety", "Status", "Action"], rows, ""),
                        ],
                    )
                }),
            )}

            <div class="two-col">
                <div class="card">
                    <div class="card-title">"Background Post-Process Worker Queue"</div>
                    {move || {
                        if !app.has_postprocess_worker() {
                            return view! {
                                <EmptyState
                                    title="Post-process worker inactive".to_string()
                                    detail="Enable media-subtitles, media-feeds, collections, media-server, transcode, or integrity.".to_string()
                                />
                            }.into_any();
                        }
                        let list = jobs.get();
                        if list.is_empty() {
                            return view! { <EmptyState title="No background jobs queued".to_string() /> }.into_any();
                        }
                        list.into_iter().map(|j| {
                            let id = s_field(&j, &["id"]).to_string();
                            let kind = s_field(&j, &["job_kind", "kind", "job_type"]).to_string();
                            let st = s_field(&j, &["status"]).to_string();
                            let is_tc = kind == "transcode" && app.is_module_compiled("transcode");
                            let id_r = id.clone();
                            let id_tc = id.clone();
                            view! {
                                <div class="subbox row">
                                    <div><strong>{kind}</strong><span class="badge">{st}</span></div>
                                    <div class="flex">
                                        {is_tc.then(|| view! {
                                            <button
                                                class="btn xs danger"
                                                type="button"
                                                disabled=move || !app.is_module_running("transcode")
                                                on:click=move |_| open_transcode_confirm(json!({ "job_id": id_tc.clone(), "dry_run": false }))
                                            >"Execute (Live)"</button>
                                        })}
                                        <button class="btn xs" type="button" on:click=move |_| {
                                            let i = id_r.clone();
                                            spawn_local(async move {
                                                match api_post(&format!("/api/v1/postprocess/jobs/{}/retry", url_encode(&i)), json!({})).await {
                                                    Ok(_) => {
                                                        app.toast("ok", "Job requeued");
                                                        app.trigger_refresh();
                                                    }
                                                    Err(e) => app.toast("danger", e.to_string()),
                                                }
                                            });
                                        }>"Retry"</button>
                                    </div>
                                </div>
                            }
                        }).collect_view().into_any()
                    }}
                </div>
                <div class="card">
                    <div class="card-title">"Retention Queue & Policy Bundles"</div>
                    <div class="field-hint">{move || format!("{} retention item(s) · {} policy bundle(s) · {} notification channel(s)", retention_q.get().len(), bundles.get().len(), notifs.get().len())}</div>
                    {move || view! { <StructuredData value=Value::Array(retention_q.get()) empty_hint="Retention queue is currently empty.".to_string() /> }}
                </div>
            </div>
        </div>
    }
}

#[component]
fn PlexWorkspace() -> impl IntoView {
    let app = expect_context::<AppState>();
    let status = RwSignal::new(Value::Null);
    let sessions = RwSignal::new(Vec::<Value>::new());
    let drift = RwSignal::new(Value::Null);
    let drift_bucket = RwSignal::new("missing_in_plex".to_string());
    let plex_url = RwSignal::new(String::new());
    let plex_tok = RwSignal::new(String::new());
    let pin_info = RwSignal::new(Value::Null);

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        if !app.module_active("plex") {
            status.set(Value::Null);
            sessions.set(Vec::new());
            drift.set(Value::Null);
            return;
        }
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/plex/status").await {
                let u = s_field(&v, &["url", "server_url"]).to_string();
                if !u.is_empty() && plex_url.try_get_untracked().is_some_and(|s| s.is_empty()) {
                    let _ = plex_url.try_set(u);
                }
                let _ = status.try_set(v);
            }
            if let Ok(v) = api_get("/api/v1/plex/sessions").await {
                let _ = sessions.try_set(arr_field(&v, &["sessions", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/plex/drift").await {
                let _ = drift.try_set(v);
            }
        });
    });

    view! {
        <div class="page-wrap">
            <Show when=move || !app.module_active("plex")>
                <div class="banner info" role="status">
                    <span>"Plex module is disabled. Enable [modules] plex in Settings → Setup & Modules to sync libraries and monitor playback sessions."</span>
                </div>
            </Show>
            <div class="toolbar">
                <div class="toolbar-group">
                    <button class="btn sm primary" type="button" disabled=move || !app.module_active("plex") on:click=move |_| {
                        spawn_local(async move {
                            match api_post("/api/v1/plex/sync", json!({})).await {
                                Ok(_) => { app.toast("ok", "Plex library index synced"); app.trigger_refresh(); }
                                Err(e) => app.toast("danger", e.to_string()),
                            }
                        });
                    }>"Sync Plex Index"</button>
                    <button class="btn sm" type="button" disabled=move || !app.module_active("plex") on:click=move |_| {
                        spawn_local(async move {
                            if let Ok(v) = api_post("/api/v1/plex/auth/pin", json!({})).await {
                                let _ = pin_info.try_set(v);
                            }
                        });
                    }>"Sign in with Plex PIN"</button>
                </div>
                {move || {
                    if !app.module_active("plex") {
                        return view! { <StatusBadge tone="info" label="Disabled".to_string() /> };
                    }
                    let st = status.get();
                    let h = st.get("health");
                    let connected = h
                        .and_then(|x| x.get("state"))
                        .and_then(|x| x.as_str())
                        .is_some_and(|s| s.eq_ignore_ascii_case("connected"))
                        || b_field(&st, &["connected", "ok"]);
                    let lat = h.map(|x| i_field(x, &["latency_ms"])).unwrap_or(0);
                    let lbl = if connected && lat > 0 {
                        format!("Connected ({lat} ms)")
                    } else if connected {
                        "Connected".to_string()
                    } else {
                        "Check Config".to_string()
                    };
                    view! {
                        <StatusBadge
                            tone=if connected { "ok" } else { "warn" }
                            label=lbl
                        />
                    }
                }}
            </div>

            {move || {
                let st = status.get();
                let sync = st.get("last_sync");
                sync.filter(|s| !s.is_null()).map(|s| {
                    let synced = i_field(s, &["items_synced"]);
                    let secs = i_field(s, &["sections_synced"]);
                    let exact = i_field(s, &["matched_exact_guid"]);
                    let unmatched = i_field(s, &["unmatched_in_plex"]);
                    let ver = st.get("health").map(|h| s_field(h, &["version"])).unwrap_or("");
                    view! {
                        <div class="kpi-grid">
                            <KpiCard label="Plex Items Synced".to_string() value=synced.to_string() detail=format!("{secs} library sections") />
                            <KpiCard label="Exact GUID Matches".to_string() value=exact.to_string() detail=format!("{unmatched} unmatched in Plex") />
                            <KpiCard label="Server Version".to_string() value={if ver.is_empty() { "—".to_string() } else { ver.to_string() }} detail=s_field(&st, &["artwork_mode"]).to_string() />
                        </div>
                    }
                })
            }}

            <Show when=move || !pin_info.get().is_null()>
                <div class="banner info">
                    <span>{move || format!("Plex PIN: {}", s_field(&pin_info.get(), &["code"]))}</span>
                    <a class="btn xs primary" href=move || s_field(&pin_info.get(), &["auth_url", "url"]).to_string() target="_blank" rel="noopener noreferrer">"Open plex.tv/link"</a>
                </div>
            </Show>

            <div class="two-col">
                <div class="card">
                    <div class="card-title">"Plex Server Connection"</div>
                    <input type="text" placeholder="http://192.168.1.50:32400" prop:value=move || plex_url.get() on:input=move |ev| plex_url.set(event_target_value(&ev)) />
                    <input type="password" placeholder="X-Plex-Token (leave blank to keep Vault secret)" prop:value=move || plex_tok.get() on:input=move |ev| plex_tok.set(event_target_value(&ev)) />
                    <div class="flex">
                        <button class="btn sm" type="button" on:click=move |_| {
                            let u = plex_url.get_untracked();
                            let t = plex_tok.get_untracked();
                            spawn_local(async move {
                                match api_post("/api/v1/plex/test", json!({ "url": u, "token": t })).await {
                                    Ok(_) => app.toast("ok", "Plex connection verified"),
                                    Err(e) => app.toast("danger", e.to_string()),
                                }
                            });
                        }>"Test Connection"</button>
                        <button class="btn sm primary" type="button" on:click=move |_| {
                            let u = plex_url.get_untracked().trim().to_string();
                            let t = plex_tok.get_untracked().trim().to_string();
                            if u.is_empty() {
                                app.toast("warn", "Enter a Plex server URL");
                                return;
                            }
                            spawn_local(async move {
                                if !t.is_empty() {
                                    if let Err(e) = api_post(
                                        &format!("/api/v1/secrets/{}", url_encode("plex.token")),
                                        json!({ "value": t }),
                                    )
                                    .await
                                    {
                                        app.toast("danger", e.to_string());
                                        return;
                                    }
                                    plex_tok.set(String::new());
                                }
                                match api_patch("/api/v1/config", json!({ "plex": { "url": u, "enabled": true } })).await {
                                    Ok(_) => {
                                        app.toast("ok", "Plex settings saved");
                                        app.trigger_refresh();
                                    }
                                    Err(e) => app.toast("danger", e.to_string()),
                                }
                            });
                        }>"Save"</button>
                    </div>
                </div>

                <div class="card">
                    <div class="card-title">{move || format!("Active Playback Sessions ({})", sessions.get().len())}</div>
                    {move || {
                        let list = sessions.get();
                        if list.is_empty() {
                            return view! { <EmptyState title="No active streams".to_string() detail="Direct Play and transcodes on Plex will appear here live.".to_string() /> }.into_any();
                        }
                        view! {
                            <div class="stack">
                                {list.into_iter().map(|s| {
                                    let title = s_field(&s, &["title", "grandparent_title"]).to_string();
                                    let user = s_field(&s, &["user", "username"]).to_string();
                                    let st = s_field(&s, &["state", "player_state"]).to_string();
                                    view! {
                                        <div class="subbox row">
                                            <div style="min-width:0;">
                                                <div class="trunc sensitive-text" style="font-weight:600;">{title}</div>
                                                <div class="field-hint sensitive-text">{user}</div>
                                            </div>
                                            <StatusBadge tone="accent" label=st />
                                        </div>
                                    }
                                }).collect_view()}
                            </div>
                        }.into_any()
                    }}
                </div>
            </div>

            <div class="card">
                <div class="card-head">
                    <div class="card-title">"3-Way Library Drift Audit (Disk ↔ Monarr ↔ Plex)"</div>
                    <div class="chip-bar">
                        {["missing_in_plex", "unmatched_in_plex", "plex_only", "stale_in_plex"].into_iter().map(|b| {
                            let bs = b.to_string();
                            let bcmp = bs.clone();
                            view! { <button class=move || if drift_bucket.get() == bcmp { "chip active" } else { "chip" } type="button" on:click=move |_| drift_bucket.set(bs.clone())>{b}</button> }
                        }).collect_view()}
                    </div>
                </div>
                {move || {
                    let b = drift_bucket.get();
                    let d = drift.get();
                    let slice = d.get(&b).cloned().unwrap_or(d);
                    view! { <StructuredData value=slice empty_hint="Zero drift items in this bucket.".to_string() /> }
                }}
            </div>
        </div>
    }
}
