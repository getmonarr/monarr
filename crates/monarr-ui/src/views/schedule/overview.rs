use super::model::*;
use super::views::{
    render_agenda_view, render_month_grid, render_premieres_view, render_week_board,
    PremieresFilterOpts,
};
use super::CalendarPeriod;
use crate::api::{api_get, get_stored, set_stored};
use crate::components::dom::*;
use crate::state::{AppState, DetailTarget, LibraryTab, Route};
use leptos::prelude::*;
use std::sync::Arc;

const DEFAULT_KEY: &str = "monarr_overview_mode";
const MODES: [CalViewMode; 4] = [
    CalViewMode::Week,
    CalViewMode::Month,
    CalViewMode::Agenda,
    CalViewMode::Premieres,
];

fn home_mode(saved: Option<&str>) -> CalViewMode {
    MODES
        .into_iter()
        .find(|mode| Some(mode.as_str()) == saved)
        .unwrap_or(CalViewMode::Week)
}

enum HomeCalendar {
    Loading,
    Unavailable,
    HorizonDisabled,
    Releases(CalendarPeriod, Vec<CalendarEvent>),
    Premieres(CalDate, PremieresGroups),
}

pub fn overview_calendar(app: AppState) -> AnyView {
    let initial = get_stored("monarr_overview_day")
        .as_deref()
        .and_then(CalDate::parse_iso)
        .unwrap_or_else(local_today);
    let default_mode = home_mode(get_stored(DEFAULT_KEY).as_deref());
    let saved = RwSignal::new(default_mode);
    let period = RwSignal::new(CalendarPeriod {
        anchor: initial,
        mode: default_mode,
        week_start: WeekStart::from_str(&get_stored("monarr_cal_week_start").unwrap_or_default()),
    });
    let day = RwSignal::new(initial);
    let reload = RwSignal::new(0u64);
    let generation = RwSignal::new(0u64);
    let result = RwSignal::new(HomeCalendar::Loading);
    let action_busy = sig_opt_str();
    let card_size = sig_str(normalize_card_size(
        &get_stored("monarr_premieres_card_size").unwrap_or_default(),
    ));

    Effect::new(move |_| set_stored("monarr_overview_day", &day.get().format_iso(), false));
    Effect::new(move |_| {
        let _ = (reload.get(), app.refresh_tick.get());
        let current = period.get();
        let n = generation.get_untracked().wrapping_add(1);
        generation.set(n);
        if current.mode == CalViewMode::Premieres && !app.module_active("horizon") {
            result.set(HomeCalendar::HorizonDisabled);
            return;
        }
        result.set(HomeCalendar::Loading);
        leptos::task::spawn_local_scoped_with_cancellation(async move {
            let res = api_get(&current.endpoint(false, HorizonOverlay::Off)).await;
            if generation.try_get_untracked() != Some(n) {
                return;
            }
            let today = local_today();
            result.set(match res {
                Err(_) => HomeCalendar::Unavailable,
                Ok(v) if current.mode == CalViewMode::Premieres => {
                    HomeCalendar::Premieres(current.anchor, parse_premieres_response(&v, today))
                }
                Ok(v) => HomeCalendar::Releases(current, current.events(&v, today)),
            });
        });
    });

    let jump = move |delta| {
        let today = local_today();
        let next = if delta == 0 {
            today
        } else {
            period.get_untracked().shifted(delta, today)
        };
        day.set(next);
        period.update(|p| p.anchor = next);
    };
    let unit = move || match period.get().mode {
        CalViewMode::Week => "week",
        CalViewMode::Month | CalViewMode::Premieres => "month",
        CalViewMode::Agenda => "30 days",
    };
    let choices = MODES
        .into_iter()
        .map(move |mode| {
            let active = move || period.get().mode == mode;
            view! {
                <button type="button" class="seg-btn" class:active=active
                    aria-pressed=move || active().to_string()
                    on:click=move |_| {
                        if period.get_untracked().mode != mode {
                            period.update(|p| {
                                p.anchor = day.get_untracked();
                                p.mode = mode;
                            });
                        }
                    }>
                    {mode.label()}
                </button>
            }
        })
        .collect_view();
    let is_default = move || saved.get() == period.get().mode;
    let save_default = move |_| {
        let mode = period.get_untracked().mode;
        set_stored(DEFAULT_KEY, mode.as_str(), true);
        if get_stored(DEFAULT_KEY).as_deref() == Some(mode.as_str()) {
            saved.set(mode);
        } else {
            app.toast(
                "warn",
                "Could not save the Home calendar view in this browser.",
            );
        }
    };
    let open_full = move |_| {
        set_stored("monarr_cal_day", &day.get_untracked().format_iso(), false);
        set_stored(
            "monarr_cal_mode",
            period.get_untracked().mode.as_str(),
            false,
        );
        crate::views::overview::open_workspace(app, Route::Library(LibraryTab::Schedule));
    };
    let body = dyn_v(move || {
        let today = local_today();
        result.with(|state| match state {
            HomeCalendar::Loading => div_t("field-hint", "Loading calendar…".into()),
            HomeCalendar::Unavailable => el(
                "flex wrap",
                vec![
                    text("Calendar unavailable."),
                    btn("btn sm", "Retry", move || reload.update(|x| *x += 1)),
                ],
            ),
            HomeCalendar::HorizonDisabled => div_t(
                "field-hint",
                "Enable Horizon in Setup & Modules to see premieres.".into(),
            ),
            HomeCalendar::Premieres(anchor, premieres) => render_premieres_view(
                app,
                *anchor,
                premieres,
                PremieresFilterOpts {
                    kind: KindFilter::All,
                    premiere_filter: PremiereFilter::All,
                    card_size,
                    query: "",
                },
                action_busy,
            ),
            HomeCalendar::Releases(current, events) => match current.mode {
                CalViewMode::Week => render_week_board(
                    current.anchor,
                    today,
                    day.get(),
                    current.week_start,
                    events,
                    Arc::new(move |d| day.set(d)),
                    Arc::new(move |item_id| {
                        app.detail_target.set(Some(DetailTarget {
                            item_id,
                            initial_tab: "overview".into(),
                        }))
                    }),
                ),
                CalViewMode::Month => {
                    let selected = day.get();
                    let grid = render_month_grid(
                        current.anchor,
                        today,
                        selected,
                        current.week_start,
                        app.density.get() == "compact",
                        events,
                        Arc::new(move |d| day.set(d)),
                    );
                    let releases: Vec<_> = events
                        .iter()
                        .filter(|e| e.date == Some(selected))
                        .cloned()
                        .collect();
                    let agenda = if releases.is_empty() {
                        div_t(
                            "field-hint",
                            format!(
                                "No monitored releases on {} {}.",
                                selected.month_short(),
                                selected.day
                            ),
                        )
                    } else {
                        render_agenda_view(app, today, &releases, action_busy)
                    };
                    el("cal-main-panel", vec![grid, agenda])
                }
                CalViewMode::Agenda => render_agenda_view(app, today, events, action_busy),
                CalViewMode::Premieres => unreachable!(),
            },
        })
    });

    view! {
        <section class="card overview-calendar" aria-label="Calendar">
            <div class="card-head">
                <div>
                    <h3 class="card-title">"Calendar"</h3>
                    <div class="card-sub">{move || if period.get().mode == CalViewMode::Premieres {
                        "Horizon premieres"
                    } else {
                        "Monitored releases · local times"
                    }}</div>
                </div>
                <button type="button" class="btn sm primary" on:click=open_full>"Open full calendar"</button>
            </div>
            <div class="overview-cal-toolbar">
                <div class="cal-nav-group">
                    <button type="button" class="cal-nav-btn" aria-label=move || format!("Previous {}", unit())
                        on:click=move |_| jump(-1)>{icon(IconKind::ChevronLeft, 16)}</button>
                    <button type="button" class="cal-today-btn" on:click=move |_| jump(0)>"Today"</button>
                    <button type="button" class="cal-nav-btn" aria-label=move || format!("Next {}", unit())
                        on:click=move |_| jump(1)>{icon(IconKind::ChevronRight, 16)}</button>
                    <strong class="cal-period-title" aria-live="polite">{move || period.get().title()}</strong>
                </div>
                <div class="overview-cal-views">
                    <div class="segmented" role="group" aria-label="Home calendar view">{choices}</div>
                    <button type="button" class="btn sm" disabled=is_default on:click=save_default
                        title="Default calendar view for Home in this browser">
                        {move || if is_default() { "Home default" } else { "Set as Home default" }}
                    </button>
                </div>
            </div>
            <div class="overview-cal-body">{body}</div>
        </section>
    }.into_any()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_defaults_to_week_and_accepts_only_known_views() {
        assert_eq!(home_mode(None), CalViewMode::Week);
        assert_eq!(home_mode(Some("invalid")), CalViewMode::Week);
        for mode in MODES {
            assert_eq!(home_mode(Some(mode.as_str())), mode);
        }
    }

    #[test]
    fn week_request_pads_local_boundaries_across_new_year() {
        let period = CalendarPeriod {
            anchor: CalDate::new(2027, 1, 1).unwrap(),
            mode: CalViewMode::Week,
            week_start: WeekStart::Monday,
        };
        assert_eq!(
            period.endpoint(false, HorizonOverlay::Off),
            "/api/v1/calendar?start=2026-12-27&end=2027-01-04&include_unmonitored=false&horizon_overlay=off"
        );
        assert_eq!(period.shifted(-1, period.anchor).format_iso(), "2026-12-25");
    }
}
