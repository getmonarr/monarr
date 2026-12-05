use crate::api::{
    api_get, api_post, arr_field, b_field, f_field, fmt_speed, format_event_summary, get_stored,
    i_field, s_field, schedule_date_str, schedule_detail_str, set_stored, url_encode,
};
use crate::components::icons::{Icon, IconKind};
use crate::components::primitives::{EmptyState, KpiCard, ScoreBreakdown, StatusBadge};
use crate::state::{AppState, OpsTab, PipelineTab, Route, SettingsTab};
use leptos::prelude::*;
use serde_json::{json, Value};
use wasm_bindgen_futures::spawn_local;

#[component]
pub fn OverviewView() -> impl IntoView {
    let app = expect_context::<AppState>();
    let readiness = RwSignal::new(Value::Null);
    let transition_status = RwSignal::new(Value::Null);
    let tx_banner_dismissed =
        RwSignal::new(get_stored("monarr_tx_banner_dismissed").as_deref() == Some("true"));
    let plex_sessions = RwSignal::new(Vec::<Value>::new());
    let upcoming = RwSignal::new(Vec::<Value>::new());
    let incidents = RwSignal::new(Vec::<Value>::new());
    let lib_counts = RwSignal::new((0usize, 0usize, 0usize)); // (total, tv, movies)
    let xfer_stats = RwSignal::new((0usize, 0usize, 0u64, 0u64)); // (total, active, dl_bps, ul_bps)
    let guardian_stats = RwSignal::new((0i64, 0i64, 0i64, 0i64, 0i64)); // (prot_total, hnr, bonus, tag, eligible_prune)
    let indexer_stats = RwSignal::new((0usize, 0usize)); // (healthy_enabled, total)
    let scorer_in = RwSignal::new(String::new());
    let scorer_out = RwSignal::new(Value::Null);
    let ev_filter = RwSignal::new("all".to_string());
    let ev_paused = RwSignal::new(false);

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/system/cutover-readiness").await {
                readiness.set(v);
            }
            if let Ok(v) = api_get("/api/v1/transition/status").await {
                transition_status.set(v);
            }
            if let Ok(v) = api_get("/api/v1/plex/sessions").await {
                plex_sessions.set(arr_field(&v, &["sessions", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/calendar").await {
                let mut items = arr_field(&v, &["events", "items"]).to_vec();
                items.sort_by_key(schedule_date_str);
                let today = js_sys::Date::new_0()
                    .to_iso_string()
                    .as_string()
                    .unwrap_or_default()
                    .chars()
                    .take(10)
                    .collect::<String>();
                let future: Vec<Value> = items
                    .iter()
                    .filter(|it| {
                        let d = schedule_date_str(it);
                        !d.is_empty() && (today.is_empty() || d >= today)
                    })
                    .take(8)
                    .cloned()
                    .collect();
                if !future.is_empty() {
                    upcoming.set(future);
                } else {
                    upcoming.set(items.into_iter().rev().take(8).collect());
                }
            }
            if let Ok(v) = api_get("/api/v1/assistant/incidents").await {
                incidents.set(arr_field(&v, &["incidents", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/library").await {
                let items = arr_field(&v, &["items", "series", "movies"]);
                let total = items.len();
                let tv = items
                    .iter()
                    .filter(|x| matches!(s_field(x, &["kind", "media_kind"]), "tv" | "series"))
                    .count();
                let mv = items
                    .iter()
                    .filter(|x| matches!(s_field(x, &["kind", "media_kind"]), "movie" | "movies"))
                    .count();
                lib_counts.set((total, tv, mv));
            }
            if let Ok(v) = api_get("/api/v1/transfers").await {
                let items = arr_field(&v, &["transfers", "items"]);
                let total = items.len();
                let mut active = 0usize;
                let mut dl = 0u64;
                let mut ul = 0u64;
                for t in items {
                    let t_dl = i_field(t, &["download_rate_bps", "dl_speed_bps", "download_rate"])
                        .max(0) as u64;
                    let t_ul = i_field(t, &["upload_rate_bps", "ul_speed_bps", "upload_rate"])
                        .max(0) as u64;
                    dl = dl.saturating_add(t_dl);
                    ul = ul.saturating_add(t_ul);
                    if t_dl > 0 || t_ul > 0 || s_field(t, &["state"]) == "downloading" {
                        active += 1;
                    }
                }
                app.dl_rate_bps.set(dl);
                app.ul_rate_bps.set(ul);
                xfer_stats.set((total, active, dl, ul));
            }
            if let Ok(v) = api_get("/api/v1/guardian/audit").await {
                let hnr = i_field(&v, &["protected_hnr_count"]);
                let bonus = i_field(&v, &["protected_bonus_count"]);
                let tag = i_field(&v, &["protected_tag_count"]);
                let hl = i_field(&v, &["protected_hardlink_count"]);
                let prune = i_field(&v, &["eligible_prune_count"]);
                guardian_stats.set((hnr + bonus + tag + hl, hnr, bonus, tag, prune));
            }
            if let Ok(v) = api_get("/api/v1/indexers").await {
                let items = arr_field(&v, &["indexers", "items"]);
                let total = items.len();
                let ok = items
                    .iter()
                    .filter(|idx| {
                        b_field(idx, &["enabled"])
                            && idx.get("circuit_open_until").is_none_or(Value::is_null)
                    })
                    .count();
                indexer_stats.set((ok, total));
            }
        });
    });

    let run_scorer = move |_| {
        let raw = scorer_in.get_untracked().trim().to_string();
        if raw.is_empty() {
            return;
        }
        spawn_local(async move {
            match api_get(&format!(
                "/api/v1/scoring/explain?title={}",
                url_encode(&raw)
            ))
            .await
            {
                Ok(v) => scorer_out.set(v),
                Err(e) => app.toast("danger", format!("Scorer error: {e}")),
            }
        });
    };

    view! {
        <div class="page-wrap">
            // Top Actionable Banners
            {move || {
                let st = app.status.get();
                let read_only = b_field(&st, &["runtime_mutations_locked", "mutations_locked", "shadow_read_only", "read_only"]);
                let (_, _, _, _, pending_prunes) = guardian_stats.get();
                let pending_prunes = pending_prunes.max(i_field(&st, &["pending_prune_proposals", "guardian_pending"]));
                let tx = transition_status.get();
                let tx_phase = s_field(&tx, &["phase"]).to_string();
                let tx_first_boot = b_field(&tx, &["first_boot_recommended"]);
                let tx_in_progress = matches!(
                    tx_phase.as_str(),
                    "discovered" | "shadow_synced" | "parity_verified" | "cutover_ready"
                );
                let show_tx_banner = !tx_banner_dismissed.get() && (tx_first_boot || tx_in_progress);
                let tx_score = tx.get("parity").map(|p| i_field(p, &["overall_score"])).unwrap_or(0);
                view! {
                    {show_tx_banner.then(|| view! {
                        <div class="banner info">
                            <div class="flex wrap">
                                <Icon kind=IconKind::Play size=16 />
                                {if tx_first_boot {
                                    view! {
                                        <span><strong>"First-Boot Setup Ready"</strong>" — auto-discover *arr apps, download clients & Plex into safe Shadow Sync."</span>
                                    }.into_any()
                                } else {
                                    let lbl = if tx_score > 0 {
                                        format!("{} · {}% parity", tx_phase.replace('_', " "), tx_score)
                                    } else {
                                        tx_phase.replace('_', " ")
                                    };
                                    view! {
                                        <span class="flex wrap">
                                            <strong>"Zero-Config Transition in progress"</strong>
                                            <StatusBadge tone="accent" label=lbl />
                                        </span>
                                    }.into_any()
                                }}
                            </div>
                            <div class="flex wrap">
                                <button
                                    class="btn sm primary"
                                    type="button"
                                    on:click=move |_| app.navigate(Route::Settings(SettingsTab::Transition))
                                >"Launch Zero-Config Transition"</button>
                                <button
                                    class="btn sm ghost"
                                    type="button"
                                    on:click=move |_| {
                                        set_stored("monarr_tx_banner_dismissed", "true", true);
                                        tx_banner_dismissed.set(true);
                                    }
                                >"Dismiss"</button>
                            </div>
                        </div>
                    })}
                    {read_only.then(|| view! {
                        <div class="banner warn">
                            <div class="flex">
                                <Icon kind=IconKind::Shield size=16 />
                                <span><strong>"Shadow Read-Only Mode active"</strong>" — live mutations and destructive actions are safety-locked."</span>
                            </div>
                            <button class="btn sm" type="button" on:click=move |_| app.navigate(Route::Settings(SettingsTab::Setup))>"Inspect Safety Locks"</button>
                        </div>
                    })}
                    {(pending_prunes > 0).then(|| view! {
                        <div class="banner info">
                            <div class="flex">
                                <Icon kind=IconKind::Ops size=16 />
                                <span><strong>{format!("{pending_prunes} Guardian prune proposal(s)")}</strong>" awaiting manual approval."</span>
                            </div>
                            <button class="btn sm primary" type="button" on:click=move |_| app.navigate(Route::Ops(OpsTab::Guardian))>"Review Proposals"</button>
                        </div>
                    })}
                }
            }}

            // KPI Strip
            {move || {
                let (lib_total, tv_cnt, mv_cnt) = lib_counts.get();
                let (xfer_total, xfer_active, dl, ul) = xfer_stats.get();
                let (prot_total, hnr, bonus, tag, _) = guardian_stats.get();
                let (idx_ok, idx_tot) = indexer_stats.get();
                let rd = readiness.get();
                let rss_mib = f_field(&rd, &["rss_mib"]);

                view! {
                    <div class="kpi-grid">
                        <KpiCard
                            label="Catalog Library".to_string()
                            value=lib_total.to_string()
                            detail=format!("{tv_cnt} series · {mv_cnt} movies")
                        />
                        <KpiCard
                            label="Active Pipeline".to_string()
                            value=xfer_total.to_string()
                            detail=format!("↓ {} · ↑ {} · {xfer_active} active", fmt_speed(dl), fmt_speed(ul))
                        />
                        <KpiCard
                            label="HnR Protected".to_string()
                            value=prot_total.to_string()
                            detail=format!("{hnr} HnR · {bonus} bonus · {tag} tag")
                        />
                        <KpiCard
                            label="Indexers & Footprint".to_string()
                            value=format!("{idx_ok}/{idx_tot}")
                            detail={if rss_mib > 0.0 { format!("RSS {rss_mib:.1} MiB") } else { "All probes nominal".to_string() }}
                        />
                    </div>
                }
            }}

            // Cutover Readiness & Quick Actions
            <div class="card">
                <div class="card-head">
                    <div>
                        <div class="card-title">"System & Cutover Readiness"</div>
                        <div class="card-sub">"Live safety, vault, hardlink, and indexer checks"</div>
                    </div>
                    <div class="flex wrap">
                        <button class="btn sm" type="button" on:click=move |_| app.navigate(Route::Globe)>"Swarm Globe"</button>
                        <button class="btn sm" type="button" on:click=move |_| app.navigate(Route::Pipeline(PipelineTab::Transfers))>"Transfers"</button>
                        <button class="btn sm primary" type="button" on:click=move |_| app.navigate(Route::Settings(SettingsTab::Setup))>"Setup & Modules"</button>
                    </div>
                </div>
                {move || {
                    let rd = readiness.get();
                    if rd.is_null() {
                        return view! { <div class="skeleton" style="height:48px;"></div> }.into_any();
                    }
                    let checks = arr_field(&rd, &["checks", "items"]).to_vec();
                    let is_check_ok = |c: &Value| {
                        let st = s_field(c, &["status"]);
                        st.eq_ignore_ascii_case("ok")
                            || st.eq_ignore_ascii_case("pass")
                            || b_field(c, &["ok", "passed", "ready"])
                    };
                    let ok_cnt = checks.iter().filter(|c| is_check_ok(c)).count();
                    let total_cnt = checks.len();
                    let mode_str = s_field(&rd, &["mode", "overall", "status"]).to_string();
                    let rss_mib = f_field(&rd, &["rss_mib"]);
                    let overall_tone = if total_cnt > 0 && ok_cnt == total_cnt {
                        "ok"
                    } else if ok_cnt > 0 {
                        "warn"
                    } else {
                        "info"
                    };
                    let overall_lbl = if total_cnt > 0 && ok_cnt == total_cnt {
                        format!("Ready ({ok_cnt}/{total_cnt})")
                    } else if total_cnt > 0 {
                        format!("{ok_cnt}/{total_cnt} Passing")
                    } else {
                        "Checking".to_string()
                    };
                    let summary_txt = if !mode_str.is_empty() && rss_mib > 0.0 {
                        format!("Mode: {mode_str} · RSS {rss_mib:.1} MiB")
                    } else if !mode_str.is_empty() {
                        format!("Mode: {mode_str}")
                    } else {
                        s_field(&rd, &["summary"]).to_string()
                    };
                    view! {
                        <div class="stack">
                            <div class="flex wrap">
                                <StatusBadge tone=overall_tone label=overall_lbl />
                                <span class="field-hint">{summary_txt}</span>
                            </div>
                            <div class="auto-grid">
                                {checks.into_iter().map(|c| {
                                    let name = s_field(&c, &["label", "name", "id"]).to_string();
                                    let st_str = s_field(&c, &["status"]);
                                    let ok = is_check_ok(&c);
                                    let tone = if ok {
                                        "ok"
                                    } else if st_str.eq_ignore_ascii_case("error") || st_str.eq_ignore_ascii_case("fail") {
                                        "danger"
                                    } else {
                                        "warn"
                                    };
                                    let badge_lbl = if ok {
                                        "Pass".to_string()
                                    } else if st_str.eq_ignore_ascii_case("warn") {
                                        "Warn".to_string()
                                    } else {
                                        "Attention".to_string()
                                    };
                                    let detail = s_field(&c, &["detail", "message"]).to_string();
                                    view! {
                                        <div class="subbox row">
                                            <div style="min-width:0;">
                                                <div style="font-weight:600;font-size:13px;">{name}</div>
                                                <div class="field-hint trunc">{detail}</div>
                                            </div>
                                            <StatusBadge tone=tone label=badge_lbl />
                                        </div>
                                    }
                                }).collect_view()}
                            </div>
                        </div>
                    }.into_any()
                }}
            </div>

            // Now Playing on Plex
            <Show when=move || !plex_sessions.get().is_empty()>
                <div class="card">
                    <div class="card-head">
                        <div class="card-title">"Now Playing on Plex"</div>
                        <button class="btn sm" type="button" on:click=move |_| app.navigate(Route::Ops(OpsTab::Plex))>"Plex Details"</button>
                    </div>
                    <div class="portal-rail-row">
                        {move || plex_sessions.get().into_iter().map(|s| {
                            let title = s_field(&s, &["title", "grandparent_title"]).to_string();
                            let user = s_field(&s, &["user", "username"]).to_string();
                            let state = s_field(&s, &["state", "player_state"]).to_string();
                            view! {
                                <div class="subbox" style="min-width:220px;">
                                    <div class="sensitive-text" style="font-weight:600;">{title}</div>
                                    <div class="field-hint sensitive-text">{format!("{user} · {state}")}</div>
                                </div>
                            }
                        }).collect_view()}
                    </div>
                </div>
            </Show>

            // Split Two-Col: Upcoming Releases & Quick Release Scorer
            <div class="two-col">
                <div class="card">
                    <div class="card-head">
                        <div>
                            <div class="card-title">"Upcoming Airs & Releases"</div>
                            <div class="card-sub">"Next monitored episodes and movie milestones"</div>
                        </div>
                        <button class="btn sm" type="button" on:click=move |_| app.navigate(Route::Schedule)>"Open Schedule"</button>
                    </div>
                    {move || {
                        let items = upcoming.get();
                        if items.is_empty() {
                            return view! { <EmptyState title="No upcoming releases".to_string() detail="Monitored schedule items will appear here.".to_string() /> }.into_any();
                        }
                        view! {
                            <div class="stack">
                                {items.into_iter().map(|it| {
                                    let title = s_field(&it, &["series_title", "title"]).to_string();
                                    let sub = schedule_detail_str(&it);
                                    let date = schedule_date_str(&it);
                                    view! {
                                        <div class="subbox row">
                                            <div style="min-width:0;">
                                                <div class="trunc sensitive-text" style="font-weight:600;">{title}</div>
                                                <div class="field-hint trunc">{sub}</div>
                                            </div>
                                            <span class="badge mono">{date}</span>
                                        </div>
                                    }
                                }).collect_view()}
                            </div>
                        }.into_any()
                    }}
                </div>

                <div class="card">
                    <div class="card-head">
                        <div>
                            <div class="card-title">"Quick Release Scorer & Parser"</div>
                            <div class="card-sub">"Test release tokens, quality rank, and custom-format scoring"</div>
                        </div>
                        <button class="btn sm" type="button" on:click=move |_| app.navigate(Route::Settings(SettingsTab::Indexers))>"Scorer Lab"</button>
                    </div>
                    <div class="flex">
                        <input
                            type="text"
                            style="flex:1;"
                            placeholder="Severance.S02E01.2160p.WEB-DL.DDP5.1.Atmos.DV-NTb"
                            prop:value=move || scorer_in.get()
                            on:input=move |ev| scorer_in.set(event_target_value(&ev))
                            on:keydown=move |ev| {
                                if ev.key() == "Enter" {
                                    run_scorer(());
                                }
                            }
                        />
                        <button class="btn primary" type="button" on:click=move |_| run_scorer(())>"Explain"</button>
                    </div>
                    {move || view! { <ScoreBreakdown value=scorer_out.get() /> }}
                </div>
            </div>

            // Autonomous Incidents + Live EventBus Stream
            <div class="card">
                <div class="card-head">
                    <div class="flex wrap">
                        <div class="card-title">"Active Stack & Live Events"</div>
                        {move || {
                            let ws = app.ws_state.get();
                            view! {
                                <StatusBadge
                                    tone=if ws == "live" { "ok" } else { "warn" }
                                    label=format!("WS: {ws}")
                                />
                            }
                        }}
                    </div>
                    <div class="flex wrap">
                        <div class="chip-bar">
                            {["all", "error", "warning", "transfer", "library"].into_iter().map(|f| {
                                let fs = f.to_string();
                                let fcmp = fs.clone();
                                view! {
                                    <button
                                        class=move || if ev_filter.get() == fcmp { "chip active" } else { "chip" }
                                        type="button"
                                        on:click=move |_| ev_filter.set(fs.clone())
                                    >{f}</button>
                                }
                            }).collect_view()}
                        </div>
                        <button class="btn sm" type="button" on:click=move |_| ev_paused.update(|p| *p = !*p)>
                            {move || if ev_paused.get() { "Resume Feed" } else { "Pause Feed" }}
                        </button>
                    </div>
                </div>

                <Show when=move || !incidents.get().is_empty()>
                    <div class="stack">
                        {move || incidents.get().into_iter().map(|inc| {
                            let id = s_field(&inc, &["id"]).to_string();
                            let title = s_field(&inc, &["title", "summary", "error"]).to_string();
                            let status = s_field(&inc, &["status"]).to_string();
                            let inc_c = inc.clone();
                            let id_d = id.clone();
                            view! {
                                <div class="banner warn">
                                    <div style="min-width:0;">
                                        <strong>{title}</strong>
                                        <div class="field-hint">{format!("Status: {status}")}</div>
                                    </div>
                                    <div class="flex">
                                        <button class="btn xs primary" type="button" on:click=move |_| app.pr_merge_target.set(Some(inc_c.clone()))>"Review & Merge PR"</button>
                                        <button
                                            class="btn xs"
                                            type="button"
                                            on:click=move |_| {
                                                let i = id_d.clone();
                                                spawn_local(async move {
                                                    let _ = api_post("/api/v1/assistant/incidents/dismiss", json!({ "id": i })).await;
                                                    app.trigger_refresh();
                                                });
                                            }
                                        >"Dismiss"</button>
                                    </div>
                                </div>
                            }
                        }).collect_view()}
                    </div>
                </Show>

                <div class="event-feed">
                    {move || {
                        if ev_paused.get() {
                            return view! { <div class="event-row"><span>"Event feed paused."</span></div> }.into_any();
                        }
                        let filt = ev_filter.get();
                        let list: Vec<Value> = app.events.get().into_iter().filter(|e| {
                            if filt == "all" {
                                return true;
                            }
                            let raw = serde_json::to_string(e).unwrap_or_default().to_lowercase();
                            raw.contains(&filt)
                        }).take(80).collect();

                        if list.is_empty() {
                            return view! { <div class="event-row"><span class="field-hint">"Waiting for live EventBus events..."</span></div> }.into_any();
                        }
                        list.into_iter().map(|ev| {
                            let (kind, ts, summary) = format_event_summary(&ev);
                            view! {
                                <div class="event-row">
                                    <div class="flex" style="min-width:0;flex:1;">
                                        <span class="badge">{kind}</span>
                                        <span class="trunc sensitive-text">{summary}</span>
                                    </div>
                                    <span class="mono field-hint">{ts}</span>
                                </div>
                            }
                        }).collect_view().into_any()
                    }}
                </div>
            </div>
        </div>
    }
}
