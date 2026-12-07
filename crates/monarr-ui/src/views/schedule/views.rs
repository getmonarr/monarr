use super::kit::{
    btn, btn_dyn, div_t, el, empty, empty_state, segmented_cb, sensitive, span_t, status_badge,
};
use super::model::{
    is_weekend_col, month_grid_days, normalize_card_size, parse_calendar_event, sort_day_events,
    week_days, weekday_headers, CalDate, CalendarEvent, EventStatus, KindFilter, PremiereFilter,
    PremieresGroups, WeekStart,
};
use crate::api::{
    api_post, arr_field, b_field, i_field, s_field, schedule_date_str, set_stored, url_encode,
};
use crate::components::icons::{Icon, IconKind};
use crate::components::primitives::RawJsonDetails;
use crate::state::{AppState, DetailTarget, ISearchTarget};
use leptos::prelude::*;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use wasm_bindgen_futures::spawn_local;

fn media_icon_kind(kind: &str) -> IconKind {
    if kind.eq_ignore_ascii_case("movie") {
        IconKind::Movie
    } else {
        IconKind::Tv
    }
}

fn event_meta_line(ev: &CalendarEvent) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(code) = &ev.episode_code {
        parts.push(code.clone());
    }
    if let Some(ep) = &ev.episode_title {
        parts.push(ep.clone());
    }
    if let Some(ms) = &ev.milestone_label {
        parts.push(ms.clone());
    }
    if let Some(hm) = &ev.local_hm {
        parts.push(hm.clone());
    }
    if !ev.network.is_empty() {
        parts.push(ev.network.clone());
    } else if ev.is_streaming {
        parts.push("Streaming".to_string());
    }
    if !ev.quality_profile.is_empty() {
        parts.push(ev.quality_profile.clone());
    }
    if ev.is_radar && ev.heat_score > 0 {
        parts.push(format!("Heat {}", ev.heat_score));
    }
    parts.join(" · ")
}

fn pill_tooltip(ev: &CalendarEvent) -> String {
    let mut parts = vec![ev.display_title.clone()];
    let meta = event_meta_line(ev);
    if !meta.is_empty() {
        parts.push(meta);
    }
    parts.push(format!("{} {}", ev.status.symbol(), ev.status.label()));
    parts.join(" — ")
}

fn group_by_date(
    events: &[CalendarEvent],
) -> (BTreeMap<CalDate, Vec<CalendarEvent>>, Vec<CalendarEvent>) {
    let mut by_day: BTreeMap<CalDate, Vec<CalendarEvent>> = BTreeMap::new();
    let mut undated: Vec<CalendarEvent> = Vec::new();
    for ev in events {
        if let Some(d) = ev.date {
            by_day.entry(d).or_default().push(ev.clone());
        } else {
            undated.push(ev.clone());
        }
    }
    for list in by_day.values_mut() {
        sort_day_events(list);
    }
    sort_day_events(&mut undated);
    (by_day, undated)
}

fn spawn_horizon_post(
    app: AppState,
    ep: String,
    body: Value,
    busy_key: String,
    ok_msg: &'static str,
    on_action_busy: RwSignal<Option<String>>,
) {
    on_action_busy.set(Some(busy_key));
    spawn_local(async move {
        let res = api_post(&ep, body).await;
        on_action_busy.set(None);
        match res {
            Ok(_) => {
                app.toast("ok", ok_msg);
                app.trigger_refresh();
            }
            Err(e) => app.toast("danger", e.to_string()),
        }
    });
}

fn render_event_actions(
    app: AppState,
    ev: &CalendarEvent,
    on_action_busy: RwSignal<Option<String>>,
) -> Vec<AnyView> {
    let mut actions: Vec<AnyView> = Vec::new();

    if let Some(cid) = &ev.catalog_item_id {
        let cid_det = cid.clone();
        actions.push(btn("btn xs", "Details", move || {
            app.detail_target.set(Some(DetailTarget {
                item_id: cid_det.clone(),
                initial_tab: "overview".to_string(),
            }));
        }));

        if !ev.has_file {
            let cid_src = cid.clone();
            let search_label = if let Some(code) = &ev.episode_code {
                format!("{} {}", ev.display_title, code)
            } else {
                ev.display_title.clone()
            };
            let search_query = search_label.clone();
            let node_id = ev.node_id.clone();
            actions.push(btn("btn xs primary", "Search", move || {
                app.isearch_target.set(Some(ISearchTarget {
                    item_id: cid_src.clone(),
                    title: search_label.clone(),
                    query: search_query.clone(),
                    node_id: node_id.clone(),
                }));
            }));
        }
    }

    if let Some(tid) = &ev.title_id {
        if !ev.in_library {
            let tid_track = tid.clone();
            let key_track = format!("track:{tid_track}");
            let key_track_cmp = key_track.clone();
            actions.push(btn_dyn(
                || "btn xs primary",
                move || on_action_busy.get().as_deref() == Some(&key_track_cmp),
                || "Track".to_string(),
                move || {
                    let ep = format!("/api/v1/horizon/titles/{}/track", url_encode(&tid_track));
                    spawn_horizon_post(
                        app,
                        ep,
                        json!({}),
                        key_track.clone(),
                        "Tracked title added to library",
                        on_action_busy,
                    );
                },
            ));

            let tid_ign = tid.clone();
            let key_ign = format!("ignore:{tid_ign}");
            let key_ign_cmp = key_ign.clone();
            actions.push(btn_dyn(
                || "btn xs",
                move || on_action_busy.get().as_deref() == Some(&key_ign_cmp),
                || "Ignore".to_string(),
                move || {
                    let ep = format!("/api/v1/horizon/titles/{}/state", url_encode(&tid_ign));
                    spawn_horizon_post(
                        app,
                        ep,
                        json!({ "curation_state": "ignored" }),
                        key_ign.clone(),
                        "Horizon title ignored",
                        on_action_busy,
                    );
                },
            ));
        }
    }

    actions
}

