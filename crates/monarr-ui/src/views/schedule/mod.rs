pub mod kit;
pub mod model;
mod views;

use self::kit::{
    btn_dyn, checkbox_row, chip_bar_static, empty, empty_state, input_sig, segmented_cb,
};
use self::model::{
    build_ics_feed, current_local_hm, filter_events, local_today, month_grid_days,
    parse_calendar_event, parse_premieres_response, week_days, CalDate, CalViewMode, CalendarEvent,
    EventStatus, FetchState, HorizonOverlay, KindFilter, PremieresGroups, StatusFilter, WeekStart,
};
use self::views::{
    render_agenda_view, render_day_inspector, render_month_grid, render_premieres_view,
    render_radar_drawer, render_week_board,
};
use crate::api::{
    api_get, api_post, arr_field, download_text_file, get_stored, set_stored, window,
};
use crate::components::icons::{Icon, IconKind};
use crate::state::AppState;
use leptos::prelude::*;
use serde_json::{json, Value};
use std::sync::Arc;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

fn element_is_editable(el: &web_sys::Element) -> bool {
    let tag = el.tag_name().to_ascii_uppercase();
    if tag == "INPUT" {
        let input_type = el
            .get_attribute("type")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        return !matches!(
            input_type.as_str(),
            "checkbox"
                | "radio"
                | "button"
                | "submit"
                | "reset"
                | "file"
                | "range"
                | "color"
                | "hidden"
        );
    }
    if matches!(tag.as_str(), "TEXTAREA" | "SELECT") {
        return true;
    }
    el.closest("[contenteditable]:not([contenteditable=\"false\"])")
        .ok()
        .flatten()
        .is_some()
}

fn format_date_range_title(start: CalDate, end: CalDate) -> String {
    if start.year == end.year {
        format!(
            "{} {} – {} {}, {}",
            start.month_short(),
            start.day,
            end.month_short(),
            end.day,
            end.year
        )
    } else {
        format!(
            "{} {}, {} – {} {}, {}",
            start.month_short(),
            start.day,
            start.year,
            end.month_short(),
            end.day,
            end.year
        )
    }
}

fn any_global_overlay_open(app: AppState, radar_drawer_open: RwSignal<bool>) -> bool {
    app.cmd_open.get_untracked()
        || app.shortcuts_open.get_untracked()
        || app.modules_popover_open.get_untracked()
        || app.speed_popover_open.get_untracked()
        || app.detail_target.get_untracked().is_some()
        || app.isearch_target.get_untracked().is_some()
        || app.danger_confirm.get_untracked().is_some()
        || app.delete_target.get_untracked().is_some()
        || app.transfer_remove_target.get_untracked().is_some()
        || app.transfer_add_open.get_untracked()
        || app.transfer_dials_open.get_untracked()
        || app.help_ctx.get_untracked().is_some()
        || app.pr_merge_target.get_untracked().is_some()
        || app.mobile_rail_open.get_untracked()
        || radar_drawer_open.get_untracked()
}

