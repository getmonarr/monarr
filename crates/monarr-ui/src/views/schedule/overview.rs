use super::model::*;
use crate::api::{api_get, arr_field, get_stored, set_stored};
use crate::components::dom::*;
use crate::state::{AppState, LibraryTab, Route};
use leptos::prelude::*;

fn release(e: &CalendarEvent) -> AnyView {
    let details = [
        e.episode_code.as_deref(),
        e.episode_title.as_deref(),
        e.milestone_label.as_deref(),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ");
    el(
        "calendar-release",
        vec![
            span_t(
                "mono field-hint",
                e.local_hm.clone().unwrap_or("Time TBD".into()),
            ),
            el(
                "sensitive-text",
                vec![
                    strong_t(e.display_title.clone()),
                    div_t("overview-detail", details),
                ],
            ),
            status_badge(e.status.badge_tone(), e.status.label().into()),
        ],
    )
}

pub fn overview_calendar(app: AppState) -> AnyView {
    let today = local_today();
    let initial = get_stored("monarr_overview_day")
        .as_deref()
        .and_then(CalDate::parse_iso)
        .unwrap_or(today);
    let start = RwSignal::new(if (today..=today.add_days(6)).contains(&initial) {
        today
    } else {
        initial
    });
    let day = RwSignal::new(initial);
    let reload = RwSignal::new(0u64);
    let generation = RwSignal::new(0u64);
    let result = RwSignal::new(None::<Result<Vec<CalendarEvent>, ()>>);
    Effect::new(move |_| set_stored("monarr_overview_day", &day.get().format_iso(), false));
    Effect::new(move |_| {
        let _ = (reload.get(), app.refresh_tick.get());
        let first = start.get();
        let url = format!(
            "/api/v1/calendar?start={}&end={}&include_unmonitored=false&horizon_overlay=off",
            first.add_days(-1).format_iso(),
            first.add_days(7).format_iso()
        );
        let n = generation.get_untracked().wrapping_add(1);
        generation.set(n);
        result.set(None);
        leptos::task::spawn_local_scoped_with_cancellation(async move {
            let res = api_get(&url).await;
            if generation.try_get_untracked() != Some(n) {
                return;
            }
            result.set(Some(
                res.map(|v| {
                    arr_field(&v, &["items", "events"])
                        .iter()
                        .map(|item| parse_calendar_event(item, local_today(), false))
                        .collect()
                })
                .map_err(|_| ()),
            ));
        });
    });
    let jump = move |delta| {
        let next = if delta == 0 {
            local_today()
        } else {
            start.get_untracked().add_days(delta)
        };
        day.set(next);
        start.set(next);
    };
    el(
        "card overview-calendar",
        vec![
            card_head(
                "Calendar",
                "Monitored releases · local times",
                vec![
                    btn("btn sm", "Previous week", move || jump(-7)),
                    btn("btn sm", "Today", move || jump(0)),
                    btn("btn sm", "Next week", move || jump(7)),
                    btn("btn sm primary", "Open full calendar", move || {
                        set_stored("monarr_cal_day", &day.get_untracked().format_iso(), false);
                        set_stored("monarr_cal_mode", "month", false);
                        crate::views::overview::open_workspace(app,Route::Library(LibraryTab::Schedule));
                    }),
                ],
            ),
            dyn_v(move || {
                let first = start.get();
                let Some(res) = result.get() else {
                    return div_t("field-hint", "Loading calendar…".into());
                };
                let Ok(events) = res else {
                    return el(
                        "flex wrap",
                        vec![
                            text("Calendar unavailable."),
                            btn("btn sm", "Retry", move || reload.update(|x| *x += 1)),
                        ],
                    );
                };
                let days=(0..7).map(|offset|{
                let d=first.add_days(offset);
                let count=events.iter().filter(|e|e.date==Some(d)).count();
                let weekday=if d==local_today() {"Today"} else {d.weekday_short()};
                view!{
                    <button type="button" class="overview-date" aria-pressed=move || (day.get()==d).to_string() aria-label=format!("{} · {count} releases",d.format_iso()) on:click=move |_| day.set(d)>
                        <span>{weekday}</span><strong>{format!("{} {}",d.month_short(),d.day)}</strong><span>{count}</span>
                    </button>
                }.into_any()
            }).collect();
                let agenda = dyn_v(move || {
                    let selected = day.get();
                    let mut list = events
                        .iter()
                        .filter(|e| e.date == Some(selected))
                        .cloned()
                        .collect::<Vec<_>>();
                    sort_day_events(&mut list);
                    let mut rows = vec![strong_t(format!(
                        "{} · {} releases",
                        selected.format_iso(),
                        list.len()
                    ))];
                    if list.is_empty() {
                        rows.push(div_t(
                            "overview-detail",
                            "No monitored releases on this day.".into(),
                        ));
                    }
                    rows.extend(list.iter().take(4).map(release));
                    if list.len() > 4 {
                        rows.push(details_box(
                            "work-disclosure",
                            "",
                            span_t("", format!("Show {} more releases", list.len() - 4)),
                            list.iter().skip(4).map(release).collect(),
                        ));
                    }
                    el("stack g-6", rows)
                });
                el("stack", vec![el("overview-days", days), agenda])
            }),
        ],
    )
}