fn render_premiere_tag(tag: Option<&'static str>) -> AnyView {
    match tag {
        Some(t) => view! { <span class="cal-pill-tag">{t}</span> }.into_any(),
        None => empty(),
    }
}

pub fn render_month_grid(
    anchor: CalDate,
    today: CalDate,
    selected_day: CalDate,
    week_start: WeekStart,
    compact: bool,
    events: &[CalendarEvent],
    on_select: Arc<dyn Fn(CalDate) + Send + Sync>,
) -> AnyView {
    let headers = weekday_headers(week_start);
    let grid_days = month_grid_days(anchor.year, anchor.month, week_start);
    let (by_day, _) = group_by_date(events);
    let max_pills = if compact { 4 } else { 3 };

    let header_views: Vec<AnyView> = headers
        .iter()
        .enumerate()
        .map(|(col_idx, dow)| {
            let cls = if is_weekend_col(col_idx, week_start) {
                "cal-dow weekend"
            } else {
                "cal-dow"
            };
            view! {
                <div class=cls role="columnheader">{*dow}</div>
            }
            .into_any()
        })
        .collect();

    let cell_views: Vec<AnyView> = grid_days
        .into_iter()
        .map(|d| {
            let day_events = by_day.get(&d).map(Vec::as_slice).unwrap_or(&[]);
            let count = day_events.len();
            let is_outside = d.month != anchor.month || d.year != anchor.year;
            let is_today = d == today;
            let is_selected = d == selected_day;

            let mut cls = String::from("cal-cell");
            if is_outside {
                cls.push_str(" outside");
            }
            if d.is_weekend() {
                cls.push_str(" weekend");
            }
            if is_today {
                cls.push_str(" today");
            }
            if is_selected {
                cls.push_str(" selected");
            }

            let aria_label = format!(
                "{} {}, {}, {} {}",
                d.month_name(),
                d.day,
                d.year,
                count,
                if count == 1 { "release" } else { "releases" }
            );

            let num_cls = if is_today {
                "cal-day-num today-badge"
            } else {
                "cal-day-num"
            };
            let month_tag = if d.day == 1 {
                view! { <span class="cal-day-month-tag">{d.month_short()}</span> }.into_any()
            } else {
                empty()
            };
            let count_badge = if count > 0 {
                view! { <span class="cal-day-count">{count.to_string()}</span> }.into_any()
            } else {
                empty()
            };

            let pills: Vec<AnyView> = day_events
                .iter()
                .take(max_pills)
                .map(|ev| {
                    let pill_cls = ev.status.pill_class();
                    let sym = ev.status.symbol();
                    let tip = pill_tooltip(ev);
                    let code_view = match &ev.episode_code {
                        Some(code) => {
                            view! { <span class="cal-pill-code mono">{code.clone()}</span> }.into_any()
                        }
                        None => empty(),
                    };
                    let tag_view = render_premiere_tag(ev.premiere_tag);
                    view! {
                        <div class=pill_cls title=tip>
                            <span class="cal-pill-sym" aria-hidden="true">{sym}</span>
                            {code_view}
                            <span class="cal-pill-title sensitive-text">{ev.display_title.clone()}</span>
                            {tag_view}
                        </div>
                    }
                    .into_any()
                })
                .collect();

            let more_view = if count > max_pills {
                view! { <div class="cal-more">{format!("+{} more", count - max_pills)}</div> }
                    .into_any()
            } else {
                empty()
            };

            let dots: Vec<AnyView> = day_events
                .iter()
                .take(5)
                .map(|ev| view! { <span class=ev.status.dot_class()></span> }.into_any())
                .collect();

            let select_cb = on_select.clone();
            let aria_selected = if is_selected { "true" } else { "false" };
            let aria_current = is_today.then_some("date");

            view! {
                <button
                    type="button"
                    class=cls
                    role="gridcell"
                    tabindex="0"
                    aria-selected=aria_selected
                    aria-current=aria_current
                    aria-label=aria_label
                    on:click=move |_| select_cb(d)
                >
                    <div class="cal-cell-head">
                        <span class=num_cls>
                            {month_tag}
                            <span>{d.day.to_string()}</span>
                        </span>
                        {count_badge}
                    </div>
                    <div class="cal-cell-pills">
                        {pills}
                        {more_view}
                    </div>
                    <div class="cal-cell-dots" aria-hidden="true">
                        {dots}
                    </div>
                </button>
            }
            .into_any()
        })
        .collect();

    let grid_label = format!("{} {} calendar", anchor.month_name(), anchor.year);
    view! {
        <div class="cal-grid" role="grid" aria-label=grid_label>
            {header_views}
            {cell_views}
        </div>
    }
    .into_any()
}

