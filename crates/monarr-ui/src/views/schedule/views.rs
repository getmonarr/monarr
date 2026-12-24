use super::model::{
    is_weekend_col, month_grid_days, normalize_card_size, parse_calendar_event, sort_day_events,
    week_days, weekday_headers, CalDate, CalendarEvent, EventStatus, KindFilter, PremiereFilter,
    PremieresGroups, WeekStart,
};
use crate::api::{
    api_post, arr_field, b_field, fmt_fixed1, i_field, s_field, schedule_date_str, set_stored,
    url_encode,
};
use crate::components::dom::{
    self as sk, div_t, el, empty, empty_state, segmented_cb, sensitive, span_t, status_badge,
    IconKind,
};
use crate::json_lite::{json, Value};
use crate::state::{AppState, DetailTarget, ISearchTarget};
use leptos::prelude::*;
use std::collections::BTreeMap;
use std::sync::Arc;
use wasm_bindgen_futures::spawn_local;

/// Local non-generic `AnyView` leaf helpers for HTML shapes specific to `schedule/views.rs`.
mod sv {
    use super::*;

    pub fn div_dyn_safe_title(
        app: AppState,
        cls: String,
        title: String,
        kids: Vec<AnyView>,
    ) -> AnyView {
        view! {
            <div
                class=cls
                title=move || if app.incognito.get() { String::new() } else { title.clone() }
            >{kids}</div>
        }
        .into_any()
    }

    pub fn grid_row(kids: Vec<AnyView>) -> AnyView {
        let node_ref = NodeRef::<leptos::html::Div>::new();
        node_ref.on_load(|el| {
            let html: &web_sys::HtmlElement = el.as_ref();
            let _ = html.style().set_property("display", "contents");
        });
        view! { <div role="row" node_ref=node_ref>{kids}</div> }.into_any()
    }

    pub fn div_dyn(cls: String, title: String, kids: Vec<AnyView>) -> AnyView {
        let t = (!title.is_empty()).then_some(title);
        view! { <div class=cls title=t>{kids}</div> }.into_any()
    }

    pub fn div_aria(
        cls: &'static str,
        role: &'static str,
        aria_label: String,
        aria_hidden: bool,
        kids: Vec<AnyView>,
    ) -> AnyView {
        sk::el_role(cls, role, aria_label, aria_hidden, kids)
    }

    pub fn span_dyn(cls: String, aria_hidden: bool, text: String) -> AnyView {
        let h = aria_hidden.then_some("true");
        view! { <span class=cls aria-hidden=h>{text}</span> }.into_any()
    }

    pub fn gridcell_btn(
        cls: String,
        aria_selected: &'static str,
        aria_current: Option<&'static str>,
        aria_label: String,
        on_click: Box<dyn Fn()>,
        kids: Vec<AnyView>,
    ) -> AnyView {
        view! {
            <button
                type="button"
                class=cls
                role="gridcell"
                tabindex="0"
                aria-selected=aria_selected
                aria-current=aria_current
                aria-label=aria_label
                on:click=move |_| on_click()
            >{kids}</button>
        }
        .into_any()
    }

    pub fn week_card(cls: String, on_activate: Arc<dyn Fn()>, kids: Vec<AnyView>) -> AnyView {
        let on_key = on_activate.clone();
        view! {
            <div
                class=cls
                role="button"
                tabindex="0"
                on:click=move |e| {
                    e.stop_propagation();
                    on_activate();
                }
                on:keydown=move |e| {
                    let key = e.key();
                    if key == "Enter" || key == " " {
                        e.prevent_default();
                        e.stop_propagation();
                        on_key();
                    }
                }
            >{kids}</div>
        }
        .into_any()
    }

    pub fn week_col(
        cls: String,
        aria_label: String,
        on_click: Box<dyn Fn()>,
        kids: Vec<AnyView>,
    ) -> AnyView {
        let cb = std::rc::Rc::new(on_click);
        let cb_key = cb.clone();
        view! {
            <div
                class=cls
                role="group"
                tabindex="0"
                aria-label=aria_label
                on:click=move |_| cb()
                on:keydown=move |e| {
                    let key = e.key();
                    if key == "Enter" || key == " " {
                        if let (Some(tgt), Some(cur)) = (e.target(), e.current_target()) {
                            if tgt != cur {
                                return;
                            }
                        }
                        e.prevent_default();
                        cb_key();
                    }
                }
            >{kids}</div>
        }
        .into_any()
    }

    pub fn img_lazy(cls: &'static str, src: String) -> AnyView {
        sk::img(cls, src, String::new(), true)
    }

    pub fn aside_card(cls: &'static str, aria_label: &'static str, kids: Vec<AnyView>) -> AnyView {
        sk::aside_card(cls, aria_label, kids)
    }

