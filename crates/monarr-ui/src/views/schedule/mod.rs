pub mod kit;
pub mod model;
mod views;
mod week;
pub use week::week_shelf;

use self::model::{
    build_ics_feed, current_local_hm, decode_muted_sources, encode_muted_sources,
    filter_calendar_events, local_today, month_grid_days, muted_keys, normalize_card_size,
    parse_calendar_event, parse_premieres_response, week_days, CalDate, CalViewMode, CalendarEvent,
    EventStatus, FetchState, HorizonOverlay, KindFilter, LanguageFilter, PremiereCategory,
    PremiereFilter, PremiereSort, PremieresGroups, StatusFilter, WeekStart,
};
use self::views::{
    premiere_bucket_all, render_agenda_view, render_day_inspector, render_month_grid,
    render_premieres_view, render_radar_drawer, render_week_board, visible_premieres,
    PremieresViewState,
};
use crate::api::{
    api_get, api_post, arr_field, download_text_file, get_stored, set_stored, window,
};
use crate::components::dom::{
    btn_dyn, checkbox_row, chip_bar_static, el, empty, empty_state_actions, input_aria,
    segmented_cb, span_t, IconKind,
};
use crate::json_lite::{json, Value};
use crate::state::AppState;
use leptos::prelude::*;
use std::collections::BTreeSet;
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
        crate::api::sbuf!(
            start.month_short(),
            " ",
            start.day,
            " – ",
            end.month_short(),
            " ",
            end.day,
            ", ",
            end.year
        )
    } else {
        crate::api::sbuf!(
            start.month_short(),
            " ",
            start.day,
            ", ",
            start.year,
            " – ",
            end.month_short(),
            " ",
            end.day,
            ", ",
            end.year
        )
    }
}

/// The widget and full calendar use the same local boundaries and navigation.
#[derive(Clone, Copy)]
struct CalendarPeriod {
    mode: CalViewMode,
    anchor: CalDate,
    week_start: WeekStart,
}

impl CalendarPeriod {
    fn dates(self) -> (CalDate, CalDate) {
        let cur = self.anchor;
        match self.mode {
            CalViewMode::Month | CalViewMode::Premieres => {
                let grid = month_grid_days(cur.year, cur.month, self.week_start);
                (grid[0], grid[grid.len() - 1])
            }
            CalViewMode::Week => {
                let week = week_days(cur, self.week_start);
                (week[0], week[6])
            }
            CalViewMode::Agenda => (cur.add_days(-7), cur.add_days(45)),
        }
    }

    fn title(self) -> String {
        match self.mode {
            CalViewMode::Month | CalViewMode::Premieres => {
                crate::api::sbuf!(self.anchor.month_name(), " ", self.anchor.year)
            }
            CalViewMode::Week | CalViewMode::Agenda => {
                let (start, end) = self.dates();
                format_date_range_title(start, end)
            }
        }
    }

    fn shifted(self, delta: i32, today: CalDate) -> CalDate {
        let cur = self.anchor;
        match self.mode {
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
        }
    }

    fn endpoint(self, unmonitored: bool, overlay: HorizonOverlay) -> String {
        if self.mode == CalViewMode::Premieres {
            return crate::api::sbuf!(
                "/api/v1/horizon/premieres?month=",
                crate::api::PadVal(&(self.anchor.year), 4),
                "-",
                crate::api::PadVal(&(self.anchor.month), 2)
            );
        }
        // Pad the UTC request, then clip events to the visible local days.
        let (start, end) = self.dates();
        crate::api::sbuf!(
            "/api/v1/calendar?start=",
            start.add_days(-1).format_iso(),
            "&end=",
            end.add_days(1).format_iso(),
            "&include_unmonitored=",
            unmonitored,
            "&horizon_overlay=",
            overlay.as_str()
        )
    }

    fn events(self, response: &Value, today: CalDate) -> Vec<CalendarEvent> {
        let (start, end) = self.dates();
        arr_field(response, &["items", "events"])
            .iter()
            // The API retains both library IDs for compatibility clients.
            .filter(|item| {
                item.get("calendar_alias_of")
                    .and_then(Value::as_str)
                    .is_none()
            })
            .map(|item| parse_calendar_event(item, today, false))
            .filter(|e| e.date.is_none_or(|d| (start..=end).contains(&d)))
            .collect()
    }
}