pub fn render_week_board(
    anchor: CalDate,
    today: CalDate,
    selected_day: CalDate,
    week_start: WeekStart,
    events: &[CalendarEvent],
    on_select: Arc<dyn Fn(CalDate) + Send + Sync>,
    on_open_detail: Arc<dyn Fn(String) + Send + Sync>,
) -> AnyView {
    let days = week_days(anchor, week_start);
    let (by_day, _) = group_by_date(events);

    let cols: Vec<AnyView> = days
        .into_iter()
        .map(|d| {
            let day_events = by_day.get(&d).map(Vec::as_slice).unwrap_or(&[]);
            let count = day_events.len();
            let is_today = d == today;
            let is_selected = d == selected_day;

            let mut cls = String::from("cal-week-col");
            if d.is_weekend() {
                cls.push_str(" weekend");
            }
            if is_today {
                cls.push_str(" today");
            }
            if is_selected {
                cls.push_str(" selected");
            }

            let count_view = if count > 0 {
                view! { <span class="cal-day-count">{count.to_string()}</span> }.into_any()
            } else {
                empty()
            };

            let body_views: Vec<AnyView> = if day_events.is_empty() {
                vec![view! { <div class="cal-week-empty">"No releases"</div> }.into_any()]
            } else {
                day_events
                    .iter()
                    .map(|ev| {
                        let card_cls = format!("cal-week-card {}", ev.status.css_modifier());
                        let time_or_ms = ev
                            .local_hm
                            .clone()
                            .or_else(|| ev.milestone_label.clone())
                            .unwrap_or_default();
                        let time_view = if !time_or_ms.is_empty() {
                            view! { <span class="mono" style="font-size:11px;color:var(--ink-3);">{time_or_ms}</span> }.into_any()
                        } else {
                            empty()
                        };

                        let mut meta_parts: Vec<String> = Vec::new();
                        if let Some(code) = &ev.episode_code {
                            meta_parts.push(code.clone());
                        }
                        if let Some(ep) = &ev.episode_title {
                            meta_parts.push(ep.clone());
                        }
                        if meta_parts.is_empty() {
                            if let Some(ms) = &ev.milestone_label {
                                if ev.local_hm.is_some() {
                                    meta_parts.push(ms.clone());
                                }
                            }
                        }
                        let meta_str = meta_parts.join(" · ");
                        let meta_view = if !meta_str.is_empty() {
                            view! { <div class="cal-week-card-meta">{meta_str}</div> }.into_any()
                        } else {
                            empty()
                        };

                        let net_str = if !ev.network.is_empty() {
                            ev.network.clone()
                        } else if ev.is_streaming {
                            "Streaming".to_string()
                        } else {
                            String::new()
                        };
                        let net_view = if !net_str.is_empty() {
                            view! { <span class="trunc">{net_str}</span> }.into_any()
                        } else {
                            empty()
                        };

                        let badge_cls = format!("badge {}", ev.status.badge_tone());
                        let status_text = format!("{} {}", ev.status.symbol(), ev.status.label());
                        let tag_view = render_premiere_tag(ev.premiere_tag);
                        let ico = media_icon_kind(&ev.kind);

                        let sel_cb = on_select.clone();
                        let detail_cb = on_open_detail.clone();
                        let cid_opt = ev.catalog_item_id.clone();
                        let sel_cb_key = on_select.clone();
                        let detail_cb_key = on_open_detail.clone();
                        let cid_opt_key = ev.catalog_item_id.clone();

                        view! {
                            <div
                                class=card_cls
                                role="button"
                                tabindex="0"
                                on:click=move |e| {
                                    e.stop_propagation();
                                    sel_cb(d);
                                    if let Some(cid) = &cid_opt {
                                        detail_cb(cid.clone());
                                    }
                                }
                                on:keydown=move |e| {
                                    let k = e.key();
                                    if k == "Enter" || k == " " {
                                        e.prevent_default();
                                        e.stop_propagation();
                                        sel_cb_key(d);
                                        if let Some(cid) = &cid_opt_key {
                                            detail_cb_key(cid.clone());
                                        }
                                    }
                                }
                            >
                                <div class="row" style="gap:4px;">
                                    <span class="flex" style="gap:4px;min-width:0;">
                                        <Icon kind=ico size=12 />
                                        {time_view}
                                    </span>
                                    {tag_view}
                                </div>
                                <div class="cal-week-card-title sensitive-text">{ev.display_title.clone()}</div>
                                {meta_view}
                                <div class="cal-week-card-foot">
                                    {net_view}
                                    <span class=badge_cls>{status_text}</span>
                                </div>
                            </div>
                        }
                        .into_any()
                    })
                    .collect()
            };

            let sel_col = on_select.clone();
            let col_label = format!("{} {} {}", d.weekday_full(), d.month_short(), d.day);
            view! {
                <div
                    class=cls
                    role="group"
                    tabindex="0"
                    aria-label=col_label
                    on:click=move |_| sel_col(d)
                >
                    <div class="cal-week-col-head">
                        <div class="cal-week-col-dow">{format!("{} · {}", d.weekday_short(), d.month_short())}</div>
                        <div class="flex" style="gap:6px;">
                            <span class="cal-week-col-num">{d.day.to_string()}</span>
                            {count_view}
                        </div>
                    </div>
                    <div class="cal-week-col-body">
                        {body_views}
                    </div>
                </div>
            }
            .into_any()
        })
        .collect();

    view! {
        <div class="cal-week-grid">{cols}</div>
    }
    .into_any()
}

