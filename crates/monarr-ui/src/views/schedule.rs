use crate::api::{
    api_get, api_post, arr_field, b_field, download_text_file, i_field, s_field, schedule_date_str,
    schedule_detail_str,
};
use crate::components::primitives::{EmptyState, SensitiveText, StatusBadge, StructuredData};
use crate::state::AppState;
use leptos::prelude::*;
use serde_json::{json, Value};
use std::collections::HashSet;
use wasm_bindgen_futures::spawn_local;

#[component]
pub fn ScheduleView() -> impl IntoView {
    let app = expect_context::<AppState>();
    let events = RwSignal::new(Vec::<Value>::new());
    let horizon_premieres = RwSignal::new(Vec::<Value>::new());
    let horizon_next = RwSignal::new(Vec::<Value>::new());
    let horizon_conflicts = RwSignal::new(Vec::<Value>::new());
    let horizon_recent = RwSignal::new(Vec::<Value>::new());
    let view_mode = RwSignal::new("month".to_string()); // month | week | agenda | forecast
    let kind_filter = RwSignal::new("all".to_string());
    let search = RwSignal::new(String::new());
    let selected_day = RwSignal::new(String::new());
    let horizon_mode = RwSignal::new("premieres".to_string()); // off | premieres | all
    let radar_drawer_open = RwSignal::new(false);
    let radar_tab = RwSignal::new("recent".to_string());

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/calendar").await {
                events.set(arr_field(&v, &["events", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/horizon/premieres").await {
                let mut list = Vec::new();
                for (key, fallback_kind) in [
                    ("new_tv", "tv"),
                    ("returning_tv", "tv"),
                    ("movies", "movie"),
                    ("items", ""),
                    ("premieres", ""),
                ] {
                    for p in arr_field(&v, &[key]) {
                        let mut item = p.clone();
                        item["_radar"] = json!(true);
                        if s_field(&item, &["kind", "media_kind"]).is_empty()
                            && !fallback_kind.is_empty()
                        {
                            item["kind"] = json!(fallback_kind);
                        }
                        list.push(item);
                    }
                }
                horizon_premieres.set(list);
            }
            if let Ok(v) = api_get("/api/v1/horizon/next").await {
                let list: Vec<Value> = arr_field(&v, &["items", "events"])
                    .iter()
                    .map(|p| {
                        let mut item = p.clone();
                        item["_radar"] = json!(true);
                        item
                    })
                    .collect();
                horizon_next.set(list);
            }
            if let Ok(v) = api_get("/api/v1/horizon/conflicts").await {
                horizon_conflicts.set(arr_field(&v, &["conflicts", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/horizon/recent").await {
                horizon_recent.set(arr_field(&v, &["items", "recent"]).to_vec());
            }
        });
    });

    let merged_items = move || -> Vec<Value> {
        let q = search.get().trim().to_lowercase();
        let kf = kind_filter.get();
        let hm = horizon_mode.get();
        let mut out: Vec<Value> = events.get();
        let mut seen_ids: HashSet<String> = HashSet::new();
        for it in &out {
            let eid = s_field(it, &["event_id", "node_id", "id"]);
            if !eid.is_empty() {
                seen_ids.insert(eid.to_string());
            }
        }
        if hm != "off" {
            for p in horizon_premieres.get() {
                let eid = s_field(&p, &["event_id", "id"]);
                if eid.is_empty() || seen_ids.insert(eid.to_string()) {
                    out.push(p);
                }
            }
            if hm == "all" {
                for p in horizon_next.get() {
                    let eid = s_field(&p, &["event_id", "id"]);
                    if eid.is_empty() || seen_ids.insert(eid.to_string()) {
                        out.push(p);
                    }
                }
            }
        }
        out.into_iter()
            .filter(|it| {
                let k = s_field(it, &["kind", "media_kind"]);
                if kf != "all" && !k.is_empty() && !k.eq_ignore_ascii_case(&kf) {
                    return false;
                }
                if !q.is_empty() {
                    let hay = format!(
                        "{} {} {}",
                        s_field(it, &["series_title", "title"]),
                        schedule_detail_str(it),
                        schedule_date_str(it),
                    )
                    .to_lowercase();
                    if !hay.contains(&q) {
                        return false;
                    }
                }
                true
            })
            .collect()
    };

    let export_ics = move |_| {
        let mut ics =
            String::from("BEGIN:VCALENDAR\nVERSION:2.0\nPRODID:-//Monarr//Schedule//EN\n");
        for it in merged_items() {
            let title = s_field(&it, &["series_title", "title"]);
            let date = schedule_date_str(&it).replace('-', "");
            if date.len() >= 8 {
                let d8 = &date[..8];
                ics.push_str(&format!(
                    "BEGIN:VEVENT\nDTSTART;VALUE=DATE:{d8}\nSUMMARY:{title}\nEND:VEVENT\n"
                ));
            }
        }
        ics.push_str("END:VCALENDAR\n");
        download_text_file("monarr-schedule.ics", "text/calendar;charset=utf-8", &ics);
    };

    view! {
        <div class="page-wrap">
            <div class="toolbar">
                <div class="toolbar-group">
                    <div class="segmented">
                        {["month", "week", "agenda", "forecast"].into_iter().map(|m| {
                            let ms = m.to_string();
                            let mcmp = ms.clone();
                            let lbl = match m { "month" => "Month", "week" => "Week", "agenda" => "Agenda", _ => "Horizon" };
                            view! {
                                <button
                                    class=move || if view_mode.get() == mcmp { "seg-btn active" } else { "seg-btn" }
                                    type="button"
                                    on:click=move |_| view_mode.set(ms.clone())
                                >{lbl}</button>
                            }
                        }).collect_view()}
                    </div>
                    <div class="segmented">
                        {["all", "tv", "movie"].into_iter().map(|k| {
                            let ks = k.to_string();
                            let kcmp = ks.clone();
                            view! {
                                <button class=move || if kind_filter.get() == kcmp { "seg-btn active" } else { "seg-btn" } type="button" on:click=move |_| kind_filter.set(ks.clone())>{k}</button>
                            }
                        }).collect_view()}
                    </div>
                </div>
                <div class="toolbar-group">
                    <input type="search" class="input-sm" style="width:200px;" placeholder="Filter title, episode..." prop:value=move || search.get() on:input=move |ev| search.set(event_target_value(&ev)) />
                    <button class="btn sm" type="button" on:click=move |_| radar_drawer_open.set(true)>
                        {move || format!("Radar Ops ({})", horizon_conflicts.get().len())}
                    </button>
                    <button class="btn sm" type="button" on:click=export_ics>"Export .ics"</button>
                </div>
            </div>

            <div class="card">
                <div class="row">
                    <div class="flex wrap">
                        <span class="field-label">"Horizon Radar Overlay"</span>
                        <div class="segmented">
                            {["off", "premieres", "all"].into_iter().map(|hm| {
                                let hs = hm.to_string();
                                let hcmp = hs.clone();
                                view! {
                                    <button class=move || if horizon_mode.get() == hcmp { "seg-btn active" } else { "seg-btn" } type="button" on:click=move |_| horizon_mode.set(hs.clone())>{hm}</button>
                                }
                            }).collect_view()}
                        </div>
                    </div>
                    <button
                        class="btn sm primary"
                        type="button"
                        on:click=move |_| {
                            spawn_local(async move {
                                match api_post("/api/v1/horizon/sync", json!({})).await {
                                    Ok(_) => { app.toast("ok", "Horizon synced"); app.trigger_refresh(); }
                                    Err(e) => app.toast("danger", e.to_string()),
                                }
                            });
                        }
                    >"Sync Horizon Sources"</button>
                </div>

                {move || {
                    let mut list = merged_items();
                    if list.is_empty() {
                        return view! { <EmptyState title="No scheduled releases in view".to_string() detail="Adjust filters or sync Horizon sources.".to_string() /> }.into_any();
                    }
                    let vm = view_mode.get();
                    if vm == "agenda" || vm == "forecast" {
                        if vm == "forecast" {
                            list.retain(|it| b_field(it, &["_radar"]));
                        }
                        list.sort_by_key(schedule_date_str);
                        view! {
                            <div class="table-wrap">
                                <table>
                                    <thead><tr><th>"Date"</th><th>"Title"</th><th>"Detail"</th><th>"Status / Heat"</th></tr></thead>
                                    <tbody>
                                        {list.into_iter().take(250).map(|it| {
                                            let date = schedule_date_str(&it);
                                            let title = s_field(&it, &["series_title", "title"]).to_string();
                                            let sub = schedule_detail_str(&it);
                                            let radar = b_field(&it, &["_radar"]);
                                            let heat = i_field(&it, &["heat_score", "heat"]);
                                            let dl = b_field(&it, &["has_file", "downloaded"]);
                                            view! {
                                                <tr>
                                                    <td class="mono">{if date.is_empty() { "TBD".to_string() } else { date }}</td>
                                                    <td><SensitiveText text=title /></td>
                                                    <td class="field-hint">{sub}</td>
                                                    <td>
                                                        {if radar {
                                                            view! { <StatusBadge tone="violet" label=format!("Radar · Heat {heat}") /> }.into_any()
                                                        } else if dl {
                                                            view! { <StatusBadge tone="ok" label="Downloaded".to_string() /> }.into_any()
                                                        } else {
                                                            view! { <StatusBadge tone="info" label="Scheduled".to_string() /> }.into_any()
                                                        }}
                                                    </td>
                                                </tr>
                                            }
                                        }).collect_view()}
                                    </tbody>
                                </table>
                            </div>
                        }.into_any()
                    } else {
                        // Day-grouped schedule layout + inspector
                        let mut by_day = std::collections::BTreeMap::<String, Vec<Value>>::new();
                        for it in list {
                            let d = schedule_date_str(&it);
                            let key = if d.is_empty() { "TBD".to_string() } else { d };
                            by_day.entry(key).or_default().push(it);
                        }
                        let today = js_sys::Date::new_0()
                            .to_iso_string()
                            .as_string()
                            .unwrap_or_default()
                            .chars()
                            .take(10)
                            .collect::<String>();
                        if vm == "week" && !today.is_empty() {
                            let keys: Vec<String> = by_day
                                .keys()
                                .filter(|k| k.as_str() != "TBD" && k.as_str() >= today.as_str())
                                .take(7)
                                .cloned()
                                .collect();
                            if !keys.is_empty() {
                                let keep: HashSet<String> = keys.into_iter().collect();
                                by_day.retain(|k, _| keep.contains(k));
                            }
                        }
                        let sel_day = selected_day.get();
                        let active_day = if !sel_day.is_empty() && by_day.contains_key(&sel_day) {
                            sel_day
                        } else if !today.is_empty() {
                            by_day
                                .keys()
                                .find(|k| k.as_str() != "TBD" && k.as_str() >= today.as_str())
                                .or_else(|| by_day.keys().find(|k| k.as_str() != "TBD"))
                                .or_else(|| by_day.keys().next())
                                .cloned()
                                .unwrap_or_default()
                        } else {
                            by_day.keys().next().cloned().unwrap_or_default()
                        };
                        let day_items = by_day.get(&active_day).cloned().unwrap_or_default();
                        let day_count = day_items.len();
                        let active_day_cmp = active_day.clone();
                        view! {
                            <div class="cal-layout">
                                <div class="auto-grid">
                                    {by_day.into_iter().map(|(day, arr)| {
                                        let d_click = day.clone();
                                        let active = active_day_cmp == day;
                                        view! {
                                            <div
                                                class=if active { "cal-cell selected" } else { "cal-cell" }
                                                style="border:1px solid var(--border-subtle);border-radius:var(--radius-sm);"
                                                on:click=move |_| selected_day.set(d_click.clone())
                                            >
                                                <div class="row"><strong class="mono">{day}</strong><span class="badge">{arr.len().to_string()}</span></div>
                                                {arr.into_iter().take(4).map(|it| {
                                                    let t = s_field(&it, &["series_title", "title"]).to_string();
                                                    let cls = if b_field(&it, &["_radar"]) { "cal-pill radar" } else if b_field(&it, &["has_file", "downloaded"]) { "cal-pill downloaded" } else { "cal-pill" };
                                                    view! { <div class=cls><SensitiveText text=t /></div> }
                                                }).collect_view()}
                                            </div>
                                        }
                                    }).collect_view()}
                                </div>
                                <div class="card">
                                    <div class="card-title">{format!("Day Inspector — {active_day} ({day_count})")}</div>
                                    <div class="stack">
                                        {day_items.into_iter().map(|it| {
                                            let radar = b_field(&it, &["_radar"]);
                                            let dl = b_field(&it, &["has_file", "downloaded"]);
                                            let badge_tone = if radar { "violet" } else if dl { "ok" } else { "info" };
                                            let badge_lbl = if radar {
                                                format!("Radar · Heat {}", i_field(&it, &["heat_score", "heat"]))
                                            } else if dl {
                                                "Downloaded".to_string()
                                            } else {
                                                "Scheduled".to_string()
                                            };
                                            view! {
                                                <div class="subbox row">
                                                    <div style="min-width:0;">
                                                        <div class="trunc sensitive-text" style="font-weight:600;"><SensitiveText text=s_field(&it, &["series_title", "title"]).to_string() /></div>
                                                        <div class="field-hint trunc">{schedule_detail_str(&it)}</div>
                                                    </div>
                                                    <StatusBadge tone=badge_tone label=badge_lbl />
                                                </div>
                                            }
                                        }).collect_view()}
                                    </div>
                                </div>
                            </div>
                        }.into_any()
                    }
                }}
            </div>

            <Show when=move || radar_drawer_open.get()>
                <div class="drawer-backdrop" on:click=move |_| radar_drawer_open.set(false)>
                    <aside class="drawer-panel wide" role="dialog" aria-modal="true" on:click=move |ev| ev.stop_propagation()>
                        <div class="drawer-head">
                            <div><h3>"Horizon Radar Ops"</h3><div class="card-sub">"Recent discoveries, source conflicts & curation"</div></div>
                            <div class="flex">
                                <button class="btn sm" type="button" on:click=move |_| { spawn_local(async move { let _ = api_post("/api/v1/horizon/curate", json!({ "dry_run": true })).await; app.toast("ok", "Curate dry-run complete"); }); }>"Curate Dry"</button>
                                <button class="btn sm primary" type="button" on:click=move |_| { spawn_local(async move { let _ = api_post("/api/v1/horizon/curate", json!({ "dry_run": false })).await; app.toast("ok", "Curate applied"); app.trigger_refresh(); }); }>"Curate Apply"</button>
                                <button class="btn sm" type="button" on:click=move |_| radar_drawer_open.set(false)>"Close"</button>
                            </div>
                        </div>
                        <div class="subnav-bar" style="padding:8px 20px;">
                            <div class="subnav-tabs">
                                <button class=move || if radar_tab.get() == "recent" { "subnav-tab active" } else { "subnav-tab" } type="button" on:click=move |_| radar_tab.set("recent".to_string())>"Recent Additions"</button>
                                <button class=move || if radar_tab.get() == "conflicts" { "subnav-tab active" } else { "subnav-tab" } type="button" on:click=move |_| radar_tab.set("conflicts".to_string())>"Conflicts"</button>
                            </div>
                        </div>
                        <div class="drawer-body">
                            {move || {
                                let list = if radar_tab.get() == "conflicts" { horizon_conflicts.get() } else { horizon_recent.get() };
                                if list.is_empty() {
                                    return view! { <EmptyState title="Nothing in queue".to_string() /> }.into_any();
                                }
                                list.into_iter().map(|it| {
                                    let title = s_field(&it, &["title", "series_title", "name", "id"]).to_string();
                                    let sub = s_field(&it, &["reason", "status", "source", "air_date"]).to_string();
                                    view! {
                                        <div class="card">
                                            <div class="row">
                                                <strong class="sensitive-text">{if title.is_empty() { "Radar Item".to_string() } else { title }}</strong>
                                                {(!sub.is_empty()).then(|| view! { <span class="badge info">{sub}</span> })}
                                            </div>
                                            <StructuredData value=it show_raw=true />
                                        </div>
                                    }
                                }).collect_view().into_any()
                            }}
                        </div>
                    </aside>
                </div>
            </Show>
        </div>
    }
}