fn any_global_overlay_open(
    app: AppState,
    radar_drawer_open: RwSignal<bool>,
    sources_pop_open: RwSignal<bool>,
) -> bool {
    app.cmd_open.get_untracked()
        || app.shortcuts_open.get_untracked()
        || app.modules_popover_open.get_untracked()
        || app.speed_popover_open.get_untracked()
        || app.display_popover_open.get_untracked()
        || app.detail_target.get_untracked().is_some()
        || app.isearch_target.get_untracked().is_some()
        || app.find_add_open.get_untracked().is_some()
        || app.danger_confirm.get_untracked().is_some()
        || (!app.incognito.get_untracked()
            && (app.delete_target.get_untracked().is_some()
                || app.transfer_remove_target.get_untracked().is_some()))
        || app.transfer_add_open.get_untracked()
        || app.torrent_create_open.get_untracked()
        || app.qbit_drawer_open.get_untracked()
        || app.qbit_cats_open.get_untracked()
        || app.help_ctx.get_untracked().is_some()
        || app.incident_target.get_untracked().is_some()
        || app.more_open.get_untracked()
        || radar_drawer_open.get_untracked()
        || sources_pop_open.get_untracked()
}

fn legend_filter_item(
    st: EventStatus,
    filter_val: &'static str,
    text: &'static str,
    status_filter: RwSignal<String>,
    include_unmonitored: RwSignal<bool>,
) -> AnyView {
    let cls = move || {
        if status_filter.get() == filter_val {
            "cal-legend-item clickable active"
        } else {
            "cal-legend-item clickable"
        }
    };
    let swatch_cls = crate::api::fmt_pre("cal-legend-swatch ", &(st.css_modifier()));
    view! {
        <button
            type="button"
            class=cls
            aria-pressed=move || if status_filter.get() == filter_val { "true" } else { "false" }
            on:click=move |_| {
                if status_filter.get_untracked() == filter_val {
                    status_filter.set("All".to_string());
                } else {
                    if filter_val == "Unmonitored" {
                        include_unmonitored.set(true);
                    }
                    status_filter.set(filter_val.to_string());
                }
            }
        >
            <span class=swatch_cls aria-hidden="true"></span>
            <span class="cal-legend-sym" aria-hidden="true">{st.symbol()}</span>
            <span>{text}</span>
        </button>
    }
    .into_any()
}

fn legend_tag_item(tag: &'static str, desc: &'static str) -> AnyView {
    crate::components::dom::el2(
        "cal-legend-item",
        span_t("cal-pill-tag cal-legend-tag", tag.to_string()),
        span_t("", desc.to_string()),
    )
}

fn render_legend_groups(
    status_filter: RwSignal<String>,
    include_unmonitored: RwSignal<bool>,
) -> AnyView {
    let lib_legend = el(
        "cal-legend-group",
        vec![
            crate::components::dom::span_s("cal-legend-group-label", "Library:"),
            legend_filter_item(
                EventStatus::Missing,
                "Missing",
                "Missing — aired, no file",
                status_filter,
                include_unmonitored,
            ),
            legend_filter_item(
                EventStatus::AiringToday,
                "Today",
                "Today — airs today",
                status_filter,
                include_unmonitored,
            ),
            legend_filter_item(
                EventStatus::Scheduled,
                "Scheduled",
                "Scheduled — upcoming",
                status_filter,
                include_unmonitored,
            ),
            legend_filter_item(
                EventStatus::Downloaded,
                "Downloaded",
                "Downloaded — on disk",
                status_filter,
                include_unmonitored,
            ),
            legend_filter_item(
                EventStatus::Unmonitored,
                "Unmonitored",
                "Unmonitored",
                status_filter,
                include_unmonitored,
            ),
        ],
    );
    let disc_legend = el(
        "cal-legend-group",
        vec![
            crate::components::dom::span_s("cal-legend-group-label", "Discovery & Tags:"),
            legend_filter_item(
                EventStatus::Radar,
                "Radar",
                "Radar · releases discovered outside your library",
                status_filter,
                include_unmonitored,
            ),
            legend_tag_item("NEW", "= Series Premiere"),
            legend_tag_item("RET", "= Returning Season"),
            legend_tag_item("FIN", "= Finale"),
        ],
    );
    crate::components::dom::el2("cal-legend-groups", lib_legend, disc_legend)
}