pub fn render_day_inspector(
    app: AppState,
    selected_day: CalDate,
    today: CalDate,
    events: &[CalendarEvent],
    first_upcoming_day: Option<CalDate>,
    on_jump_day: Arc<dyn Fn(CalDate) + Send + Sync>,
    on_action_busy: RwSignal<Option<String>>,
) -> AnyView {
    let mut day_events: Vec<CalendarEvent> = events
        .iter()
        .filter(|ev| ev.date == Some(selected_day))
        .cloned()
        .collect();
    sort_day_events(&mut day_events);

    let full_date = format!(
        "{}, {} {}, {}",
        selected_day.weekday_full(),
        selected_day.month_short(),
        selected_day.day,
        selected_day.year
    );
    let rel_label = selected_day.relative_label(today);
    let rel_tone = match rel_label.as_str() {
        "Today" => "accent",
        "Tomorrow" => "info",
        _ => "",
    };

    let mut counts: BTreeMap<EventStatus, usize> = BTreeMap::new();
    for ev in &day_events {
        *counts.entry(ev.status).or_insert(0) += 1;
    }
    let total = day_events.len();

    let mut summary_chips: Vec<AnyView> = vec![view! {
        <span class="badge mono">{format!("{total} {}", if total == 1 { "release" } else { "releases" })}</span>
    }
    .into_any()];
    for st in [
        EventStatus::Missing,
        EventStatus::AiringToday,
        EventStatus::Scheduled,
        EventStatus::Downloaded,
        EventStatus::Radar,
        EventStatus::Unmonitored,
    ] {
        let c = counts.get(&st).copied().unwrap_or(0);
        if c > 0 {
            summary_chips.push(status_badge(st.badge_tone(), format!("{c} {}", st.label())));
        }
    }

    let body_view = if day_events.is_empty() {
        let jump_btn = match first_upcoming_day {
            Some(next_d) => {
                let cb = on_jump_day.clone();
                let lbl = format!(
                    "Jump to next release ({} {}) →",
                    next_d.month_short(),
                    next_d.day
                );
                view! {
                    <div style="margin-top:8px;">
                        <button class="btn sm primary" type="button" on:click=move |_| cb(next_d)>
                            {lbl}
                        </button>
                    </div>
                }
                .into_any()
            }
            None => empty(),
        };
        view! {
            <div class="empty-state" style="padding:24px 14px;">
                <Icon kind=IconKind::Schedule size=20 />
                <div style="font-weight:600;color:var(--ink-1);">"No releases on this day"</div>
                <div class="field-hint">"Select another day in the calendar or adjust filters."</div>
                {jump_btn}
            </div>
        }
        .into_any()
    } else {
        let items: Vec<AnyView> = day_events
            .iter()
            .map(|ev| {
                let item_cls = format!("cal-insp-item {}", ev.status.css_modifier());
                let thumb_view = match &ev.poster_url {
                    Some(url) => view! {
                        <img class="cal-insp-thumb" src=url.clone() alt="" loading="lazy" />
                    }
                    .into_any(),
                    None => empty(),
                };
                let ico = media_icon_kind(&ev.kind);
                let tag_view = render_premiere_tag(ev.premiere_tag);
                let badge = status_badge(ev.status.badge_tone(), ev.status.label().to_string());
                let meta_line = event_meta_line(ev);
                let meta_view = if !meta_line.is_empty() {
                    view! { <div class="cal-insp-meta">{meta_line}</div> }.into_any()
                } else {
                    empty()
                };
                let overview_view = if !ev.overview.is_empty() {
                    view! { <div class="cal-insp-overview sensitive-text">{ev.overview.clone()}</div> }
                        .into_any()
                } else {
                    empty()
                };
                let actions = render_event_actions(app, ev, on_action_busy);
                let actions_view = if !actions.is_empty() {
                    view! { <div class="cal-insp-actions">{actions}</div> }.into_any()
                } else {
                    empty()
                };

                view! {
                    <div class=item_cls>
                        <div class="cal-insp-item-top">
                            {thumb_view}
                            <div class="cal-insp-title">
                                <span class="flex" style="gap:5px;flex-wrap:wrap;">
                                    <Icon kind=ico size=14 />
                                    {sensitive(ev.display_title.clone())}
                                    {tag_view}
                                </span>
                            </div>
                            {badge}
                        </div>
                        {meta_view}
                        {overview_view}
                        {actions_view}
                    </div>
                }
                .into_any()
            })
            .collect();
        view! { <div class="cal-insp-list">{items}</div> }.into_any()
    };

    view! {
        <aside class="card cal-inspector" aria-label="Day Inspector">
            <div class="cal-insp-head">
                <div class="cal-insp-date">{full_date}</div>
                {status_badge(rel_tone, rel_label)}
                <div class="cal-insp-summary">{summary_chips}</div>
            </div>
            {body_view}
        </aside>
    }
    .into_any()
}