    pub fn section(cls: &'static str, kids: Vec<AnyView>) -> AnyView {
        sk::section(cls, kids)
    }

    pub fn article(cls: &'static str, kids: Vec<AnyView>) -> AnyView {
        sk::article(cls, kids)
    }

    pub fn premieres_wrap(card_size: RwSignal<String>, kids: Vec<AnyView>) -> AnyView {
        view! {
            <div class="cal-premieres-wrap" data-card-size=move || card_size.get()>{kids}</div>
        }
        .into_any()
    }

    pub fn ext_link(cls: &'static str, href: String, label: &'static str) -> AnyView {
        sk::ext_link(cls, href, label)
    }

    pub fn radar_drawer(
        open: RwSignal<bool>,
        head_right: Vec<AnyView>,
        tabs: Vec<AnyView>,
        body: AnyView,
    ) -> AnyView {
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
                        <div class="flex wrap g-6">{head_right}</div>
                    </div>
                    <div class="subnav-bar p-8-20">
                        <div class="subnav-tabs" role="tablist" aria-label="Radar Ops tabs">{tabs}</div>
                    </div>
                    <div class="drawer-body">{body}</div>
                </aside>
            </div>
        }
        .into_any()
    }
}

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
        parts.push(crate::api::fmt_pre("Heat ", &(ev.heat_score)));
    }
    parts.join(" · ")
}

fn pill_tooltip(ev: &CalendarEvent) -> String {
    let mut parts = vec![ev.display_title.clone()];
    let meta = event_meta_line(ev);
    if !meta.is_empty() {
        parts.push(meta);
    }
    parts.push(crate::api::sbuf!(
        ev.status.symbol(),
        " ",
        ev.status.label()
    ));
    parts.join(" — ")
}

/// The poster in color when it is here, faded when it is still to come.
fn still(ev: &CalendarEvent) -> AnyView {
    let class = if ev.has_file { "still" } else { "still ghost" };
    let picture = ev.poster_url.clone().map(|url| {
        let failed = RwSignal::new(false);
        view! {
            <img src=url alt="" loading="lazy" decoding="async" hidden=move || failed.get()
                on:error=move |_| failed.set(true) />
        }
    });
    view! { <span class=class aria-hidden="true">{picture}</span> }.into_any()
}

/// Which part and when, or why it is not here although it is out.
fn release_line(ev: &CalendarEvent) -> String {
    let when = match ev.status {
        EventStatus::Missing => Some("not here yet"),
        _ => ev.local_hm.as_deref().or(ev.milestone_label.as_deref()),
    };
    match (ev.episode_code.as_deref(), when) {
        (Some(code), Some(when)) => format!("{code}, {when}"),
        (Some(code), None) => code.into(),
        (None, Some("not here yet")) => "Not here yet".into(),
        (None, Some(when)) => when.into(),
        (None, None) => String::new(),
    }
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
        let _ = on_action_busy.try_set(None);
        match res {
            Ok(_) => {
                app.toast("ok", ok_msg);
                app.trigger_refresh();
            }
            Err(e) => app.toast("danger", e.to_string()),
        }
    });
}

