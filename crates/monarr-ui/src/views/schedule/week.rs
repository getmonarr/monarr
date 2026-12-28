//! The next seven days on one shelf. The full calendar has every other view.
use super::model::*;
use crate::api::{api_get, arr_field};
use crate::components::dom::*;
use crate::state::{AppState, DetailTarget, LibraryTab, Route};
use leptos::prelude::*;

const DAYS: usize = 7;
const SHOWN: usize = 3;

fn day_label(day: CalDate, today: CalDate) -> String {
    match day.to_days() - today.to_days() {
        0 => "Today".into(),
        1 => "Tomorrow".into(),
        _ => format!("{} {}", day.weekday_short(), day.day),
    }
}

/// The library only. Something already here reads as here, the rest as coming.
fn release(app: AppState, ev: &CalendarEvent) -> AnyView {
    let here = ev.has_file;
    let when = match (&ev.episode_code, &ev.local_hm) {
        (Some(code), Some(at)) => format!("{code}, {at}"),
        (Some(code), None) => code.clone(),
        (None, Some(at)) => at.clone(),
        (None, None) => ev.milestone_label.clone().unwrap_or_default(),
    };
    let picture = ev.poster_url.clone().map(|url| {
        let failed = sig_bool(false);
        view! {
            <img src=url alt="" loading="lazy" hidden=move || failed.get()
                on:error=move |_| failed.set(true) />
        }
    });
    let id = ev.catalog_item_id.clone();
    view! {
        <button type="button" class="release" disabled=id.is_none()
            on:click=move |_| {
                if let Some(item_id) = id.clone() {
                    app.detail_target.set(Some(DetailTarget {
                        item_id,
                        initial_tab: "overview".into(),
                    }));
                }
            }>
            <span class=if here { "still" } else { "still ghost" } aria-hidden="true">{picture}</span>
            <strong class="sensitive-text">{ev.display_title.clone()}</strong>
            <span class="release-when">{when}</span>
            <span class="sr-only">{if here { "Here" } else { "Not here yet" }}</span>
        </button>
    }
    .into_any()
}

pub fn week_shelf(app: AppState) -> AnyView {
    let events = RwSignal::new(None::<Result<Vec<CalendarEvent>, ()>>);
    let generation = crate::components::dom::sig_u64(0);
    Effect::new(move |_| {
        let _ = app.refresh_tick.get();
        let n = generation.get_untracked().wrapping_add(1);
        generation.set(n);
        if !app.module_active("media-tv") && !app.module_active("media-movies") {
            events.set(Some(Ok(Vec::new())));
            return;
        }
        leptos::task::spawn_local_scoped_with_cancellation(async move {
            let today = local_today();
            // Pad the UTC request, then sort releases into local days.
            let path = format!(
                "/api/v1/calendar?start={}&end={}&include_unmonitored=false&horizon_overlay=off",
                today.add_days(-1).format_iso(),
                today.add_days(DAYS as i64).format_iso()
            );
            let result = api_get(&path).await;
            if generation.try_get_untracked() != Some(n) {
                return;
            }
            let parsed = result.map_err(|_| ()).map(|v| {
                arr_field(&v, &["items", "events"])
                    .iter()
                    // The API repeats some releases for compatibility clients.
                    .filter(|item| item.get("calendar_alias_of").is_none_or(|v| v.is_null()))
                    .map(|item| parse_calendar_event(item, today, false))
                    .collect()
            });
            // Keep the shelf when one check fails.
            if parsed.is_ok() || events.with_untracked(Option::is_none) {
                events.set(Some(parsed));
            }
        });
    });
    let body = dyn_v(move || {
        events.with(|state| match state {
            None => crate::components::dom::div_s("field-hint", "Loading…"),
            Some(Err(())) => crate::components::dom::el2("flex wrap", text("The calendar could not be read."), btn("btn sm", "Try again", move || app.trigger_refresh())),
            Some(Ok(events)) => {
                let today = local_today();
                if !events.iter().any(|event| {
                    event.date.is_some_and(|day| day >= today && day < today.add_days(DAYS as i64))
                }) {
                    return crate::components::dom::div_s("field-hint","No releases scheduled in the next seven days.");
                }
                let days = (0..DAYS as i64)
                    .map(|n| {
                        let day = today.add_days(n);
                        let mut due: Vec<_> = events
                            .iter()
                            .filter(|e| e.date == Some(day))
                            .cloned()
                            .collect();
                        sort_day_events(&mut due);
                        let more = due.len().saturating_sub(SHOWN);
                        let shown: Vec<_> =
                            due.iter().take(SHOWN).map(|ev| release(app, ev)).collect();
                        view! {
                            <li class=if n == 0 { "day today" } else { "day" }>
                                <div class="day-name">{day_label(day, today)}</div>
                                {if shown.is_empty() {
                                    crate::components::dom::div_s("day-none", "Nothing due")
                                } else {
                                    el("releases", shown)
                                }}
                                {(more > 0).then(|| btn_s(
                                    "btn sm ghost",
                                    format!("{more} more"),
                                    move || {
                                        crate::api::set_stored("monarr_cal_day", &day.format_iso(), false);
                                        open_calendar(app);
                                    },
                                ))}
                            </li>
                        }
                    })
                    .collect_view();
                view! { <ul class="week">{days}</ul> }.into_any()
            }
        })
    });
    view! {
        <section class="week-shelf" aria-label="This week">
            <div class="sheet-head">
                <h3>"This week"</h3>
                {btn("btn sm", "Open calendar", move || open_calendar(app))}
            </div>
            {body}
        </section>
    }
    .into_any()
}

fn open_calendar(app: AppState) {
    crate::views::overview::open_workspace(app, Route::Library(LibraryTab::Schedule));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_read_as_people_say_them() {
        let today = CalDate::new(2026, 12, 31).unwrap();
        assert_eq!(day_label(today, today), "Today");
        assert_eq!(day_label(today.add_days(1), today), "Tomorrow");
        assert_eq!(day_label(today.add_days(2), today), "Sat 2");
    }
}