fn render_agenda_day_block(
    app: AppState,
    header_title: String,
    rel_badge: Option<(&'static str, String)>,
    is_today: bool,
    items: Vec<CalendarEvent>,
    on_action_busy: RwSignal<Option<String>>,
) -> AnyView {
    let day_cls = if is_today {
        "cal-agenda-day today"
    } else {
        "cal-agenda-day"
    };
    let count_lbl = format!(
        "{} {}",
        items.len(),
        if items.len() == 1 {
            "release"
        } else {
            "releases"
        }
    );
    let rel_view = match rel_badge {
        Some((tone, lbl)) => status_badge(tone, lbl),
        None => empty(),
    };

    let rows: Vec<AnyView> = items
        .iter()
        .map(|ev| {
            let time_str = ev.local_hm.clone().unwrap_or_else(|| "All day".to_string());
            let ico = media_icon_kind(&ev.kind);
            let kind_lbl = if ev.kind.eq_ignore_ascii_case("movie") {
                "Movie"
            } else {
                "TV"
            };
            let code_view = match &ev.episode_code {
                Some(code) => view! { <span class="badge mono">{code.clone()}</span> }.into_any(),
                None => empty(),
            };
            let tag_view = render_premiere_tag(ev.premiere_tag);
            let meta_line = event_meta_line(ev);
            let sub_view = if !meta_line.is_empty() {
                view! { <div class="cal-agenda-sub">{meta_line}</div> }.into_any()
            } else {
                empty()
            };
            let badge = status_badge(ev.status.badge_tone(), ev.status.label().to_string());
            let actions = render_event_actions(app, ev, on_action_busy);

            view! {
                <div class="cal-agenda-row">
                    <div class="cal-agenda-time">{time_str}</div>
                    <div class="cal-agenda-kind">
                        <Icon kind=ico size=14 />
                        <span>{kind_lbl}</span>
                    </div>
                    <div class="cal-agenda-main">
                        <div class="cal-agenda-title flex wrap" style="gap:6px;">
                            {sensitive(ev.display_title.clone())}
                            {code_view}
                            {tag_view}
                        </div>
                        {sub_view}
                    </div>
                    {badge}
                    <div class="cal-agenda-actions">{actions}</div>
                </div>
            }
            .into_any()
        })
        .collect();

    view! {
        <section class=day_cls>
            <div class="cal-agenda-day-head">
                <span class="flex wrap" style="gap:8px;">
                    <span>{header_title}</span>
                    {rel_view}
                </span>
                <span class="badge mono">{count_lbl}</span>
            </div>
            {rows}
        </section>
    }
    .into_any()
}

pub fn render_agenda_view(
    app: AppState,
    today: CalDate,
    events: &[CalendarEvent],
    on_action_busy: RwSignal<Option<String>>,
) -> AnyView {
    let (by_day, undated) = group_by_date(events);
    if by_day.is_empty() && undated.is_empty() {
        return empty_state(
            "No scheduled releases in range",
            "Adjust filters, switch periods, or sync Horizon sources.",
        );
    }

    let mut blocks: Vec<AnyView> = by_day
        .into_iter()
        .map(|(d, items)| {
            let title = format!(
                "{}, {} {}, {}",
                d.weekday_full(),
                d.month_short(),
                d.day,
                d.year
            );
            let rel = d.relative_label(today);
            let tone = match rel.as_str() {
                "Today" => "accent",
                "Tomorrow" => "info",
                _ => "",
            };
            render_agenda_day_block(
                app,
                title,
                Some((tone, rel)),
                d == today,
                items,
                on_action_busy,
            )
        })
        .collect();

    if !undated.is_empty() {
        blocks.push(render_agenda_day_block(
            app,
            "TBD · Date Pending".to_string(),
            None,
            false,
            undated,
            on_action_busy,
        ));
    }

    view! {
        <div class="cal-agenda-list">{blocks}</div>
    }
    .into_any()
}

fn filter_premiere_bucket(
    items: &[CalendarEvent],
    kind: KindFilter,
    query: &str,
) -> Vec<CalendarEvent> {
    let q = query.trim().to_lowercase();
    items
        .iter()
        .filter(|ev| {
            let kind_ok = match kind {
                KindFilter::All => true,
                KindFilter::Tv => ev.kind.eq_ignore_ascii_case("tv"),
                KindFilter::Movie => ev.kind.eq_ignore_ascii_case("movie"),
            };
            if !kind_ok {
                return false;
            }
            if q.is_empty() {
                return true;
            }
            let date_iso = ev.date.map(CalDate::format_iso).unwrap_or_default();
            ev.display_title.to_lowercase().contains(&q)
                || ev.network.to_lowercase().contains(&q)
                || ev.overview.to_lowercase().contains(&q)
                || ev
                    .episode_title
                    .as_deref()
                    .is_some_and(|t| t.to_lowercase().contains(&q))
                || date_iso.contains(&q)
        })
        .cloned()
        .collect()
}

fn render_premiere_section(
    app: AppState,
    heading: &'static str,
    items: Vec<CalendarEvent>,
    on_action_busy: RwSignal<Option<String>>,
) -> AnyView {
    let count = items.len();
    let cards: Vec<AnyView> = items
        .iter()
        .map(|ev| {
            let ico = media_icon_kind(&ev.kind);
            let poster_view = match &ev.poster_url {
                Some(url) => view! {
                    <img class="cal-premiere-poster" src=url.clone() alt="" loading="lazy" />
                }
                .into_any(),
                None => view! {
                    <div class="cal-premiere-poster">
                        <Icon kind=ico size=20 />
                    </div>
                }
                .into_any(),
            };

            let date_lbl = ev
                .date
                .map(|d| format!("{} {}", d.month_short(), d.day))
                .unwrap_or_else(|| "TBD".to_string());
            let heat_view = if ev.heat_score > 0 {
                status_badge("violet", format!("Heat {}", ev.heat_score))
            } else {
                empty()
            };
            let net_view = if !ev.network.is_empty() {
                view! { <span class="badge">{ev.network.clone()}</span> }.into_any()
            } else if ev.is_streaming {
                view! { <span class="badge info">"Streaming"</span> }.into_any()
            } else {
                empty()
            };
            let rating_view = match ev.rating {
                Some(r) if r > 0.0 => view! { <span class="badge mono">{format!("★ {r:.1}")}</span> }.into_any(),
                _ => empty(),
            };
            let tag_view = render_premiere_tag(ev.premiere_tag);
            let overview_view = if !ev.overview.is_empty() {
                view! { <div class="cal-premiere-overview sensitive-text">{ev.overview.clone()}</div> }
                    .into_any()
            } else {
                empty()
            };
            let actions = render_event_actions(app, ev, on_action_busy);

            view! {
                <article class="cal-premiere-card">
                    {poster_view}
                    <div class="cal-premiere-body">
                        <div class="cal-premiere-title flex wrap" style="gap:6px;">
                            {sensitive(ev.display_title.clone())}
                            {tag_view}
                        </div>
                        <div class="cal-premiere-meta">
                            <span class="badge mono">{date_lbl}</span>
                            {heat_view}
                            {net_view}
                            {rating_view}
                        </div>
                        {overview_view}
                        <div class="cal-premiere-actions">{actions}</div>
                    </div>
                </article>
            }
            .into_any()
        })
        .collect();

    view! {
        <section class="cal-premieres-section">
            <div class="cal-premieres-head">
                <h3 style="margin:0;font-size:15px;">{heading}</h3>
                <span class="badge mono">{count.to_string()}</span>
            </div>
            <div class="cal-premieres-grid">{cards}</div>
        </section>
    }
    .into_any()
}

pub struct PremieresFilterOpts<'a> {
    pub kind: KindFilter,
    pub premiere_filter: PremiereFilter,
    pub card_size: RwSignal<String>,
    pub query: &'a str,
}