/// What this stretch of the calendar holds, in one sentence.
fn tally<'a>(
    events: impl Iterator<Item = &'a CalendarEvent>,
    today: CalDate,
    loaded: bool,
) -> String {
    let (mut here, mut late, mut due) = (0u64, 0u64, 0u64);
    for ev in events {
        match ev.status {
            _ if ev.has_file => here += 1,
            EventStatus::Missing => late += 1,
            _ if ev.date.is_some_and(|d| d < today) => late += 1,
            _ => due += 1,
        }
    }
    let parts: Vec<String> = [(due, "to come"), (here, "here"), (late, "out but not here")]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, what)| crate::api::sbuf!(crate::views::overview::count(n), " ", what))
        .collect();
    if parts.is_empty() {
        // An empty month and one that has not arrived yet look the same.
        return if loaded {
            " No scheduled releases."
        } else {
            ""
        }
        .into();
    }
    crate::api::fmt_wrap(" ", &parts.join(", "), ".")
}

fn premiere_summary(shown: usize, total: usize, source_count: usize, loaded: bool) -> String {
    if !loaded {
        return String::new();
    }
    if total == 0 {
        return " No premieres tracked.".to_string();
    }
    if shown == total {
        let p_word = if total == 1 {
            " premiere"
        } else {
            " premieres"
        };
        let s_word = if source_count == 1 {
            " source."
        } else {
            " sources."
        };
        crate::api::sbuf!(" ", total, p_word, " across ", source_count, s_word)
    } else {
        let hidden = total.saturating_sub(shown);
        crate::api::sbuf!(
            " ",
            shown,
            " of ",
            total,
            " premieres shown (",
            hidden,
            " hidden)."
        )
    }
}

#[inline(never)]
fn render_horizon_actions(
    app: AppState,
    sync_busy: RwSignal<bool>,
    on_sync: Arc<dyn Fn() + Send + Sync>,
    conflict_count: RwSignal<i64>,
    radar_drawer_open: RwSignal<bool>,
    on_export: Arc<dyn Fn() + Send + Sync>,
) -> AnyView {
    let sync_cb = on_sync.clone();
    let exp_cb = on_export.clone();
    el(
        "cal-filter-actions",
        vec![
            btn_dyn(
                || "btn sm primary",
                move || !app.module_active("horizon") || sync_busy.get(),
                move || {
                    if sync_busy.get() {
                        "Syncing...".to_string()
                    } else if app.module_active("horizon") {
                        "Refresh discoveries".to_string()
                    } else {
                        "Discovery off".to_string()
                    }
                },
                move || sync_cb(),
            ),
            btn_dyn(
                || "btn sm",
                move || !app.module_active("horizon"),
                move || match conflict_count.get() {
                    0 => "Review discoveries".into(),
                    1 => "Review discoveries · 1 conflict".into(),
                    n => format!("Review discoveries · {n} conflicts"),
                },
                move || radar_drawer_open.set(true),
            ),
            crate::components::dom::btn("btn sm", "Export calendar (.ics)", move || exp_cb()),
        ],
    )
}

#[inline(never)]
fn cal_layout_box(day_panel: RwSignal<bool>, main: AnyView, insp: AnyView) -> AnyView {
    view! {
        <div class="cal-layout" class:day-hidden=move || !day_panel.get()>
            <div class="cal-main-panel">{main}</div>
            {insp}
        </div>
    }
    .into_any()
}

#[inline(never)]
fn cal_skeleton(w1: &'static str, row_cls: &'static str) -> AnyView {
    crate::components::dom::el3(
        "card stack",
        crate::components::dom::el0(w1),
        crate::components::dom::el0(row_cls),
        crate::components::dom::el0(row_cls),
    )
}