#[component]
pub fn ScheduleView() -> impl IntoView {
    let app = expect_context::<AppState>();
    let initial_today = local_today();
    let initial_ws = WeekStart::from_str(&get_stored("monarr_cal_week_start").unwrap_or_default());

    let anchor = RwSignal::new(initial_today);
    let selected_day = RwSignal::new(initial_today);
    let week_start = RwSignal::new(initial_ws);

    let view_mode = RwSignal::new("month".to_string());
    let kind_filter = RwSignal::new("all".to_string());
    let status_filter = RwSignal::new("All".to_string());
    let include_unmonitored = RwSignal::new(false);
    let horizon_mode = RwSignal::new("premieres".to_string());
    let search = RwSignal::new(String::new());

    let events = RwSignal::new(Vec::<CalendarEvent>::new());
    let premieres = RwSignal::new(PremieresGroups::default());
    let fetch_state = RwSignal::new(FetchState::Loading);
    let has_loaded_once = RwSignal::new(false);
    let fetch_gen = RwSignal::new(0u64);
    let retry_tick = RwSignal::new(0u64);

    let conflict_count = RwSignal::new(0i64);
    let horizon_conflicts = RwSignal::new(Vec::<Value>::new());
    let horizon_recent = RwSignal::new(Vec::<Value>::new());
    let curate_preview = RwSignal::new(Option::<Value>::None);
    let radar_drawer_open = RwSignal::new(false);
    let radar_tab = RwSignal::new("recent".to_string());
    let drawer_gen = RwSignal::new(0u64);

    let sync_busy = RwSignal::new(false);
    let action_busy = RwSignal::new(Option::<String>::None);

    // Close Radar Ops drawer when global Escape fires.
    let initial_esc = app.escape_tick.get_untracked();
    Effect::new(move |_| {
        let tick = app.escape_tick.get();
        if tick != initial_esc {
            radar_drawer_open.set(false);
        }
    });

    // Single-source-of-truth async fetch Effect for Calendar & Premieres.
    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let _retry = retry_tick.get();
        let cur_anchor = anchor.get();
        let ws = week_start.get();
        let mode = CalViewMode::from_str(&view_mode.get());
        let unmon = include_unmonitored.get();
        let h_mode = HorizonOverlay::from_str(&horizon_mode.get());
        let horizon_on = app.module_active("horizon");

        let gen = fetch_gen.get_untracked().wrapping_add(1);
        fetch_gen.set(gen);
        fetch_state.set(FetchState::Loading);
        let today = local_today();

        if mode == CalViewMode::Premieres {
            if !horizon_on {
                premieres.set(PremieresGroups::default());
                has_loaded_once.set(true);
                fetch_state.set(FetchState::Loaded {
                    synced_hm: current_local_hm(),
                });
                return;
            }
            let ep = format!(
                "/api/v1/horizon/premieres?month={:04}-{:02}",
                cur_anchor.year, cur_anchor.month
            );
            spawn_local(async move {
                let res = api_get(&ep).await;
                if fetch_gen.get_untracked() != gen {
                    return;
                }
                match res {
                    Ok(v) => {
                        premieres.set(parse_premieres_response(&v, today));
                        has_loaded_once.set(true);
                        fetch_state.set(FetchState::Loaded {
                            synced_hm: current_local_hm(),
                        });
                    }
                    Err(e) => {
                        fetch_state.set(FetchState::Error(e.to_string()));
                    }
                }
            });
            return;
        }

        let (start, end) = match mode {
            CalViewMode::Month => {
                let grid = month_grid_days(cur_anchor.year, cur_anchor.month, ws);
                let s = grid.first().copied().unwrap_or(cur_anchor);
                let e = grid.last().copied().unwrap_or(cur_anchor);
                (s, e)
            }
            CalViewMode::Week => {
                let wd = week_days(cur_anchor, ws);
                (wd[0], wd[6])
            }
            CalViewMode::Agenda | CalViewMode::Premieres => {
                (cur_anchor.add_days(-7), cur_anchor.add_days(45))
            }
        };

        let ep = format!(
            "/api/v1/calendar?start={}&end={}&include_unmonitored={}&horizon_overlay={}",
            start.format_iso(),
            end.format_iso(),
            unmon,
            h_mode.as_str()
        );
        spawn_local(async move {
            let res = api_get(&ep).await;
            if fetch_gen.get_untracked() != gen {
                return;
            }
            match res {
                Ok(v) => {
                    if let Some(oc) = v
                        .get("horizon_stats")
                        .and_then(|st| st.get("open_conflicts"))
                        .and_then(|x| x.as_i64().or_else(|| x.as_u64().map(|u| u as i64)))
                    {
                        conflict_count.set(oc);
                    }
                    let parsed: Vec<CalendarEvent> = arr_field(&v, &["items", "events"])
                        .iter()
                        .map(|item| parse_calendar_event(item, today, false))
                        .collect();
                    events.set(parsed);
                    has_loaded_once.set(true);
                    fetch_state.set(FetchState::Loaded {
                        synced_hm: current_local_hm(),
                    });
                }
                Err(e) => {
                    fetch_state.set(FetchState::Error(e.to_string()));
                }
            }
        });
    });

    // Fetch Radar Ops drawer data only when drawer is open and Horizon is active.
    Effect::new(move |_| {
        let open = radar_drawer_open.get();
        let _tick = app.refresh_tick.get();
        let _retry = retry_tick.get();
        let horizon_on = app.module_active("horizon");
        if !open || !horizon_on {
            return;
        }
        let gen = drawer_gen.get_untracked().wrapping_add(1);
        drawer_gen.set(gen);

        spawn_local(async move {
            let res = api_get("/api/v1/horizon/conflicts?status=open&limit=50").await;
            if drawer_gen.get_untracked() != gen {
                return;
            }
            match res {
                Ok(v) => {
                    let rows = arr_field(&v, &["conflicts", "items"]).to_vec();
                    conflict_count.set(rows.len() as i64);
                    horizon_conflicts.set(rows);
                }
                Err(e) => app.toast("danger", e.to_string()),
            }
        });

        spawn_local(async move {
            let res = api_get("/api/v1/horizon/recent?limit=48").await;
            if drawer_gen.get_untracked() != gen {
                return;
            }
            match res {
                Ok(v) => {
                    horizon_recent.set(arr_field(&v, &["items", "recent"]).to_vec());
                }
                Err(e) => app.toast("danger", e.to_string()),
            }
        });
    });

    let shift_period = move |delta: i32| {
        let mode = CalViewMode::from_str(&view_mode.get_untracked());
        let cur = anchor.get_untracked();
        let today = local_today();
        let next = match mode {
            CalViewMode::Month | CalViewMode::Premieres => {
                let first = CalDate::new(cur.year, cur.month, 1).unwrap_or(cur);
                let target_month = first.add_months(delta);
                if target_month.year == today.year && target_month.month == today.month {
                    today
                } else {
                    target_month
                }
            }
            CalViewMode::Week => cur.add_days(i64::from(delta) * 7),
            CalViewMode::Agenda => cur.add_days(i64::from(delta) * 30),
        };
        anchor.set(next);
        selected_day.set(next);
    };

    let go_today = move || {
        let t = local_today();
        anchor.set(t);
        selected_day.set(t);
    };

    let switch_mode = move |next_str: &str| {
        let next_mode = CalViewMode::from_str(next_str);
        let prev_mode = CalViewMode::from_str(&view_mode.get_untracked());
        if next_mode == CalViewMode::Week && prev_mode == CalViewMode::Month {
            let sel = selected_day.get_untracked();
            let cur = anchor.get_untracked();
            if sel.year == cur.year && sel.month == cur.month {
                anchor.set(sel);
            }
        }
        view_mode.set(next_mode.as_str().to_string());
    };

    // Window keydown listener with strict modal/input guards and on_cleanup removal.
    {
        let on_key =
            Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new(move |ev: web_sys::KeyboardEvent| {
                if ev.meta_key() || ev.ctrl_key() || ev.alt_key() {
                    return;
                }
                if any_global_overlay_open(app, radar_drawer_open) {
                    return;
                }
                if let Some(target) = ev
                    .target()
                    .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
                {
                    if element_is_editable(&target) {
                        return;
                    }
                }
                if let Some(doc) = window().document() {
                    if let Some(active) = doc.active_element() {
                        if element_is_editable(&active) {
                            return;
                        }
                    }
                }

                match ev.key().as_str() {
                    "ArrowLeft" | "[" => {
                        ev.prevent_default();
                        shift_period(-1);
                    }
                    "ArrowRight" | "]" => {
                        ev.prevent_default();
                        shift_period(1);
                    }
                    "t" | "T" if !ev.shift_key() => {
                        ev.prevent_default();
                        go_today();
                    }
                    "1" => {
                        ev.prevent_default();
                        switch_mode("month");
                    }
                    "2" => {
                        ev.prevent_default();
                        switch_mode("week");
                    }
                    "3" => {
                        ev.prevent_default();
                        switch_mode("agenda");
                    }
                    "4" => {
                        ev.prevent_default();
                        switch_mode("premieres");
                    }
                    _ => {}
                }
            });

        let key_stored = StoredValue::new_local(on_key);
        let _ = key_stored.with_value(|c| {
            window().add_event_listener_with_callback("keydown", c.as_ref().unchecked_ref())
        });
        on_cleanup(move || {
            let _ = key_stored.with_value(|c| {
                window().remove_event_listener_with_callback("keydown", c.as_ref().unchecked_ref())
            });
            key_stored.dispose();
        });
    }

    let filtered_events = Memo::new(move |_| {
        let list = events.get();
        let kf = KindFilter::from_str(&kind_filter.get());
        let sf = StatusFilter::from_str(&status_filter.get());
        let q = search.get();
        filter_events(&list, kf, sf, &q)
    });

    let export_ics = move || {
        let mode = CalViewMode::from_str(&view_mode.get_untracked());
        let list = if mode == CalViewMode::Premieres {
            let pg = premieres.get_untracked();
            let kf = KindFilter::from_str(&kind_filter.get_untracked());
            let q = search.get_untracked();
            let mut combined = Vec::new();
            combined.extend(pg.new_tv);
            combined.extend(pg.returning_tv);
            combined.extend(pg.movies);
            filter_events(&combined, kf, StatusFilter::All, &q)
        } else {
            filtered_events.get_untracked()
        };
        let ics = build_ics_feed(&list);
        download_text_file("monarr-schedule.ics", "text/calendar;charset=utf-8", &ics);
        app.toast("ok", "Exported monarr-schedule.ics");
    };

    let on_select_day: Arc<dyn Fn(CalDate) + Send + Sync> = Arc::new(move |d: CalDate| {
        selected_day.set(d);
    });

    let on_jump_day: Arc<dyn Fn(CalDate) + Send + Sync> = Arc::new(move |d: CalDate| {
        anchor.set(d);
        selected_day.set(d);
    });

    let on_open_detail: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |cid: String| {
        app.detail_target.set(Some(crate::state::DetailTarget {
            item_id: cid,
            initial_tab: "overview".to_string(),
        }));
    });

    let period_title = move || {
        let cur = anchor.get();
        let ws = week_start.get();
        match CalViewMode::from_str(&view_mode.get()) {
            CalViewMode::Month | CalViewMode::Premieres => {
                format!("{} {}", cur.month_name(), cur.year)
            }
            CalViewMode::Week => {
                let wd = week_days(cur, ws);
                format_date_range_title(wd[0], wd[6])
            }
            CalViewMode::Agenda => format_date_range_title(cur.add_days(-7), cur.add_days(45)),
        }
    };

    let legend_items: Vec<AnyView> = [
        EventStatus::Missing,
        EventStatus::AiringToday,
        EventStatus::Scheduled,
        EventStatus::Downloaded,
        EventStatus::Radar,
        EventStatus::Unmonitored,
    ]
    .into_iter()
    .map(|st| {
        let swatch_cls = format!("cal-legend-swatch {}", st.css_modifier());
        view! {
            <span class="cal-legend-item">
                <span class=swatch_cls aria-hidden="true"></span>
                <span class="cal-legend-sym" aria-hidden="true">{st.symbol()}</span>
                <span>{st.label()}</span>
            </span>
        }
        .into_any()
    })
    .collect();

    let toolbar = view! {
        <header class="cal-toolbar" aria-label="Schedule controls">
            <div class="row">
                <div class="cal-nav-group">
                    <button
                        type="button"
                        class="cal-nav-btn"
                        aria-label="Previous period"
                        title="Previous period (ArrowLeft / [)"
                        on:click=move |_| shift_period(-1)
                    >
                        "‹"
                    </button>
                    <button
                        type="button"
                        class=move || {
                            let t = local_today();
                            let a = anchor.get();
                            let s = selected_day.get();
                            if s == t && a.year == t.year && a.month == t.month {
                                "cal-today-btn active"
                            } else {
                                "cal-today-btn"
                            }
                        }
                        title="Jump to today (t)"
                        on:click=move |_| go_today()
                    >
                        "Today"
                    </button>
                    <button
                        type="button"
                        class="cal-nav-btn"
                        aria-label="Next period"
                        title="Next period (ArrowRight / ])"
                        on:click=move |_| shift_period(1)
                    >
                        "›"
                    </button>
                    <h2 class="cal-period-title">{period_title}</h2>
                    <button
                        type="button"
                        class=move || {
                            if week_start.get() == WeekStart::Monday {
                                "cal-weekstart-toggle active"
                            } else {
                                "cal-weekstart-toggle"
                            }
                        }
                        aria-label="Toggle week start day"
                        title="Toggle week start day (Sun / Mon)"
                        on:click=move |_| {
                            let next = week_start.get_untracked().toggle();
                            week_start.set(next);
                            set_stored("monarr_cal_week_start", next.as_str(), true);
                        }
                    >
                        {move || if week_start.get() == WeekStart::Monday { "Week: Mon" } else { "Week: Sun" }}
                    </button>
                    {move || match fetch_state.get() {
                        FetchState::Loading => view! {
                            <span class="cal-fetch-pill loading" role="status">"Loading..."</span>
                        }.into_any(),
                        FetchState::Loaded { synced_hm } => view! {
                            <span class="cal-fetch-pill">{format!("Synced {synced_hm}")}</span>
                        }.into_any(),
                        FetchState::Error(_) => view! {
                            <span class="cal-fetch-pill error">"Sync error"</span>
                        }.into_any(),
                    }}
                </div>
                {segmented_cb(
                    vec![
                        ("month", "Month"),
                        ("week", "Week"),
                        ("agenda", "Agenda"),
                        ("premieres", "Premieres"),
                    ],
                    view_mode,
                    switch_mode,
                )}
            </div>

            <div class="cal-filter-strip">
                {segmented_cb(
                    vec![("all", "All"), ("tv", "TV"), ("movie", "Movies")],
                    kind_filter,
                    move |s| kind_filter.set(s.to_string()),
                )}
                {chip_bar_static(
                    &["All", "Missing", "Upcoming", "Downloaded", "Radar"],
                    status_filter,
                )}
                {checkbox_row("check-row", "Unmonitored", include_unmonitored)}
                <div class="flex" style="gap:6px;">
                    <span class="field-hint" style="font-weight:600;">"Horizon"</span>
                    {segmented_cb(
                        vec![("off", "Off"), ("premieres", "Premieres"), ("all", "All")],
                        horizon_mode,
                        move |s| horizon_mode.set(s.to_string()),
                    )}
                </div>
                {input_sig(
                    "search",
                    "input-sm cal-search",
                    "",
                    "Filter title, episode, network...",
                    search,
                )}
                <div class="cal-filter-actions">
                    {btn_dyn(
                        || "btn sm primary",
                        move || !app.module_active("horizon") || sync_busy.get(),
                        move || {
                            if sync_busy.get() {
                                "Syncing...".to_string()
                            } else if app.module_active("horizon") {
                                "Sync Horizon".to_string()
                            } else {
                                "Horizon Disabled".to_string()
                            }
                        },
                        move || {
                            sync_busy.set(true);
                            spawn_local(async move {
                                let res = api_post("/api/v1/horizon/sync", json!({})).await;
                                sync_busy.set(false);
                                match res {
                                    Ok(_) => {
                                        app.toast("ok", "Horizon sources synced");
                                        app.trigger_refresh();
                                    }
                                    Err(e) => app.toast("danger", e.to_string()),
                                }
                            });
                        },
                    )}
                    {btn_dyn(
                        || "btn sm",
                        move || !app.module_active("horizon"),
                        move || format!("Radar Ops ({})", conflict_count.get()),
                        move || radar_drawer_open.set(true),
                    )}
                    <button type="button" class="btn sm" on:click=move |_| export_ics()>
                        "Export .ics"
                    </button>
                </div>
            </div>

            <div class="cal-legend-bar" aria-label="Release status legend">
                {legend_items}
            </div>
        </header>
    };

    let error_banner = move || match fetch_state.get() {
        FetchState::Error(msg) => view! {
            <div class="banner danger" role="alert">
                <span class="flex" style="gap:8px;">
                    <Icon kind=IconKind::Alert size=16 />
                    <span>{format!("Failed to load schedule: {msg}")}</span>
                </span>
                <button
                    type="button"
                    class="btn sm"
                    on:click=move |_| retry_tick.update(|n| *n += 1)
                >
                    "Retry"
                </button>
            </div>
        }
        .into_any(),
        _ => empty(),
    };

    let main_body = move || {
        let f_state = fetch_state.get();
        let loaded = has_loaded_once.get();
        if matches!(f_state, FetchState::Error(_)) && !loaded {
            return empty();
        }

        let mode = CalViewMode::from_str(&view_mode.get());
        let today = local_today();
        let cur_anchor = anchor.get();
        let sel = selected_day.get();
        let ws = week_start.get();
        let compact = app.density.get() == "compact";

        match mode {
            CalViewMode::Month => {
                let list = filtered_events.get();
                let next_day = list
                    .iter()
                    .filter_map(|e| e.date)
                    .filter(|d| *d >= today && *d != sel)
                    .min()
                    .or_else(|| {
                        list.iter()
                            .filter_map(|e| e.date)
                            .filter(|d| *d != sel)
                            .min()
                    });
                let grid = render_month_grid(
                    cur_anchor,
                    today,
                    sel,
                    ws,
                    compact,
                    &list,
                    on_select_day.clone(),
                );
                let insp = render_day_inspector(
                    app,
                    sel,
                    today,
                    &list,
                    next_day,
                    on_jump_day.clone(),
                    action_busy,
                );
                view! {
                    <div class="cal-layout">
                        <div class="cal-main-panel">{grid}</div>
                        {insp}
                    </div>
                }
                .into_any()
            }
            CalViewMode::Week => {
                let list = filtered_events.get();
                let next_day = list
                    .iter()
                    .filter_map(|e| e.date)
                    .filter(|d| *d >= today && *d != sel)
                    .min()
                    .or_else(|| {
                        list.iter()
                            .filter_map(|e| e.date)
                            .filter(|d| *d != sel)
                            .min()
                    });
                let board = render_week_board(
                    cur_anchor,
                    today,
                    sel,
                    ws,
                    &list,
                    on_select_day.clone(),
                    on_open_detail.clone(),
                );
                let insp = render_day_inspector(
                    app,
                    sel,
                    today,
                    &list,
                    next_day,
                    on_jump_day.clone(),
                    action_busy,
                );
                view! {
                    <div class="cal-layout">
                        <div class="cal-main-panel">{board}</div>
                        {insp}
                    </div>
                }
                .into_any()
            }
            CalViewMode::Agenda => {
                if matches!(f_state, FetchState::Loading) && !loaded {
                    return view! {
                        <div class="card stack">
                            <div class="skeleton" style="width:40%;"></div>
                            <div class="skeleton" style="width:100%;height:42px;"></div>
                            <div class="skeleton" style="width:100%;height:42px;"></div>
                        </div>
                    }
                    .into_any();
                }
                let list = filtered_events.get();
                render_agenda_view(app, today, &list, action_busy)
            }
            CalViewMode::Premieres => {
                if !app.module_active("horizon") {
                    return empty_state(
                        "Horizon Radar module is disabled",
                        "Enable [modules] horizon in Settings → Setup & Modules to track upcoming premieres.",
                    );
                }
                if matches!(f_state, FetchState::Loading) && !loaded {
                    return view! {
                        <div class="card stack">
                            <div class="skeleton" style="width:35%;"></div>
                            <div class="skeleton" style="width:100%;height:72px;"></div>
                            <div class="skeleton" style="width:100%;height:72px;"></div>
                        </div>
                    }
                    .into_any();
                }
                let pg = premieres.get();
                let kf = KindFilter::from_str(&kind_filter.get());
                let q = search.get();
                render_premieres_view(app, cur_anchor, &pg, kf, &q, action_busy)
            }
        }
    };

    let radar_drawer = render_radar_drawer(
        app,
        radar_drawer_open,
        radar_tab,
        horizon_conflicts,
        horizon_recent,
        curate_preview,
    );

    view! {
        <div class="page-wrap">
            {toolbar}
            {error_banner}
            {main_body}
            {radar_drawer}
        </div>
    }
}