pub fn render_premieres_view(
    app: AppState,
    anchor: CalDate,
    premieres: &PremieresGroups,
    opts: PremieresFilterOpts<'_>,
    on_action_busy: RwSignal<Option<String>>,
) -> AnyView {
    let PremieresFilterOpts {
        kind,
        premiere_filter,
        card_size,
        query,
    } = opts;
    let new_tv = if premiere_filter == PremiereFilter::Returning {
        Vec::new()
    } else {
        filter_premiere_bucket(&premieres.new_tv, kind, query)
    };
    let returning_tv = if premiere_filter == PremiereFilter::SeriesPremieres {
        Vec::new()
    } else {
        filter_premiere_bucket(&premieres.returning_tv, kind, query)
    };
    let movies = if premiere_filter != PremiereFilter::All {
        Vec::new()
    } else {
        filter_premiere_bucket(&premieres.movies, kind, query)
    };

    let mut sections: Vec<AnyView> = Vec::new();
    if !new_tv.is_empty() {
        sections.push(render_premiere_section(
            app,
            "New TV Series",
            new_tv,
            on_action_busy,
        ));
    }
    if !returning_tv.is_empty() {
        sections.push(render_premiere_section(
            app,
            "Returning Seasons",
            returning_tv,
            on_action_busy,
        ));
    }
    if !movies.is_empty() {
        sections.push(render_premiere_section(
            app,
            "Movie Releases",
            movies,
            on_action_busy,
        ));
    }

    let body = if sections.is_empty() {
        empty_state(
            "No premieres match",
            "Try another month, adjust filters, or sync Horizon sources.",
        )
    } else {
        el("stack", sections)
    };

    let size_ctl = segmented_cb(
        vec![("s", "S"), ("m", "M"), ("l", "L"), ("xl", "XL")],
        card_size,
        move |sz| {
            let norm = normalize_card_size(sz);
            card_size.set(norm.to_string());
            set_stored("monarr_premieres_card_size", norm, true);
        },
    );

    let month_heading = format!("{} {} Premieres", anchor.month_name(), anchor.year);
    view! {
        <div class="cal-premieres-wrap" data-card-size=move || card_size.get()>
            <div class="row">
                <div class="flex wrap" style="gap:8px;">
                    <div class="card-title">{month_heading}</div>
                    <span class="field-hint">"Horizon tracked premieres by category"</span>
                </div>
                <div class="flex" style="gap:6px;">
                    <span class="field-hint" style="font-weight:600;">"Card Size"</span>
                    {size_ctl}
                </div>
            </div>
            {body}
        </div>
    }
    .into_any()
}

fn render_curate_preview_banner(curate_preview: RwSignal<Option<Value>>) -> AnyView {
    let Some(report) = curate_preview.get() else {
        return empty();
    };
    let is_dry = report
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let backend = s_field(&report, &["backend"]);
    let processed = i_field(&report, &["processed"]);
    let applied = i_field(&report, &["applied"]);
    let deferred = i_field(&report, &["deferred"]);
    let rejected = i_field(&report, &["rejected"]);
    let mode_lbl = if is_dry { "Dry Run" } else { "Applied" };
    let header_line = if backend.is_empty() {
        format!("Curator {mode_lbl}: processed {processed}, applied {applied}, deferred {deferred}, rejected {rejected}")
    } else {
        format!("Curator {mode_lbl} ({backend}): processed {processed}, applied {applied}, deferred {deferred}, rejected {rejected}")
    };

    let item_rows: Vec<AnyView> = arr_field(&report, &["items"])
        .iter()
        .take(10)
        .map(|it| {
            let cid = s_field(it, &["conflict_id"]);
            let outcome = s_field(it, &["outcome"]);
            let err = s_field(it, &["error"]);
            let dec = it
                .get("decision")
                .and_then(|d| {
                    let kind = s_field(d, &["decision"]);
                    let reason = s_field(d, &["reasoning"]);
                    if reason.is_empty() {
                        (!kind.is_empty()).then(|| kind.to_string())
                    } else if kind.is_empty() {
                        Some(reason.to_string())
                    } else {
                        Some(format!("{kind} — {reason}"))
                    }
                })
                .unwrap_or_default();
            let detail = if !err.is_empty() {
                format!("error: {err}")
            } else {
                dec
            };
            view! {
                <div class="row" style="font-size:12px;gap:8px;">
                    <span class="mono">{cid.to_string()}</span>
                    <span class="badge info">{outcome.to_string()}</span>
                    {(!detail.is_empty()).then(|| view! { <span class="field-hint trunc">{detail}</span> })}
                </div>
            }
            .into_any()
        })
        .collect();

    view! {
        <div class="banner info" role="status">
            <div class="stack" style="flex:1;min-width:0;gap:6px;">
                <strong>{header_line}</strong>
                {(!item_rows.is_empty()).then(|| view! { <div class="stack" style="gap:4px;">{item_rows}</div> })}
                <RawJsonDetails value=report label="Inspect curate report JSON" />
            </div>
            {btn("btn xs", "Clear", move || curate_preview.set(None))}
        </div>
    }
    .into_any()
}