pub fn schedule_view() -> AnyView {
    let app = expect_context::<AppState>();
    let initial_today = local_today();
    let initial_ws = WeekStart::from_str(&get_stored("monarr_cal_week_start").unwrap_or_default());
    let initial_card_size =
        normalize_card_size(&get_stored("monarr_premieres_card_size").unwrap_or_default())
            .to_string();
    let initial_legend_open = get_stored("monarr_cal_legend_open").as_deref() == Some("1");
    let initial_day = get_stored("monarr_cal_day")
        .as_deref()
        .and_then(CalDate::parse_iso)
        .unwrap_or(initial_today);
    let day_panel = crate::components::dom::sig_bool(true);

    let anchor = RwSignal::new(initial_day);
    let selected_day = RwSignal::new(initial_day);
    let week_start = RwSignal::new(initial_ws);

    let view_mode =
        RwSignal::new(get_stored("monarr_cal_mode").unwrap_or_else(|| "month".to_string()));
    let kind_filter =
        RwSignal::new(get_stored("monarr_cal_kind").unwrap_or_else(|| "all".to_string()));
    let status_filter =
        RwSignal::new(get_stored("monarr_cal_status").unwrap_or_else(|| "All".to_string()));
    let premiere_filter =
        RwSignal::new(get_stored("monarr_cal_premiere").unwrap_or_else(|| "all".to_string()));
    let premiere_cat = RwSignal::new(
        PremiereCategory::from_str(&get_stored("monarr_cal_prem_cat").unwrap_or_default())
            .as_str()
            .to_string(),
    );
    let premiere_sort = RwSignal::new(
        PremiereSort::from_str(&get_stored("monarr_cal_sort").unwrap_or_default())
            .as_str()
            .to_string(),
    );
    let lang_filter = RwSignal::new(
        LanguageFilter::from_str(&get_stored("monarr_cal_lang").unwrap_or_default()).encode(),
    );
    let muted_sources = RwSignal::new(decode_muted_sources(
        &get_stored("monarr_cal_muted_sources").unwrap_or_default(),
    ));
    let focused_source = RwSignal::new(get_stored("monarr_cal_source").unwrap_or_default());
    let sources_pop_open = crate::components::dom::sig_bool(false);
    let sources_pop_tab = crate::components::dom::sig_bool(false);
    let source_pop_query = crate::components::dom::sig_str("");

    let premieres_card_size = RwSignal::new(initial_card_size);
    let legend_open = RwSignal::new(initial_legend_open);
    let include_unmonitored =
        RwSignal::new(get_stored("monarr_cal_unmonitored").as_deref() == Some("1"));
    let horizon_mode =
        RwSignal::new(get_stored("monarr_cal_horizon").unwrap_or_else(|| "off".to_string()));
    let search = RwSignal::new(get_stored("monarr_cal_filter").unwrap_or_default());
    Effect::new(move |_| {
        set_stored("monarr_cal_day", &selected_day.get().format_iso(), false);
        set_stored("monarr_cal_mode", &view_mode.get(), false);
        set_stored("monarr_cal_kind", &kind_filter.get(), false);
        set_stored("monarr_cal_status", &status_filter.get(), false);
        set_stored("monarr_cal_premiere", &premiere_filter.get(), false);
        set_stored("monarr_cal_horizon", &horizon_mode.get(), false);
        set_stored(
            "monarr_cal_unmonitored",
            if include_unmonitored.get() { "1" } else { "0" },
            false,
        );
        set_stored("monarr_cal_filter", &search.get(), false);
        set_stored("monarr_cal_source", &focused_source.get(), false);
        set_stored("monarr_cal_prem_cat", &premiere_cat.get(), true);
        set_stored("monarr_cal_sort", &premiere_sort.get(), true);
        set_stored("monarr_cal_lang", &lang_filter.get(), true);
        let muted_set: BTreeSet<String> = muted_sources.get().into_iter().collect();
        set_stored(
            "monarr_cal_muted_sources",
            &encode_muted_sources(&muted_set),
            true,
        );
    });

    let events = RwSignal::new(Vec::<CalendarEvent>::new());
    let premieres = RwSignal::new(PremieresGroups::default());
    let fetch_state = RwSignal::new(FetchState::Loading);
    let calendar_loaded = crate::components::dom::sig_bool(false);
    let premieres_loaded = crate::components::dom::sig_bool(false);
    let fetch_gen = crate::components::dom::sig_u64(0);
    let retry_tick = crate::components::dom::sig_u64(0);

    let conflict_count = RwSignal::new(0i64);
    let horizon_conflicts = crate::components::dom::sig_vals();
    let horizon_recent = crate::components::dom::sig_vals();
    let curate_preview = crate::components::dom::sig_opt_val();
    let radar_drawer_open = crate::components::dom::sig_bool(false);
    let radar_tab = RwSignal::new("recent".to_string());
    let radar_filter = RwSignal::new("all".to_string());
    let drawer_gen = crate::components::dom::sig_u64(0);
    let recent_gen = crate::components::dom::sig_u64(0);

    let sync_busy = crate::components::dom::sig_bool(false);
    let action_busy = crate::components::dom::sig_opt_str();

    // Close Radar Ops drawer and Sources popover when global Escape fires.
    let initial_esc = app.escape_tick.get_untracked();
    Effect::new(move |_| {
        let tick = app.escape_tick.get();
        if tick != initial_esc {
            radar_drawer_open.set(false);
            sources_pop_open.set(false);
        }
    });

    let period = move || CalendarPeriod {
        anchor: anchor.get(),
        week_start: week_start.get(),
        mode: CalViewMode::from_str(&view_mode.get()),
    };

    // Single-source-of-truth async fetch Effect for Calendar & Premieres.
    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let _retry = retry_tick.get();
        let current = period();
        let unmon = include_unmonitored.get();
        let h_mode = HorizonOverlay::from_str(&horizon_mode.get());
        let horizon_on = app.module_active("horizon");

        let gen = fetch_gen.get_untracked().wrapping_add(1);
        fetch_gen.set(gen);
        fetch_state.set(FetchState::Loading);
        let today = local_today();

        if current.mode == CalViewMode::Premieres {
            if !horizon_on {
                premieres.set(PremieresGroups::default());
                premieres_loaded.set(true);
                fetch_state.set(FetchState::Loaded {
                    synced_hm: current_local_hm(),
                });
                return;
            }
            let ep = current.endpoint(unmon, h_mode);
            leptos::task::spawn_local_scoped_with_cancellation(async move {
                let res = api_get(&ep).await;
                if fetch_gen.try_get_untracked() != Some(gen) {
                    return;
                }
                match res {
                    Ok(v) => {
                        let _ = premieres.try_set(parse_premieres_response(&v, today));
                        let _ = premieres_loaded.try_set(true);
                        let _ = fetch_state.try_set(FetchState::Loaded {
                            synced_hm: current_local_hm(),
                        });
                    }
                    Err(e) => {
                        let _ = fetch_state.try_set(FetchState::Error(e.to_string()));
                    }
                }
            });
            return;
        }

        let ep = current.endpoint(unmon, h_mode);
        leptos::task::spawn_local_scoped_with_cancellation(async move {
            let res = api_get(&ep).await;
            if fetch_gen.try_get_untracked() != Some(gen) {
                return;
            }
            match res {
                Ok(v) => {
                    if let Some(oc) = v
                        .get("horizon_stats")
                        .and_then(|st| st.get("open_conflicts"))
                        .and_then(|x| x.as_i64().or_else(|| x.as_u64().map(|u| u as i64)))
                    {
                        let _ = conflict_count.try_set(oc);
                    }
                    let _ = events.try_set(current.events(&v, today));
                    let _ = calendar_loaded.try_set(true);
                    let _ = fetch_state.try_set(FetchState::Loaded {
                        synced_hm: current_local_hm(),
                    });
                }
                Err(e) => {
                    let _ = fetch_state.try_set(FetchState::Error(e.to_string()));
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

        leptos::task::spawn_local_scoped_with_cancellation(async move {
            let res = api_get("/api/v1/horizon/conflicts?status=open&limit=50").await;
            if drawer_gen.try_get_untracked() != Some(gen) {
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
    });

    Effect::new(move |_| {
        let open = radar_drawer_open.get();
        let rf = radar_filter.get();
        let _tick = app.refresh_tick.get();
        let _retry = retry_tick.get();
        if !open || !app.module_active("horizon") {
            return;
        }
        let gen = recent_gen.get_untracked().wrapping_add(1);
        recent_gen.set(gen);
        let ep = match rf.as_str() {
            "series_premiere" | "season_premiere" | "movie" => {
                crate::api::fmt_pre("/api/v1/horizon/recent?limit=48&premiere_kind=", &(rf))
            }
            _ => "/api/v1/horizon/recent?limit=48".to_string(),
        };
        leptos::task::spawn_local_scoped_with_cancellation(async move {
            let res = api_get(&ep).await;
            if recent_gen.try_get_untracked() != Some(gen) {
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
        let next = untrack(period).shifted(delta, local_today());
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
        if next_mode != CalViewMode::Premieres {
            sources_pop_open.set(false);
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
                if any_global_overlay_open(app, radar_drawer_open, sources_pop_open) {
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
        let pf = PremiereFilter::from_str(&premiere_filter.get());
        let q = search.get();
        let lf = LanguageFilter::from_str(&lang_filter.get());
        let muted = muted_sources.with(|v| muted_keys(v));
        filter_calendar_events(&list, kf, sf, pf, &q, &lf, &muted)
    });

    // Premieres share one canonical filter + sort pipeline for summary, view, and ICS export.
    let premieres_shown = move || {
        let cat = PremiereCategory::from_str(&premiere_cat.get());
        let lf = LanguageFilter::from_str(&lang_filter.get());
        let foc = focused_source.get();
        let muted = muted_sources.with(|v| muted_keys(v));
        let q = search.get();
        let sort = PremiereSort::from_str(&premiere_sort.get());
        premieres.with(|all| visible_premieres(all, cat, &lf, &foc, &muted, &q, sort))
    };

    let on_sync: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        if sync_busy.get_untracked() || !app.module_active("horizon") {
            return;
        }
        sync_busy.set(true);
        spawn_local(async move {
            let res = api_post("/api/v1/horizon/sync", json!({})).await;
            let _ = sync_busy.try_set(false);
            match res {
                Ok(_) => {
                    app.toast("ok", "Discovery sources refreshed");
                    app.trigger_refresh();
                }
                Err(e) => app.toast("danger", e.to_string()),
            }
        });
    });

    let export_ics: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let mode = CalViewMode::from_str(&view_mode.get_untracked());
        let list = if mode == CalViewMode::Premieres {
            untrack(premieres_shown)
        } else {
            filtered_events.get_untracked()
        };
        let ics = build_ics_feed(&list);
        download_text_file("monarr-schedule.ics", "text/calendar;charset=utf-8", &ics);
        app.toast("ok", "Exported monarr-schedule.ics");
    });

    let on_select_day: Arc<dyn Fn(CalDate) + Send + Sync> = Arc::new(move |d: CalDate| {
        selected_day.set(d);
        day_panel.set(true);
    });

    let on_jump_day: Arc<dyn Fn(CalDate) + Send + Sync> = Arc::new(move |d: CalDate| {
        anchor.set(d);
        selected_day.set(d);
        day_panel.set(true);
    });

    let on_open_detail: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |cid: String| {
        app.detail_target.set(Some(crate::state::DetailTarget {
            item_id: cid,
            initial_tab: "overview".to_string(),
        }));
    });

    let filters_active = move || {
        kind_filter.get() != "all"
            || status_filter.get() != "All"
            || premiere_filter.get() != "all"
            || lang_filter.get() != "all"
            || !search.with(|s| s.trim().is_empty())
    };
    // Muted sources and discovery preferences are separate, persistent choices.
    let clear_filters = move || {
        kind_filter.set("all".into());
        status_filter.set("All".into());
        premiere_filter.set("all".into());
        lang_filter.set("all".into());
        search.set(String::new());
    };
    let period_title = move || period().title();
    let summary = Memo::new(move |_| {
        let (start, end) = period().dates();
        let mode = view_mode.get();
        let month = (mode == "month").then(|| anchor.get().month);
        let loaded = fetch_state.with(|s| matches!(s, FetchState::Loaded { .. }));
        if mode == "premieres" {
            let (total, src_count) = premieres.with(|all| {
                let items = premiere_bucket_all(all);
                let mut srcs = BTreeSet::new();
                for ev in &items {
                    srcs.insert(ev.source_key());
                }
                (items.len(), srcs.len())
            });
            let shown = premieres_shown().len();
            return premiere_summary(shown, total, src_count, loaded);
        }
        filtered_events.with(|list| {
            let shown = list.iter().filter(|e| {
                e.date.is_some_and(|d| match month {
                    Some(month) => d.month == month,
                    None => d >= start && d <= end,
                })
            });
            let mut shown = shown.peekable();
            if loaded && filters_active() && shown.peek().is_none() {
                " No releases match your filters.".into()
            } else {
                tally(shown, local_today(), loaded)
            }
        })
    });

    let toolbar = view! {
        <header class="cal-toolbar" aria-label="Calendar controls">
            <div class="row">
                <h2 class="workspace-title headline">
                    {period_title}"."
                    <span class="quiet">{move || summary.get()}</span>
                </h2>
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
                    {move || match fetch_state.get() {
                        FetchState::Loading => view! {
                            <span class="cal-fetch-pill loading" role="status">"Loading..."</span>
                        }.into_any(),
                        FetchState::Loaded { synced_hm } => {
                            if synced_hm.is_empty() {
                                empty()
                            } else {
                                view! {
                                    <span class="cal-fetch-pill" role="status">
                                        {crate::api::fmt_pre("Synced ", &synced_hm)}
                                    </span>
                                }.into_any()
                            }
                        }
                        FetchState::Error(_) => view! {
                            <span class="cal-fetch-pill error">"Sync error"</span>
                        }.into_any(),
                    }}
                </div>
            </div>

            <div class="cal-views">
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
            <button type="button" class="btn sm" hidden=move || !matches!(view_mode.get().as_str(),"month"|"week") aria-expanded=move || day_panel.get().to_string() on:click=move |_| day_panel.update(|v| *v = !*v)>
                {move || if day_panel.get() {"Hide day agenda"} else {"Show day agenda"}}
            </button>
            <div class="cal-views-actions" hidden=move || view_mode.get() != "premieres">
                {render_horizon_actions(
                    app,
                    sync_busy,
                    on_sync.clone(),
                    conflict_count,
                    radar_drawer_open,
                    export_ics.clone(),
                )}
            </div>
            <details class="work-disclosure" hidden=move || view_mode.get() == "premieres">
                <summary>{move || {
                    let mut parts=vec!["Filters and actions".to_owned()];
                    if kind_filter.get()!="all" {parts.push(if kind_filter.get()=="tv" {"Series"}else{"Movies"}.into());}
                    if status_filter.get()!="All" {parts.push(status_filter.get());}
                    if premiere_filter.get()!="all" {parts.push(if premiere_filter.get()=="series_premiere" {"Series premieres"}else{"Returning series"}.into());}
                    if include_unmonitored.get() {parts.push("Including unmonitored".into());}
                    if horizon_mode.get()!="off" {parts.push(crate::api::fmt_pre("Discovery · ",&horizon_mode.get()));}
                    if lang_filter.get()!="all" {parts.push(LanguageFilter::from_str(&lang_filter.get()).label());}
                    let mc = muted_sources.with(Vec::len);
                    if mc > 0 {parts.push(crate::api::fmt_suf(&mc, " muted"));}
                    if !search.get().is_empty() {parts.push("Title filter active".into());}
                    parts.join(" · ")
                }}</summary>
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
                {checkbox_row("check-row", "Include unmonitored titles", include_unmonitored)}
                <div class="flex g-6">
                    <span class="field-hint fw-600">"Premieres"</span>
                    {segmented_cb(
                        vec![
                            ("all", "All"),
                            ("series_premiere", "Series Premieres"),
                            ("returning", "Returning"),
                        ],
                        premiere_filter,
                        move |s| premiere_filter.set(s.to_string()),
                    )}
                </div>
                <div class="flex g-6">
                    <span class="field-hint fw-600">"Discoveries outside your library"</span>
                    {segmented_cb(
                        vec![("off", "Off"), ("premieres", "Premieres"), ("all", "All")],
                        horizon_mode,
                        move |s| horizon_mode.set(s.to_string()),
                    )}
                </div>
                {input_aria(
                    "search",
                    "input-sm cal-search",
                    "Title, episode or network",
                    "Filter calendar by title, episode or network",
                    search, None,
                )}
                {render_horizon_actions(
                    app,
                    sync_busy,
                    on_sync.clone(),
                    conflict_count,
                    radar_drawer_open,
                    export_ics.clone(),
                )}
            </div>

                    <button
                        type="button"
                        hidden=move || view_mode.get() == "agenda"
                        class=move || {
                            if week_start.get() == WeekStart::Monday {
                                "cal-weekstart-toggle active"
                            } else {
                                "cal-weekstart-toggle"
                            }
                        }
                        aria-label=move || if week_start.get() == WeekStart::Monday { "Week starts on Monday. Switch to Sunday" } else { "Week starts on Sunday. Switch to Monday" }
                        title="Toggle week start day (Sun / Mon)"
                        on:click=move |_| {
                            let next = week_start.get_untracked().toggle();
                            week_start.set(next);
                            set_stored("monarr_cal_week_start", next.as_str(), true);
                        }
                    >
                        {move || if week_start.get() == WeekStart::Monday { "Week starts Monday" } else { "Week starts Sunday" }}
                    </button>
            <div class="cal-legend-bar" aria-label="Color Key and release status legend">
                <div class="cal-legend-head">
                    <button
                        type="button"
                        class="cal-legend-toggle"
                        aria-expanded=move || if legend_open.get() { "true" } else { "false" }
                        on:click=move |_| {
                            let next = !legend_open.get_untracked();
                            legend_open.set(next);
                            set_stored("monarr_cal_legend_open", if next { "1" } else { "0" }, true);
                        }
                    >
                        {move || if legend_open.get() { "Color Key ▾" } else { "Color Key ▸" }}
                    </button>
                    {move || {
                        let cur = status_filter.get();
                        if cur != "All" {
                            view! {
                                <button
                                    type="button"
                                    class="btn xs"
                                    on:click=move |_| status_filter.set("All".to_string())
                                >
                                    {crate::api::fmt_wrap("Filter: ", &(cur), " ×")}
                                </button>
                            }.into_any()
                        } else if legend_open.get() {
                            crate::components::dom::span_s("field-hint", "Click a status to filter")
                        } else {
                            crate::components::dom::span_s("field-hint", "Missing · Today · Scheduled · Downloaded · Radar · NEW/RET/FIN")
                        }
                    }}
                </div>
                {move || {
                    if legend_open.get() {
                        render_legend_groups(status_filter, include_unmonitored)
                    } else {
                        empty()
                    }
                }}
            </div>
            </details>
            </div>
        </header>
    };

    let error_banner = move || match fetch_state.get() {
        FetchState::Error(msg) => crate::components::dom::el_role(
            "banner danger",
            "alert",
            String::new(),
            false,
            vec![
                crate::components::dom::el2(
                    "flex g-8",
                    kit::icon(IconKind::Alert, 16),
                    crate::components::dom::span_t(
                        "",
                        crate::api::fmt_pre("Failed to load schedule: ", &(msg)),
                    ),
                ),
                crate::components::dom::btn("btn sm", "Retry", move || {
                    retry_tick.update(|n| *n += 1)
                }),
            ],
        ),
        _ => empty(),
    };

    let main_body = move || {
        let mode = CalViewMode::from_str(&view_mode.get());
        let is_err = fetch_state.with(|s| matches!(s, FetchState::Error(_)));
        let is_loading = fetch_state.with(|s| matches!(s, FetchState::Loading));
        let loaded = if mode == CalViewMode::Premieres {
            premieres_loaded.get()
        } else {
            calendar_loaded.get()
        };
        if is_err && !loaded {
            return empty();
        }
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
                cal_layout_box(day_panel, grid, insp)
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
                cal_layout_box(day_panel, board, insp)
            }
            CalViewMode::Agenda => {
                if is_loading && !loaded {
                    return cal_skeleton("skeleton w-40p", "skeleton w-full h-42");
                }
                let list = filtered_events.get();
                render_agenda_view(app, today, &list, action_busy)
            }
            CalViewMode::Premieres => {
                if !app.module_active("horizon") {
                    return empty_state_actions(
                        "Premiere discovery is off",
                        "Turn on Horizon to see upcoming premieres beyond your library.",
                        vec![crate::components::dom::btn(
                            "btn primary",
                            "Open module settings",
                            move || app.open_modules("horizon"),
                        )],
                    );
                }
                if is_loading && !loaded {
                    return cal_skeleton("skeleton w-35p", "skeleton w-full h-72");
                }
                render_premieres_view(
                    app,
                    cur_anchor,
                    premieres,
                    PremieresViewState {
                        cat: premiere_cat,
                        sort: premiere_sort,
                        lang: lang_filter,
                        focused_source,
                        muted_sources,
                        sources_pop_open,
                        sources_pop_tab,
                        source_pop_query,
                        card_size: premieres_card_size,
                        query: search,
                        sync_busy,
                        on_sync: on_sync.clone(),
                    },
                    action_busy,
                )
            }
        }
    };

    let radar_drawer = render_radar_drawer(
        app,
        radar_drawer_open,
        radar_tab,
        radar_filter,
        horizon_conflicts,
        horizon_recent,
        curate_preview,
    );

    crate::components::dom::el4(
        "page-wrap calendar-page",
        crate::components::dom::el2(
            "stack g-8",
            toolbar.into_any(),
            crate::components::dom::show_if(
                move || view_mode.get() != "premieres" && filters_active(),
                move || {
                    crate::components::dom::el1(
                        "flex",
                        crate::components::dom::btn(
                            "btn sm",
                            "Clear calendar filters",
                            clear_filters,
                        ),
                    )
                },
            ),
        ),
        crate::components::dom::dyn_v(error_banner),
        crate::components::dom::dyn_v(main_body),
        radar_drawer,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_calendar_sums_itself_up_in_a_sentence() {
        let today = CalDate::new(2026, 12, 23).unwrap();
        let event = |date: &str, here: bool| {
            parse_calendar_event(
                &json!({ "title": "Night Ferry", "kind": "movie", "date": date, "has_file": here,
                    "monitored": true, "in_library": true }),
                today,
                false,
            )
        };
        let events = [
            event("2026-12-01", true),
            event("2026-12-02", false),
            event("2026-12-30", false),
            // Out already, though nobody asked for it.
            parse_calendar_event(
                &json!({ "title": "Tide Pools", "kind": "movie", "date": "2026-12-03",
                    "has_file": false, "monitored": false, "in_library": true }),
                today,
                false,
            ),
        ];
        assert_eq!(
            tally(events.iter(), today, true),
            " 1 to come, 1 here, 2 out but not here."
        );
        assert_eq!(
            tally(events[..0].iter(), today, true),
            " No scheduled releases."
        );
        assert_eq!(tally(events[..0].iter(), today, false), "");
    }
}
