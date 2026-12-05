use crate::api::{
    api_get, api_post, arr_field, b_field, fmt_bytes, fmt_speed, i_field, s_field, url_encode,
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
    let plex_sessions = RwSignal::new(Vec::<Value>::new());
    let upcoming = RwSignal::new(Vec::<Value>::new());
    let incidents = RwSignal::new(Vec::<Value>::new());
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
            if let Ok(v) = api_get("/api/v1/plex/sessions").await {
                plex_sessions.set(arr_field(&v, &["sessions", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/calendar").await {
                let items = if let Some(a) = v.as_array() {
                    a.clone()
                } else {
                    arr_field(&v, &["events", "items"]).to_vec()
                };
                upcoming.set(items.into_iter().take(8).collect());
            }
            if let Ok(v) = api_get("/api/v1/assistant/incidents").await {
                incidents.set(arr_field(&v, &["incidents", "items"]).to_vec());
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
                let read_only = b_field(&st, &["mutations_locked", "shadow_read_only", "read_only"]);
                let pending_prunes = i_field(&st, &["pending_prune_proposals", "guardian_pending"]);
                view! {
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
                let st = app.status.get();
                let tv_cnt = i_field(&st, &["tv_count", "series_count"]);
                let mv_cnt = i_field(&st, &["movie_count", "movies_count"]);
                let lib_total = i_field(&st, &["library_count"]).max(tv_cnt + mv_cnt);
                let xfer_cnt = i_field(&st, &["transfer_count", "active_transfers"]);
                let dl = i_field(&st, &["dl_rate_bps", "download_rate_bps"]).max(0) as u64;
                let ul = i_field(&st, &["ul_rate_bps", "upload_rate_bps"]).max(0) as u64;
                let hnr_cnt = i_field(&st, &["hnr_protected_count", "protected_transfers"]);
                let idx_ok = i_field(&st, &["healthy_indexers", "indexers_ready"]);
                let idx_tot = i_field(&st, &["total_indexers", "indexers_total"]);
                let rss = i_field(&st, &["rss_bytes", "memory_bytes"]).max(0) as u64;

                view! {
                    <div class="kpi-grid">
                        <KpiCard
                            label="Catalog Library".to_string()
                            value=lib_total.to_string()
                            detail=format!("{tv_cnt} series · {mv_cnt} movies")
                        />
                        <KpiCard
                            label="Active Pipeline".to_string()
                            value=xfer_cnt.to_string()
                            detail=format!("↓ {} · ↑ {}", fmt_speed(dl), fmt_speed(ul))
                        />
                        <KpiCard
                            label="HnR Protected".to_string()
                            value=hnr_cnt.to_string()
                            detail="Inode & tracker obligations guarded".to_string()
                        />
                        <KpiCard
                            label="Indexers & Footprint".to_string()
                            value=format!("{idx_ok}/{idx_tot}")
                            detail={if rss > 0 { format!("RSS {}", fmt_bytes(rss)) } else { "All probes nominal".to_string() }}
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
                    let overall = s_field(&rd, &["overall", "status"]).to_string();
                    view! {
                        <div class="stack">
                            <div class="flex wrap">
                                <StatusBadge
                                    tone=if overall.eq_ignore_ascii_case("ready") || overall.eq_ignore_ascii_case("ok") { "ok" } else { "warn" }
                                    label=if overall.is_empty() { "Checking".to_string() } else { overall }
                                />
                                <span class="field-hint">{s_field(&rd, &["summary", "mode"]).to_string()}</span>
                            </div>
                            <div class="auto-grid">
                                {checks.into_iter().map(|c| {
                                    let name = s_field(&c, &["name", "id", "label"]).to_string();
                                    let ok = b_field(&c, &["ok", "passed", "ready"]);
                                    let detail = s_field(&c, &["detail", "message"]).to_string();
                                    view! {
                                        <div class="subbox row">
                                            <div style="min-width:0;">
                                                <div style="font-weight:600;font-size:13px;">{name}</div>
                                                <div class="field-hint trunc">{detail}</div>
                                            </div>
                                            <StatusBadge tone=if ok { "ok" } else { "warn" } label=if ok { "Pass".to_string() } else { "Attention".to_string() } />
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
                                    let sub = s_field(&it, &["episode_title", "release_type"]).to_string();
                                    let date = s_field(&it, &["air_date", "date"]).to_string();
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
                        <StatusBadge
                            tone=if app.ws_state.get() == "live" { "ok" } else { "warn" }
                            label=format!("WS: {}", app.ws_state.get())
                        />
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
                            let kind = s_field(&ev, &["event_type", "kind", "type"]).to_string();
                            let msg = s_field(&ev, &["message", "title", "summary"]).to_string();
                            let ts = s_field(&ev, &["timestamp", "created_at", "ts"]).to_string();
                            let fallback = if msg.is_empty() { serde_json::to_string(&ev).unwrap_or_default() } else { msg };
                            view! {
                                <div class="event-row">
                                    <div class="flex" style="min-width:0;flex:1;">
                                        <span class="badge">{if kind.is_empty() { "event".to_string() } else { kind }}</span>
                                        <span class="trunc sensitive-text">{fallback}</span>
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