fn render_radar_card(
    app: AppState,
    it: Value,
    ev: CalendarEvent,
    raw_date: String,
    drawer_busy: RwSignal<Option<String>>,
) -> AnyView {
    let ico = media_icon_kind(&ev.kind);
    let poster = match &ev.poster_url {
        Some(url) => view! {
            <img class="radar-card-poster" src=url.clone() alt="" loading="lazy" />
        }
        .into_any(),
        None => view! {
            <div class="radar-card-poster empty">
                <Icon kind=ico size=20 />
            </div>
        }
        .into_any(),
    };

    let type_badge = if ev.kind.eq_ignore_ascii_case("movie") {
        span_t("badge info", "Movie".to_string())
    } else if ev.is_series_premiere() {
        span_t("badge premiere-new", "Series Premiere".to_string())
    } else if ev.is_season_premiere() {
        span_t("badge premiere-ret", "Season Premiere".to_string())
    } else {
        empty()
    };

    let state = s_field(&it, &["curation_state", "status"]).to_string();
    let status_chip = if ev.in_library {
        status_badge("ok", "In Library".to_string())
    } else if !state.is_empty() {
        status_badge("info", state)
    } else {
        empty()
    };

    let mut meta: Vec<AnyView> = Vec::new();
    if let Some(y) = ev.year {
        meta.push(span_t("badge mono", y.to_string()));
    }
    if let Some(code) = &ev.episode_code {
        meta.push(span_t("badge mono", code.clone()));
    }
    if !ev.genre.is_empty() {
        meta.push(span_t("badge", ev.genre.clone()));
    }
    if let Some(r) = ev.rating.filter(|&v| v > 0.0) {
        meta.push(span_t("badge mono", format!("★ {r:.1}")));
    }
    if !ev.network.is_empty() {
        meta.push(span_t("badge", ev.network.clone()));
    } else if ev.is_streaming {
        meta.push(span_t("badge info", "Streaming".to_string()));
    }
    if !raw_date.is_empty() {
        meta.push(span_t("badge mono", raw_date));
    }
    if ev.heat_score > 0 {
        meta.push(status_badge("violet", format!("Heat {}", ev.heat_score)));
    }

    let links: Vec<AnyView> = ev
        .external_links()
        .into_iter()
        .map(|(lbl, href)| {
            view! {
                <a class="radar-ext-link" href=href target="_blank" rel="noopener noreferrer">{lbl}</a>
            }
            .into_any()
        })
        .collect();
    let actions = render_event_actions(app, &ev, drawer_busy);

    view! {
        <article class="card radar-card">
            <div class="radar-card-main">
                {poster}
                <div class="radar-card-body">
                    <div class="radar-card-head">
                        <div class="flex wrap" style="gap:6px;min-width:0;">
                            <strong class="sensitive-text">{ev.display_title.clone()}</strong>
                            {type_badge}
                        </div>
                        {status_chip}
                    </div>
                    {(!meta.is_empty()).then(|| el("radar-card-meta", meta))}
                    {(!ev.overview.is_empty()).then(|| div_t("radar-card-overview sensitive-text", ev.overview.clone()))}
                    {(!links.is_empty()).then(|| el("radar-card-links", links))}
                    {(!actions.is_empty()).then(|| el("radar-card-actions", actions))}
                </div>
            </div>
            <RawJsonDetails value=it />
        </article>
    }
    .into_any()
}