fn spawn_curate(
    app: AppState,
    dry_run: bool,
    drawer_busy: RwSignal<Option<String>>,
    curate_preview: RwSignal<Option<Value>>,
) {
    let key = if dry_run {
        "curate:dry"
    } else {
        "curate:apply"
    };
    drawer_busy.set(Some(key.to_string()));
    spawn_local(async move {
        let res = api_post("/api/v1/horizon/curate", json!({ "dry_run": dry_run })).await;
        let _ = drawer_busy.try_set(None);
        match res {
            Ok(val) => {
                let _ = curate_preview.try_set(Some(val));
                if dry_run {
                    app.toast("ok", "Curate dry-run complete");
                } else {
                    app.toast("ok", "Curate applied");
                    app.trigger_refresh();
                }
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
        actions.push(sk::btn_boxed(
            "btn xs",
            "Details".to_string(),
            false,
            Box::new(move || {
                app.detail_target.set(Some(DetailTarget {
                    item_id: cid_det.clone(),
                    initial_tab: "overview".to_string(),
                }));
            }),
        ));

        if !ev.has_file {
            let cid_src = cid.clone();
            let search_label = if let Some(code) = &ev.episode_code {
                crate::api::sbuf!(ev.display_title, " ", code)
            } else {
                ev.display_title.clone()
            };
            let search_query = search_label.clone();
            let node_id = ev.node_id.clone();
            let youtube_target = crate::state::YouTubeTarget::for_item(
                &ev.kind,
                node_id.is_some() && (ev.episode.is_some() || ev.episode_code.is_some()),
            );
            let prefer_youtube = crate::components::media_kind::youtube_network(&ev.network);
            actions.push(sk::btn_boxed(
                "btn xs primary",
                "Search".to_string(),
                false,
                Box::new(move || {
                    app.isearch_target.set(Some(ISearchTarget {
                        prefer_youtube,
                        youtube_target,
                        special_episode: false,
                        item_id: cid_src.clone(),
                        title: search_label.clone(),
                        query: search_query.clone(),
                        node_id: node_id.clone(),
                    }));
                }),
            ));
        }
    }

    if let Some(tid) = &ev.title_id {
        if !ev.in_library {
            let tid_track = tid.clone();
            let key_track = crate::api::fmt_pre("track:", &(tid_track));
            let key_track_cmp = key_track.clone();
            actions.push(sk::btn_dis_fn(
                "btn xs primary",
                "Track",
                Box::new(move || on_action_busy.get().as_deref() == Some(&key_track_cmp)),
                "",
                Box::new(move || {
                    let ep = crate::api::fmt_wrap(
                        "/api/v1/horizon/titles/",
                        &(url_encode(&tid_track)),
                        "/track",
                    );
                    spawn_horizon_post(
                        app,
                        ep,
                        json!({}),
                        key_track.clone(),
                        "Tracked title added to library",
                        on_action_busy,
                    );
                }),
            ));

            let tid_ign = tid.clone();
            let key_ign = crate::api::fmt_pre("ignore:", &(tid_ign));
            let key_ign_cmp = key_ign.clone();
            actions.push(sk::btn_dis_fn(
                "btn xs",
                "Ignore",
                Box::new(move || on_action_busy.get().as_deref() == Some(&key_ign_cmp)),
                "",
                Box::new(move || {
                    let ep = crate::api::fmt_wrap(
                        "/api/v1/horizon/titles/",
                        &(url_encode(&tid_ign)),
                        "/state",
                    );
                    spawn_horizon_post(
                        app,
                        ep,
                        json!({ "curation_state": "ignored" }),
                        key_ign.clone(),
                        "Horizon title ignored",
                        on_action_busy,
                    );
                }),
            ));
        }
    }

    actions
}

fn render_premiere_tag(tag: Option<&'static str>) -> AnyView {
    match tag {
        Some(t) => span_t("cal-pill-tag", t.to_string()),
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
    let width = crate::api::window()
        .inner_width()
        .ok()
        .and_then(|w| w.as_f64())
        .unwrap_or_default();
    let max_pills = if width >= 2400. {
        7
    } else if width >= 1750. {
        5
    } else if compact {
        4
    } else {
        3
    };

    let app = expect_context::<AppState>();
    let header_cells: Vec<AnyView> = headers
        .iter()
        .enumerate()
        .map(|(col_idx, dow)| {
            let cls = if is_weekend_col(col_idx, week_start) {
                "cal-dow weekend"
            } else {
                "cal-dow"
            };
            sv::div_aria(
                cls,
                "columnheader",
                String::new(),
                false,
                vec![sk::text(dow)],
            )
        })
        .collect();
    let mut grid_kids: Vec<AnyView> = vec![sv::grid_row(header_cells)];
    let mut week_cells: Vec<AnyView> = Vec::with_capacity(7);

    for d in grid_days {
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

        let aria_label = crate::api::sbuf!(
            d.month_name(),
            " ",
            d.day,
            ", ",
            d.year,
            ", ",
            count,
            " ",
            if count == 1 { "release" } else { "releases" }
        );

        let num_cls = if is_today {
            "cal-day-num today-badge"
        } else {
            "cal-day-num"
        };
        let month_tag = if d.day == 1 {
            span_t("cal-day-month-tag", d.month_short().to_string())
        } else {
            empty()
        };
        let count_badge = if count > 0 {
            span_t("cal-day-count", count.to_string())
        } else {
            empty()
        };

        let mut pill_kids: Vec<AnyView> = day_events
            .iter()
            .take(max_pills)
            .map(|ev| {
                let pill_cls = ev.status.pill_class().to_string();
                let tip = pill_tooltip(ev);
                sv::div_dyn_safe_title(
                    app,
                    pill_cls,
                    tip,
                    vec![
                        still(ev),
                        sk::span_kids(
                            "cal-pill-text",
                            vec![
                                span_t("cal-pill-title sensitive-text", ev.display_title.clone()),
                                span_t("cal-pill-code", release_line(ev)),
                                render_premiere_tag(ev.premiere_tag),
                            ],
                        ),
                    ],
                )
            })
            .collect();

        if count > max_pills {
            pill_kids.push(div_t(
                "cal-more",
                crate::api::fmt_wrap("+", &(count - max_pills), " more"),
            ));
        }

        let dots: Vec<AnyView> = day_events
            .iter()
            .take(5)
            .map(|ev| span_t(ev.status.dot_class(), String::new()))
            .collect();

        let select_cb = on_select.clone();
        let aria_selected = if is_selected { "true" } else { "false" };
        let aria_current = is_today.then_some("date");

        week_cells.push(sv::gridcell_btn(
            cls,
            aria_selected,
            aria_current,
            aria_label,
            Box::new(move || select_cb(d)),
            vec![
                el(
                    "cal-cell-head",
                    vec![
                        sk::span_kids(num_cls, vec![month_tag, span_t("", d.day.to_string())]),
                        count_badge,
                    ],
                ),
                el("cal-cell-pills", pill_kids),
                sv::div_aria("cal-cell-dots", "", String::new(), true, dots),
            ],
        ));
        if week_cells.len() == 7 {
            grid_kids.push(sv::grid_row(std::mem::take(&mut week_cells)));
        }
    }
    if !week_cells.is_empty() {
        grid_kids.push(sv::grid_row(week_cells));
    }

    let grid_label = crate::api::sbuf!(anchor.month_name(), " ", anchor.year, " calendar");
    sv::div_aria("cal-grid", "grid", grid_label, false, grid_kids)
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
                span_t("cal-day-count", count.to_string())
            } else {
                empty()
            };

            let body_views: Vec<AnyView> = if day_events.is_empty() {
                vec![div_t("cal-week-empty", "No releases".to_string())]
            } else {
                day_events
                    .iter()
                    .map(|ev| {
                        let card_cls =
                            crate::api::fmt_pre("cal-week-card ", &(ev.status.css_modifier()));
                        let time_or_ms = ev
                            .local_hm
                            .clone()
                            .or_else(|| ev.milestone_label.clone())
                            .unwrap_or_default();
                        let time_view = if !time_or_ms.is_empty() {
                            span_t("mono fs-11 fg-3", time_or_ms)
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
                            div_t("cal-week-card-meta sensitive-text", meta_str)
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
                            span_t("trunc", net_str)
                        } else {
                            empty()
                        };

                        let badge_cls = crate::api::fmt_pre("badge ", &(ev.status.badge_tone()));
                        let status_text =
                            crate::api::sbuf!(ev.status.symbol(), " ", ev.status.label());
                        let ico = media_icon_kind(&ev.kind);

                        let sel_cb = on_select.clone();
                        let detail_cb = on_open_detail.clone();
                        let cid_opt = ev.catalog_item_id.clone();
                        let on_act: Arc<dyn Fn()> = Arc::new(move || {
                            sel_cb(d);
                            if let Some(cid) = &cid_opt {
                                detail_cb(cid.clone());
                            }
                        });

                        sv::week_card(
                            card_cls,
                            on_act,
                            vec![
                                el(
                                    "row g-4",
                                    vec![
                                        sk::span_kids(
                                            "flex g-4 mw-0",
                                            vec![sk::icon(ico, 12), time_view],
                                        ),
                                        render_premiere_tag(ev.premiere_tag),
                                    ],
                                ),
                                div_t(
                                    "cal-week-card-title sensitive-text",
                                    ev.display_title.clone(),
                                ),
                                meta_view,
                                el(
                                    "cal-week-card-foot",
                                    vec![net_view, sv::span_dyn(badge_cls, false, status_text)],
                                ),
                            ],
                        )
                    })
                    .collect()
            };

            let sel_col = on_select.clone();
            let col_label = crate::api::sbuf!(d.weekday_full(), " ", d.month_short(), " ", d.day);
            sv::week_col(
                cls,
                col_label,
                Box::new(move || sel_col(d)),
                vec![
                    el(
                        "cal-week-col-head",
                        vec![
                            div_t(
                                "cal-week-col-dow",
                                crate::api::sbuf!(d.weekday_short(), " · ", d.month_short()),
                            ),
                            el(
                                "flex g-6",
                                vec![span_t("cal-week-col-num", d.day.to_string()), count_view],
                            ),
                        ],
                    ),
                    el("cal-week-col-body", body_views),
                ],
            )
        })
        .collect();

    el("cal-week-grid", cols)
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

    let full_date = crate::api::sbuf!(
        selected_day.weekday_full(),
        ", ",
        selected_day.month_short(),
        " ",
        selected_day.day,
        ", ",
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

    let mut summary_chips: Vec<AnyView> = vec![span_t(
        "badge mono",
        crate::api::sbuf!(total, " ", if total == 1 { "release" } else { "releases" }),
    )];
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
            summary_chips.push(status_badge(
                st.badge_tone(),
                crate::api::sbuf!(c, " ", st.label()),
            ));
        }
    }

    let body_view = if day_events.is_empty() {
        let jump_btn = match first_upcoming_day {
            Some(next_d) => {
                let cb = on_jump_day.clone();
                let lbl = crate::api::sbuf!(
                    "Jump to next release (",
                    next_d.month_short(),
                    " ",
                    next_d.day,
                    ") →"
                );
                el(
                    "mt-8",
                    vec![sk::btn_s("btn sm primary", lbl, move || cb(next_d))],
                )
            }
            None => empty(),
        };
        el(
            "empty-state p-24-14",
            vec![
                sk::icon(IconKind::Schedule, 20),
                div_t("fw-600 fg-1", "No releases on this day".to_string()),
                div_t(
                    "field-hint",
                    "Select another day in the calendar or adjust filters.".to_string(),
                ),
                jump_btn,
            ],
        )
    } else {
        let items: Vec<AnyView> = day_events
            .iter()
            .map(|ev| {
                let item_cls = crate::api::fmt_pre("cal-insp-item ", &(ev.status.css_modifier()));
                let thumb_view = match &ev.poster_url {
                    Some(url) => sv::img_lazy("cal-insp-thumb sensitive-text", url.clone()),
                    None => empty(),
                };
                let ico = media_icon_kind(&ev.kind);
                let meta_line = event_meta_line(ev);
                let actions = render_event_actions(app, ev, on_action_busy);

                let mut kids = vec![el(
                    "cal-insp-item-top",
                    vec![
                        thumb_view,
                        el(
                            "cal-insp-title",
                            vec![sk::span_kids(
                                "flex wrap g-5",
                                vec![
                                    sk::icon(ico, 14),
                                    sensitive(ev.display_title.clone()),
                                    render_premiere_tag(ev.premiere_tag),
                                ],
                            )],
                        ),
                        status_badge(ev.status.badge_tone(), ev.status.label().to_string()),
                    ],
                )];
                if !meta_line.is_empty() {
                    kids.push(div_t("cal-insp-meta sensitive-text", meta_line));
                }
                if !ev.overview.is_empty() {
                    kids.push(div_t(
                        "cal-insp-overview sensitive-text",
                        ev.overview.clone(),
                    ));
                }
                if !actions.is_empty() {
                    kids.push(el("cal-insp-actions", actions));
                }
                sv::div_dyn(item_cls, String::new(), kids)
            })
            .collect();
        el("cal-insp-list", items)
    };

    sv::aside_card(
        "card cal-inspector",
        "Day Inspector",
        vec![
            el(
                "cal-insp-head",
                vec![
                    div_t("cal-insp-date", full_date),
                    status_badge(rel_tone, rel_label),
                    el("cal-insp-summary", summary_chips),
                ],
            ),
            body_view,
        ],
    )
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
    let count_lbl = crate::api::sbuf!(
        items.len(),
        " ",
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

    let mut kids = vec![el(
        "cal-agenda-day-head",
        vec![
            sk::span_kids("flex wrap g-8", vec![span_t("", header_title), rel_view]),
            span_t("badge mono", count_lbl),
        ],
    )];

    for ev in &items {
        let time_str = ev.local_hm.clone().unwrap_or_else(|| "All day".to_string());
        let ico = media_icon_kind(&ev.kind);
        let kind_lbl = if ev.kind.eq_ignore_ascii_case("movie") {
            "Movie"
        } else {
            "TV"
        };
        let code_view = match &ev.episode_code {
            Some(code) => span_t("badge mono", code.clone()),
            None => empty(),
        };
        let meta_line = event_meta_line(ev);
        let sub_view = if !meta_line.is_empty() {
            div_t("cal-agenda-sub sensitive-text", meta_line)
        } else {
            empty()
        };
        kids.push(el(
            "cal-agenda-row",
            vec![
                div_t("cal-agenda-time", time_str),
                el(
                    "cal-agenda-kind",
                    vec![sk::icon(ico, 14), span_t("", kind_lbl.to_string())],
                ),
                el(
                    "cal-agenda-main",
                    vec![
                        el(
                            "cal-agenda-title flex wrap g-6",
                            vec![
                                sensitive(ev.display_title.clone()),
                                code_view,
                                render_premiere_tag(ev.premiere_tag),
                            ],
                        ),
                        sub_view,
                    ],
                ),
                status_badge(ev.status.badge_tone(), ev.status.label().to_string()),
                el(
                    "cal-agenda-actions",
                    render_event_actions(app, ev, on_action_busy),
                ),
            ],
        ));
    }

    sv::section(day_cls, kids)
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
            let title = crate::api::sbuf!(
                d.weekday_full(),
                ", ",
                d.month_short(),
                " ",
                d.day,
                ", ",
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

    el("cal-agenda-list", blocks)
}

fn filter_premiere_bucket(
    items: &[CalendarEvent],
    kind: KindFilter,
    query: &str,
) -> Vec<CalendarEvent> {
    let q = query.trim().to_ascii_lowercase();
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
            ev.display_title.to_ascii_lowercase().contains(&q)
                || ev.network.to_ascii_lowercase().contains(&q)
                || ev.overview.to_ascii_lowercase().contains(&q)
                || ev
                    .episode_title
                    .as_deref()
                    .is_some_and(|t| t.to_ascii_lowercase().contains(&q))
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
                Some(url) => sv::img_lazy("cal-premiere-poster sensitive-text", url.clone()),
                None => el("cal-premiere-poster", vec![sk::icon(ico, 20)]),
            };

            let date_lbl = ev
                .date
                .map(|d| crate::api::sbuf!(d.month_short(), " ", d.day))
                .unwrap_or_else(|| "TBD".to_string());
            let mut meta = vec![span_t("badge mono", date_lbl)];
            if ev.heat_score > 0 {
                meta.push(status_badge(
                    "violet",
                    crate::api::fmt_pre("Heat ", &(ev.heat_score)),
                ));
            }
            if !ev.network.is_empty() {
                meta.push(span_t("badge", ev.network.clone()));
            } else if ev.is_streaming {
                meta.push(span_t("badge info", "Streaming".to_string()));
            }
            if let Some(r) = ev.rating.filter(|&v| v > 0.0) {
                meta.push(span_t(
                    "badge mono",
                    crate::api::fmt_pre("★ ", &(fmt_fixed1(r))),
                ));
            }
            let overview_view = if !ev.overview.is_empty() {
                div_t("cal-premiere-overview sensitive-text", ev.overview.clone())
            } else {
                empty()
            };

            sv::article(
                "cal-premiere-card",
                vec![
                    poster_view,
                    el(
                        "cal-premiere-body",
                        vec![
                            el(
                                "cal-premiere-title flex wrap g-6",
                                vec![
                                    sensitive(ev.display_title.clone()),
                                    render_premiere_tag(ev.premiere_tag),
                                ],
                            ),
                            el("cal-premiere-meta", meta),
                            overview_view,
                            el(
                                "cal-premiere-actions",
                                render_event_actions(app, ev, on_action_busy),
                            ),
                        ],
                    ),
                ],
            )
        })
        .collect();

    sv::section(
        "cal-premieres-section",
        vec![
            el(
                "cal-premieres-head",
                vec![
                    sk::h3_t("m-0 fs-15", heading.to_string()),
                    span_t("badge mono", count.to_string()),
                ],
            ),
            el("cal-premieres-grid", cards),
        ],
    )
}