pub fn render_radar_drawer(
    app: AppState,
    open: RwSignal<bool>,
    tab: RwSignal<String>,
    radar_filter: RwSignal<String>,
    conflicts: RwSignal<Vec<Value>>,
    recent: RwSignal<Vec<Value>>,
    curate_preview: RwSignal<Option<Value>>,
) -> AnyView {
    let drawer_busy = RwSignal::new(Option::<String>::None);

    let open_memo = Memo::new(move |_| open.get());
    (move || {
        if !open_memo.get() {
            return empty();
        }
        let today = super::model::local_today();

        let curate_dry_btn = btn_dyn(
            || "btn sm",
            move || drawer_busy.get().is_some(),
            move || {
                if drawer_busy.get().as_deref() == Some("curate:dry") {
                    "Running Dry...".to_string()
                } else {
                    "Curate Dry".to_string()
                }
            },
            move || {
                drawer_busy.set(Some("curate:dry".to_string()));
                spawn_local(async move {
                    let res = api_post("/api/v1/horizon/curate", json!({ "dry_run": true })).await;
                    drawer_busy.set(None);
                    match res {
                        Ok(val) => {
                            curate_preview.set(Some(val));
                            app.toast("ok", "Curate dry-run complete");
                        }
                        Err(e) => app.toast("danger", e.to_string()),
                    }
                });
            },
        );

        let curate_apply_btn = btn_dyn(
            || "btn sm primary",
            move || drawer_busy.get().is_some(),
            move || {
                if drawer_busy.get().as_deref() == Some("curate:apply") {
                    "Applying...".to_string()
                } else {
                    "Curate Apply".to_string()
                }
            },
            move || {
                drawer_busy.set(Some("curate:apply".to_string()));
                spawn_local(async move {
                    let res = api_post("/api/v1/horizon/curate", json!({ "dry_run": false })).await;
                    drawer_busy.set(None);
                    match res {
                        Ok(val) => {
                            curate_preview.set(Some(val));
                            app.toast("ok", "Curate applied");
                            app.trigger_refresh();
                        }
                        Err(e) => app.toast("danger", e.to_string()),
                    }
                });
            },
        );

        let close_btn = btn("btn sm", "Close", move || open.set(false));

        let recent_tab_btn = btn_dyn(
            move || {
                if tab.get() != "conflicts" {
                    "subnav-tab active"
                } else {
                    "subnav-tab"
                }
            },
            || false,
            move || format!("Recent Additions ({})", recent.with(Vec::len)),
            move || tab.set("recent".to_string()),
        );
        let conflicts_tab_btn = btn_dyn(
            move || {
                if tab.get() == "conflicts" {
                    "subnav-tab active"
                } else {
                    "subnav-tab"
                }
            },
            || false,
            move || format!("Conflicts ({})", conflicts.with(Vec::len)),
            move || tab.set("conflicts".to_string()),
        );

        let body_content = move || {
            let preview_banner = render_curate_preview_banner(curate_preview);
            if tab.get() == "conflicts" {
                let list = conflicts.get();
                if list.is_empty() {
                    return view! {
                        <div class="stack">
                            {preview_banner}
                            {empty_state("No open conflicts", "Horizon reconciliation has no pending conflicts.")}
                        </div>
                    }
                    .into_any();
                }
                let cards: Vec<AnyView> = list
                    .into_iter()
                    .map(|it| {
                        let cid = s_field(&it, &["id"]).to_string();
                        let summary = s_field(&it, &["summary", "title", "reason"]).to_string();
                        let kind = s_field(&it, &["conflict_kind", "kind"]).to_string();
                        let status = s_field(&it, &["status"]).to_string();
                        let obs_count = arr_field(&it, &["observation_ids"]).len();
                        let cand_count = arr_field(&it, &["candidate_title_ids"]).len();
                        let busy_key = format!("dismiss:{cid}");
                        let busy_cmp = busy_key.clone();
                        let cid_act = cid.clone();

                        let dismiss_btn = (!cid.is_empty()).then(|| {
                            btn_dyn(
                                || "btn sm",
                                move || drawer_busy.get().as_deref() == Some(&busy_cmp),
                                || "Dismiss".to_string(),
                                move || {
                                    let id_remove = cid_act.clone();
                                    let ep = format!(
                                        "/api/v1/horizon/conflicts/{}/resolve",
                                        url_encode(&cid_act)
                                    );
                                    drawer_busy.set(Some(busy_key.clone()));
                                    spawn_local(async move {
                                        let res =
                                            api_post(&ep, json!({ "decision": "dismiss" })).await;
                                        drawer_busy.set(None);
                                        match res {
                                            Ok(_) => {
                                                conflicts.update(|rows| {
                                                    rows.retain(|r| s_field(r, &["id"]) != id_remove)
                                                });
                                                app.toast("ok", "Conflict dismissed");
                                                app.trigger_refresh();
                                            }
                                            Err(e) => app.toast("danger", e.to_string()),
                                        }
                                    });
                                },
                            )
                        });

                        view! {
                            <div class="card">
                                <div class="row">
                                    <strong class="sensitive-text">
                                        {if summary.is_empty() { "Horizon Conflict".to_string() } else { summary }}
                                    </strong>
                                    <div class="flex wrap" style="gap:6px;">
                                        {(!kind.is_empty()).then(|| status_badge("warn", kind))}
                                        {(!status.is_empty()).then(|| status_badge("info", status))}
                                    </div>
                                </div>
                                <div class="row">
                                    <span class="field-hint">
                                        {format!("{obs_count} observation(s) · {cand_count} candidate title(s)")}
                                    </span>
                                    {dismiss_btn}
                                </div>
                                <RawJsonDetails value=it />
                            </div>
                        }
                        .into_any()
                    })
                    .collect();
                view! {
                    <div class="stack">
                        {preview_banner}
                        {cards}
                    </div>
                }
                .into_any()
            } else {
                let rf = radar_filter.get();
                let filter_bar = segmented_cb(
                    vec![
                        ("all", "All"),
                        ("series_premiere", "Series Premieres"),
                        ("season_premiere", "Season Premieres"),
                        ("movie", "Movies"),
                    ],
                    radar_filter,
                    move |v| radar_filter.set(v.to_string()),
                );
                let cards: Vec<AnyView> = recent
                    .get()
                    .into_iter()
                    .filter_map(|it| {
                        let ev = parse_calendar_event(&it, today, !b_field(&it, &["in_library"]));
                        let keep = match rf.as_str() {
                            "series_premiere" => ev.is_series_premiere(),
                            "season_premiere" => ev.is_season_premiere(),
                            "movie" => ev.kind.eq_ignore_ascii_case("movie"),
                            _ => true,
                        };
                        if !keep {
                            return None;
                        }
                        let raw_date = schedule_date_str(&it);
                        Some(render_radar_card(app, it, ev, raw_date, drawer_busy))
                    })
                    .collect();
                let body = if cards.is_empty() {
                    empty_state(
                        "Nothing matching filter",
                        "Try another filter or sync Horizon sources to discover upcoming titles.",
                    )
                } else {
                    el("stack", cards)
                };
                view! {
                    <div class="stack">
                        {preview_banner}
                        <div class="row">{filter_bar}</div>
                        {body}
                    </div>
                }
                .into_any()
            }
        };

        view! {
            <div class="drawer-backdrop" on:click=move |_| open.set(false)>
                <aside
                    class="drawer-panel wide"
                    role="dialog"
                    aria-modal="true"
                    aria-label="Horizon Radar Ops"
                    on:click=move |ev| ev.stop_propagation()
                >
                    <div class="drawer-head">
                        <div>
                            <h3>"Horizon Radar Ops"</h3>
                            <div class="card-sub">"Recent discoveries, source conflicts & curation"</div>
                        </div>
                        <div class="flex wrap" style="gap:6px;">
                            {curate_dry_btn}
                            {curate_apply_btn}
                            {close_btn}
                        </div>
                    </div>
                    <div class="subnav-bar" style="padding:8px 20px;">
                        <div class="subnav-tabs">
                            {recent_tab_btn}
                            {conflicts_tab_btn}
                        </div>
                    </div>
                    <div class="drawer-body">{body_content}</div>
                </aside>
            </div>
        }
        .into_any()
    })
    .into_any()
}