pub struct PremieresFilterOpts<'a> {
    pub kind: KindFilter,
    pub premiere_filter: PremiereFilter,
    pub card_size: RwSignal<String>,
    pub query: &'a str,
}

/// The new, returning and film premieres the page lists under these filters.
pub fn shown_premieres(
    all: &PremieresGroups,
    kind: KindFilter,
    only: PremiereFilter,
    query: &str,
) -> [Vec<CalendarEvent>; 3] {
    let pick = |on: bool, items: &[CalendarEvent]| {
        if on {
            filter_premiere_bucket(items, kind, query)
        } else {
            Vec::new()
        }
    };
    [
        pick(only != PremiereFilter::Returning, &all.new_tv),
        pick(only != PremiereFilter::SeriesPremieres, &all.returning_tv),
        pick(only == PremiereFilter::All, &all.movies),
    ]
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
    let [new_tv, returning_tv, movies] = shown_premieres(premieres, kind, premiere_filter, query);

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

    let month_heading = crate::api::sbuf!(anchor.month_name(), " ", anchor.year, " Premieres");
    sv::premieres_wrap(
        card_size,
        vec![
            el(
                "row",
                vec![
                    el(
                        "flex wrap g-8",
                        vec![
                            div_t("card-title", month_heading),
                            span_t(
                                "field-hint",
                                "Horizon tracked premieres by category".to_string(),
                            ),
                        ],
                    ),
                    el(
                        "flex g-6",
                        vec![
                            span_t("field-hint fw-600", "Card Size".to_string()),
                            size_ctl,
                        ],
                    ),
                ],
            ),
            body,
        ],
    )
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
        crate::api::sbuf!(
            "Curator ",
            mode_lbl,
            ": processed ",
            processed,
            ", applied ",
            applied,
            ", deferred ",
            deferred,
            ", rejected ",
            rejected
        )
    } else {
        crate::api::sbuf!(
            "Curator ",
            mode_lbl,
            " (",
            backend,
            "): processed ",
            processed,
            ", applied ",
            applied,
            ", deferred ",
            deferred,
            ", rejected ",
            rejected
        )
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
                        Some(crate::api::sbuf!(kind, " — ", reason))
                    }
                })
                .unwrap_or_default();
            let detail = if !err.is_empty() {
                crate::api::fmt_pre("error: ", &(err))
            } else {
                dec
            };
            let mut row_kids = vec![
                span_t("mono sensitive-text", cid.to_string()),
                span_t("badge info", outcome.to_string()),
            ];
            if !detail.is_empty() {
                row_kids.push(span_t("field-hint trunc sensitive-text", detail));
            }
            el("row fs-12 g-8", row_kids)
        })
        .collect();

    let mut stack = vec![sk::strong_t(header_line)];
    if !item_rows.is_empty() {
        stack.push(el("stack g-4", item_rows));
    }
    stack.push(sk::raw_json(report, "Inspect curate report JSON"));

    sk::el_role(
        "banner info",
        "status",
        String::new(),
        false,
        vec![
            el("stack f-1 mw-0 g-6", stack),
            sk::btn_boxed(
                "btn xs",
                "Clear".to_string(),
                false,
                Box::new(move || curate_preview.set(None)),
            ),
        ],
    )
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
        Some(url) => sv::img_lazy("radar-card-poster sensitive-text", url.clone()),
        None => el("radar-card-poster empty", vec![sk::icon(ico, 20)]),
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
        meta.push(span_t(
            "badge mono",
            crate::api::fmt_pre("★ ", &(fmt_fixed1(r))),
        ));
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
        meta.push(status_badge(
            "violet",
            crate::api::fmt_pre("Heat ", &(ev.heat_score)),
        ));
    }

    let links: Vec<AnyView> = ev
        .external_links()
        .into_iter()
        .map(|(lbl, href)| sv::ext_link("radar-ext-link", href, lbl))
        .collect();
    let actions = render_event_actions(app, &ev, drawer_busy);

    let mut body_kids = vec![el(
        "radar-card-head",
        vec![
            el(
                "flex wrap g-6 mw-0",
                vec![
                    sk::strong_cls("sensitive-text", ev.display_title.clone()),
                    type_badge,
                ],
            ),
            status_chip,
        ],
    )];
    if !meta.is_empty() {
        body_kids.push(el("radar-card-meta", meta));
    }
    if !ev.overview.is_empty() {
        body_kids.push(div_t(
            "radar-card-overview sensitive-text",
            ev.overview.clone(),
        ));
    }
    if !links.is_empty() {
        body_kids.push(el("radar-card-links", links));
    }
    if !actions.is_empty() {
        body_kids.push(el("radar-card-actions", actions));
    }

    sv::article(
        "card radar-card",
        vec![
            el(
                "radar-card-main",
                vec![poster, el("radar-card-body", body_kids)],
            ),
            sk::raw_json(it, "Inspect raw JSON"),
        ],
    )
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

    sk::show_if_boxed(
        Box::new(move || open.get()),
        Box::new(move || {
            let today = super::model::local_today();

            let curate_dry_btn = sk::btn_busy_dis(
                "btn sm",
                "Curate Dry",
                "Running Dry...",
                Box::new(move || drawer_busy.get().as_deref() == Some("curate:dry")),
                Box::new(move || drawer_busy.get().is_some()),
                Box::new(move || spawn_curate(app, true, drawer_busy, curate_preview)),
            );

            let curate_apply_btn = sk::btn_busy_dis(
                "btn sm primary",
                "Curate Apply",
                "Applying...",
                Box::new(move || drawer_busy.get().as_deref() == Some("curate:apply")),
                Box::new(move || {
                    drawer_busy.get().is_some()
                        || curate_preview
                            .get()
                            .is_none_or(|v| !b_field(&v, &["dry_run"]))
                }),
                Box::new(move || {
                    let Some(prev) = curate_preview.get_untracked() else {
                        app.toast("warn", "Run Curate Dry before applying.");
                        return;
                    };
                    if !b_field(&prev, &["dry_run"]) {
                        app.toast("warn", "Run Curate Dry before applying.");
                        return;
                    }
                    let count = arr_field(&prev, &["items", "decisions", "actions"]).len();
                    app.danger_confirm.set(Some(crate::state::DangerConfirmReq {
                        title: "Apply Horizon curation?".to_string(),
                        subtitle: "POST /api/v1/horizon/curate (dry_run: false)".to_string(),
                        blast_summary: format!("Applies the previewed curation plan ({count} item(s) in report) to live Horizon state."),
                        confirm_label: "Apply Curation".to_string(),
                        ack_label: Some("I have reviewed the dry-run curation preview above.".to_string()),
                        endpoint: "/api/v1/horizon/curate".to_string(),
                        method: "POST".to_string(),
                        payload: json!({ "dry_run": false }),
                        on_done_msg: "Curate applied".to_string(),
                    }));
                }),
            );

            let close_btn = sk::btn_boxed(
                "btn sm",
                "Close".to_string(),
                false,
                Box::new(move || open.set(false)),
            );

            let recent_tab_btn = view! {
                <button
                    type="button"
                    role="tab"
                    aria-selected=move || if tab.get() != "conflicts" { "true" } else { "false" }
                    class=move || if tab.get() != "conflicts" { "subnav-tab active" } else { "subnav-tab" }
                    on:click=move |_| tab.set("recent".to_string())
                >{move || crate::api::fmt_wrap("Recent Additions (", &(recent.with(Vec::len)), ")")}</button>
            }
            .into_any();
            let conflicts_tab_btn = view! {
                <button
                    type="button"
                    role="tab"
                    aria-selected=move || if tab.get() == "conflicts" { "true" } else { "false" }
                    class=move || if tab.get() == "conflicts" { "subnav-tab active" } else { "subnav-tab" }
                    on:click=move |_| tab.set("conflicts".to_string())
                >{move || crate::api::fmt_wrap("Conflicts (", &(conflicts.with(Vec::len)), ")")}</button>
            }
            .into_any();

            let body_content = sk::dyn_v_boxed(Box::new(move || {
                let preview_banner = render_curate_preview_banner(curate_preview);
                if tab.get() == "conflicts" {
                    let list = conflicts.get();
                    if list.is_empty() {
                        return el(
                            "stack",
                            vec![
                                preview_banner,
                                empty_state(
                                    "No open conflicts",
                                    "Horizon reconciliation has no pending conflicts.",
                                ),
                            ],
                        );
                    }
                    let mut stack = vec![preview_banner];
                    for it in list {
                        let cid = s_field(&it, &["id"]).to_string();
                        let summary = s_field(&it, &["summary", "title", "reason"]).to_string();
                        let kind = s_field(&it, &["conflict_kind", "kind"]).to_string();
                        let status = s_field(&it, &["status"]).to_string();
                        let obs_count = arr_field(&it, &["observation_ids"]).len();
                        let cand_count = arr_field(&it, &["candidate_title_ids"]).len();
                        let busy_key = crate::api::fmt_pre("dismiss:", &(cid));
                        let busy_cmp = busy_key.clone();
                        let cid_act = cid.clone();

                        let sum_del = if summary.is_empty() {
                            "Horizon Conflict".to_string()
                        } else {
                            summary.clone()
                        };
                        let dismiss_btn = if !cid.is_empty() {
                            let busy_cmp_outer = busy_cmp.clone();
                            sk::btn_aria_boxed(
                                "btn sm",
                                "Dismiss".to_string(),
                                format!("Dismiss conflict {sum_del}"),
                                String::new(),
                                drawer_busy.get_untracked().as_deref() == Some(&busy_cmp_outer),
                                Box::new(move || {
                                    let id_d = cid_act.clone();
                                    let ep = crate::api::fmt_wrap(
                                        "/api/v1/horizon/conflicts/",
                                        &(url_encode(&id_d)),
                                        "/resolve",
                                    );
                                    app.danger_confirm.set(Some(crate::state::DangerConfirmReq {
                                        title: "Dismiss Horizon conflict?".to_string(),
                                        subtitle: sum_del.clone(),
                                        blast_summary: "Marks this reconciliation conflict dismissed so it no longer appears in the open queue.".to_string(),
                                        confirm_label: "Dismiss Conflict".to_string(),
                                        ack_label: Some("I want to dismiss this Horizon conflict.".to_string()),
                                        endpoint: ep,
                                        method: "POST".to_string(),
                                        payload: json!({ "decision": "dismiss" }),
                                        on_done_msg: "Conflict dismissed".to_string(),
                                    }));
                                }),
                            )
                        } else {
                            empty()
                        };

                        let mut badges = Vec::new();
                        if !kind.is_empty() {
                            badges.push(status_badge("warn", kind));
                        }
                        if !status.is_empty() {
                            badges.push(status_badge("info", status));
                        }

                        stack.push(el(
                            "card",
                            vec![
                                el(
                                    "row",
                                    vec![
                                        sk::strong_cls(
                                            "sensitive-text",
                                            if summary.is_empty() {
                                                "Horizon Conflict".to_string()
                                            } else {
                                                summary
                                            },
                                        ),
                                        el("flex wrap g-6", badges),
                                    ],
                                ),
                                el(
                                    "row",
                                    vec![
                                        span_t(
                                            "field-hint",
                                            crate::api::sbuf!(
                                                obs_count,
                                                " observation(s) · ",
                                                cand_count,
                                                " candidate title(s)"
                                            ),
                                        ),
                                        dismiss_btn,
                                    ],
                                ),
                                sk::raw_json(it, "Inspect raw JSON"),
                            ],
                        ));
                    }
                    el("stack", stack)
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
                            let ev =
                                parse_calendar_event(&it, today, !b_field(&it, &["in_library"]));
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
                    el(
                        "stack",
                        vec![preview_banner, el("row", vec![filter_bar]), body],
                    )
                }
            }));

            sv::radar_drawer(
                open,
                vec![curate_dry_btn, curate_apply_btn, close_btn],
                vec![recent_tab_btn, conflicts_tab_btn],
                body_content,
            )
        }),
    )
}
