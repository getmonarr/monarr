use super::model::{
    compute_language_summary, compute_source_facets, filter_premiere_list,
    group_premieres_by_language, group_premieres_by_source, is_weekend_col, month_grid_days,
    muted_keys, normalize_card_size, parse_calendar_event, sort_day_events, sort_premiere_events,
    week_days, weekday_headers, CalDate, CalendarEvent, EventStatus, LanguageFilter,
    PremiereCategory, PremiereSort, PremieresGroups, SourceFacet, WeekStart,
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
use std::collections::{BTreeMap, BTreeSet};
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

    #[inline(never)]
    pub fn btn_pressed(
        cls: &'static str,
        active_cls: &'static str,
        pressed: bool,
        label: String,
        on_click: Box<dyn Fn()>,
    ) -> AnyView {
        let c = if pressed { active_cls } else { cls };
        let p = if pressed { "true" } else { "false" };
        view! {
            <button type="button" class=c aria-pressed=p on:click=move |_| on_click()>{label}</button>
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
                    aria-label="Review discoveries"
                    on:click=move |ev| ev.stop_propagation()
                >
                    <div class="drawer-head">
                        <div>
                            <h3>"Review discoveries"</h3>
                            <div class="card-sub">"Review new releases and resolve differences between sources."</div>
                        </div>
                        <div class="flex wrap g-6">{head_right}</div>
                    </div>
                    <div class="subnav-bar p-8-20">
                        <div class="subnav-tabs" role="tablist" aria-label="Discovery views">{tabs}</div>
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
        let failed = crate::components::dom::sig_bool(false);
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
    curate_preview.set(None);
    drawer_busy.set(Some(key.to_string()));
    spawn_local(async move {
        let res = api_post("/api/v1/horizon/curate", json!({ "dry_run": dry_run })).await;
        let _ = drawer_busy.try_set(None);
        match res {
            Ok(val) => {
                let _ = curate_preview.try_set(Some(val));
                if dry_run {
                    app.toast("ok", "Conflict preview ready");
                } else {
                    app.toast("ok", "Automatic conflict check finished");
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
                "Find releases".to_string(),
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
                "Add and monitor",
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
                        "Title is in your library. Check monitoring in its details.",
                        on_action_busy,
                    );
                }),
            ));

            actions.push(crate::components::dom::span_t(
                "field-hint",
                "Monitoring can download matching releases automatically.".into(),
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
                crate::components::dom::el2(
                    "cal-cell-head",
                    sk::span_kids(num_cls, vec![month_tag, span_t("", d.day.to_string())]),
                    count_badge,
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
                vec![crate::components::dom::div_s(
                    "cal-week-empty",
                    "No releases",
                )]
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
                                crate::components::dom::el2(
                                    "row g-4",
                                    sk::span_kids(
                                        "flex g-4 mw-0",
                                        vec![sk::icon(ico, 12), time_view],
                                    ),
                                    render_premiere_tag(ev.premiere_tag),
                                ),
                                div_t(
                                    "cal-week-card-title sensitive-text",
                                    ev.display_title.clone(),
                                ),
                                meta_view,
                                crate::components::dom::el2(
                                    "cal-week-card-foot",
                                    net_view,
                                    sv::span_dyn(badge_cls, false, status_text),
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
                    crate::components::dom::el2(
                        "cal-week-col-head",
                        div_t(
                            "cal-week-col-dow",
                            crate::api::sbuf!(d.weekday_short(), " · ", d.month_short()),
                        ),
                        crate::components::dom::el2(
                            "flex g-6",
                            span_t("cal-week-col-num", d.day.to_string()),
                            count_view,
                        ),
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
                crate::components::dom::el1(
                    "mt-8",
                    sk::btn_s("btn sm primary", lbl, move || cb(next_d)),
                )
            }
            None => empty(),
        };
        crate::components::dom::el4(
            "empty-state p-24-14",
            sk::icon(IconKind::Schedule, 20),
            crate::components::dom::div_s("fw-600 fg-1", "No releases on this day"),
            crate::components::dom::div_s(
                "field-hint",
                "Select another day in the calendar or adjust filters.",
            ),
            jump_btn,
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

                let mut kids = vec![crate::components::dom::el3(
                    "cal-insp-item-top",
                    thumb_view,
                    crate::components::dom::el1(
                        "cal-insp-title",
                        sk::span_kids(
                            "flex wrap g-5",
                            vec![
                                sk::icon(ico, 14),
                                sensitive(ev.display_title.clone()),
                                render_premiere_tag(ev.premiere_tag),
                            ],
                        ),
                    ),
                    status_badge(ev.status.badge_tone(), ev.status.label().to_string()),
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
            crate::components::dom::el3(
                "cal-insp-head",
                div_t("cal-insp-date", full_date),
                status_badge(rel_tone, rel_label),
                el("cal-insp-summary", summary_chips),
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

    let mut kids = vec![crate::components::dom::el2(
        "cal-agenda-day-head",
        sk::span_kids("flex wrap g-8", vec![span_t("", header_title), rel_view]),
        span_t("badge mono", count_lbl),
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
                crate::components::dom::el2(
                    "cal-agenda-kind",
                    sk::icon(ico, 14),
                    span_t("", kind_lbl.to_string()),
                ),
                crate::components::dom::el2(
                    "cal-agenda-main",
                    crate::components::dom::el3(
                        "cal-agenda-title flex wrap g-6",
                        sensitive(ev.display_title.clone()),
                        code_view,
                        render_premiere_tag(ev.premiere_tag),
                    ),
                    sub_view,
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
            "Choose a different date or check the calendar filters. Releases from titles you follow appear here.",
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

#[derive(Clone)]
pub struct PremieresViewState {
    pub cat: RwSignal<String>,
    pub sort: RwSignal<String>,
    pub lang: RwSignal<String>,
    pub focused_source: RwSignal<String>,
    pub muted_sources: RwSignal<Vec<String>>,
    pub sources_pop_open: RwSignal<bool>,
    pub sources_pop_tab: RwSignal<bool>,
    pub source_pop_query: RwSignal<String>,
    pub card_size: RwSignal<String>,
    pub query: RwSignal<String>,
    pub sync_busy: RwSignal<bool>,
    pub on_sync: Arc<dyn Fn() + Send + Sync>,
}

const MAX_RIBBON_SOURCES: usize = 14;
const MAX_ACTIVE_MUTED_CHIPS: usize = 6;

pub fn premiere_bucket_all(all: &PremieresGroups) -> Vec<CalendarEvent> {
    let mut out = Vec::with_capacity(all.new_tv.len() + all.returning_tv.len() + all.movies.len());
    out.extend(all.new_tv.iter().cloned());
    out.extend(all.returning_tv.iter().cloned());
    out.extend(all.movies.iter().cloned());
    out
}

fn category_items(all: &PremieresGroups, cat: PremiereCategory) -> Vec<CalendarEvent> {
    match cat {
        PremiereCategory::All => premiere_bucket_all(all),
        PremiereCategory::NewTv => all.new_tv.clone(),
        PremiereCategory::Returning => all.returning_tv.clone(),
        PremiereCategory::Movies => all.movies.clone(),
    }
}

pub fn visible_premieres(
    all: &PremieresGroups,
    cat: PremiereCategory,
    lang: &LanguageFilter,
    focused_source: &str,
    muted: &BTreeSet<String>,
    query: &str,
    sort: PremiereSort,
) -> Vec<CalendarEvent> {
    let mut items = filter_premiere_list(
        &category_items(all, cat),
        lang,
        focused_source,
        muted,
        query,
    );
    sort_premiere_events(&mut items, sort);
    items
}

fn mute_source_label(app: AppState, st: &PremieresViewState, label: &str) {
    let clean = label.trim();
    if clean.is_empty() {
        return;
    }
    let key = clean.to_ascii_lowercase();
    st.muted_sources.update(|list| {
        if !list.iter().any(|x| x.to_ascii_lowercase() == key) {
            list.push(clean.to_string());
            list.sort_by_key(|a| a.to_ascii_lowercase());
        }
    });
    if st
        .focused_source
        .get_untracked()
        .trim()
        .to_ascii_lowercase()
        == key
    {
        st.focused_source.set(String::new());
    }
    app.toast(
        "ok",
        crate::api::fmt_wrap(
            "Muted ",
            clean,
            ". Unhide it anytime in the hidden strip or Sources.",
        ),
    );
}

fn unmute_source_label(st: &PremieresViewState, label: &str) {
    let key = label.trim().to_ascii_lowercase();
    st.muted_sources
        .update(|list| list.retain(|x| x.to_ascii_lowercase() != key));
}

fn toggle_focus_source(st: &PremieresViewState, label: &str) {
    let key = label.trim().to_ascii_lowercase();
    let cur = st
        .focused_source
        .get_untracked()
        .trim()
        .to_ascii_lowercase();
    if cur == key {
        st.focused_source.set(String::new());
    } else {
        st.focused_source.set(label.trim().to_string());
    }
}

fn lang_filter_code(lang_label: &str) -> String {
    if lang_label == "Untagged" {
        "untagged".to_string()
    } else if lang_label.eq_ignore_ascii_case("English") {
        "en".to_string()
    } else {
        crate::api::fmt_pre("lang:", lang_label)
    }
}

fn toggle_focus_language(st: &PremieresViewState, lang_label: &str) {
    let target = lang_filter_code(lang_label);
    if st.lang.get_untracked().eq_ignore_ascii_case(&target) {
        st.lang.set("all".to_string());
    } else {
        st.lang.set(target);
    }
}

fn category_tag_label(ev: &CalendarEvent) -> &'static str {
    if ev.kind.eq_ignore_ascii_case("movie") {
        "Movie"
    } else if ev.is_season_premiere() {
        "Returning"
    } else {
        "New TV"
    }
}

#[inline(never)]
fn render_premiere_poster(ev: &CalendarEvent) -> AnyView {
    let ico = media_icon_kind(&ev.kind);
    match &ev.poster_url {
        Some(url) => {
            let broken = sk::sig_bool(false);
            let src = url.clone();
            view! {
                <span class="cal-premiere-poster-slot">
                    {move || if broken.get() {
                        crate::components::dom::el1("cal-premiere-poster", sk::icon(ico, 20))
                    } else {
                        view! {
                            <img
                                class="cal-premiere-poster sensitive-text"
                                src=src.clone()
                                alt=""
                                loading="lazy"
                                decoding="async"
                                on:error=move |_| broken.set(true)
                            />
                        }.into_any()
                    }}
                </span>
            }
            .into_any()
        }
        None => crate::components::dom::el1("cal-premiere-poster", sk::icon(ico, 20)),
    }
}

#[inline(never)]
fn render_premiere_card(
    app: AppState,
    ev: &CalendarEvent,
    st: &PremieresViewState,
    show_cat_tag: bool,
    focused_key: &str,
    hide_lang_tag: bool,
    on_action_busy: RwSignal<Option<String>>,
) -> AnyView {
    let poster_view = render_premiere_poster(ev);
    let src_label = ev.source_label().to_string();
    let src_key = ev.source_key();
    let src_for_click = src_label.clone();
    let st_focus = st.clone();

    let src_chip = sv::btn_pressed(
        "prem-src-chip",
        "prem-src-chip active",
        src_key == focused_key,
        src_label,
        Box::new(move || toggle_focus_source(&st_focus, &src_for_click)),
    );

    let mut kicker_kids: Vec<AnyView> = vec![src_chip];
    if !hide_lang_tag && !ev.language.is_empty() && st.lang.with_untracked(|s| s != "en") {
        kicker_kids.push(span_t("prem-lang-tag", ev.language.clone()));
    }
    let date_lbl = ev
        .date
        .map(|d| crate::api::sbuf!(d.month_short(), " ", d.day))
        .unwrap_or_else(|| "TBD".to_string());
    kicker_kids.push(span_t("prem-date", date_lbl));
    if show_cat_tag {
        kicker_kids.push(span_t(
            "badge prem-cat-tag",
            category_tag_label(ev).to_string(),
        ));
    } else if ev.premiere_tag == Some("FIN") {
        kicker_kids.push(render_premiere_tag(ev.premiere_tag));
    }

    let mut metrics: Vec<AnyView> = Vec::new();
    if ev.heat_score > 0 {
        let cls = if ev.heat_score >= 75 {
            "prem-metric prem-heat-hi"
        } else {
            "prem-metric"
        };
        metrics.push(span_t(cls, crate::api::fmt_pre("Heat ", &ev.heat_score)));
    }
    if let Some(r) = ev.rating.filter(|&v| v.is_finite() && v > 0.0) {
        metrics.push(span_t(
            "prem-metric",
            crate::api::fmt_pre("★ ", &fmt_fixed1(r)),
        ));
    }
    if !ev.genre.is_empty() {
        let short_genre = ev
            .genre
            .split([',', '/'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .take(2)
            .collect::<Vec<_>>()
            .join(" / ");
        if !short_genre.is_empty() {
            metrics.push(span_t("prem-metric trunc", short_genre));
        }
    }
    let metrics_view = if metrics.is_empty() {
        empty()
    } else {
        el("prem-metrics", metrics)
    };

    let overview_view = if !ev.overview.is_empty() {
        div_t("cal-premiere-overview sensitive-text", ev.overview.clone())
    } else {
        empty()
    };

    let mut left_actions = render_event_actions(app, ev, on_action_busy);
    if ev.in_library && ev.catalog_item_id.is_none() {
        left_actions.push(sk::badge_s("ok", "In library"));
    }

    let mute_btn = if ev.has_named_source() {
        let label_mute = ev.source_label().to_string();
        let aria_mute = crate::api::fmt_pre("Hide source ", &label_mute);
        let tip_mute =
            crate::api::fmt_wrap("Mute ", &label_mute, " across Premieres and discovery");
        let st_mute = st.clone();
        sk::btn_aria_boxed(
            "btn xs ghost prem-card-mute",
            "Hide source".to_string(),
            aria_mute,
            tip_mute,
            false,
            Box::new(move || mute_source_label(app, &st_mute, &label_mute)),
        )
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
                    el("prem-kicker", kicker_kids),
                    div_t(
                        "cal-premiere-title sensitive-text",
                        ev.display_title.clone(),
                    ),
                    metrics_view,
                    overview_view,
                    crate::components::dom::el2(
                        "cal-premiere-actions",
                        el("prem-card-act-left", left_actions),
                        mute_btn,
                    ),
                ],
            ),
        ],
    )
}

#[inline(never)]
fn render_premiere_section(
    app: AppState,
    heading: &'static str,
    items: Vec<CalendarEvent>,
    st: &PremieresViewState,
    focused_key: &str,
    on_action_busy: RwSignal<Option<String>>,
) -> AnyView {
    let count = items.len();
    let cards: Vec<AnyView> = items
        .iter()
        .map(|ev| render_premiere_card(app, ev, st, false, focused_key, false, on_action_busy))
        .collect();
    sv::section(
        "cal-premieres-section",
        vec![
            crate::components::dom::el2(
                "cal-premieres-head",
                sk::h3_t("m-0 fs-15", heading.to_string()),
                span_t("badge mono", count.to_string()),
            ),
            el("cal-premieres-grid", cards),
        ],
    )
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn render_grouped_section(
    app: AppState,
    by_language: bool,
    group_name: String,
    items: Vec<CalendarEvent>,
    st: &PremieresViewState,
    focused_key: &str,
    active_lang: &str,
    on_action_busy: RwSignal<Option<String>>,
) -> AnyView {
    let count = items.len();
    let mut hint_set = BTreeSet::new();
    let mut named = false;
    for ev in &items {
        if ev.has_named_source() {
            named = true;
        }
        if by_language {
            hint_set.insert(ev.source_label().to_string());
        } else if !ev.language.is_empty() {
            hint_set.insert(ev.language.clone());
        }
    }
    let hint_total = hint_set.len();
    let hint_joined = hint_set.into_iter().take(3).collect::<Vec<_>>().join(", ");
    let hint_text = if by_language && hint_total > 3 {
        crate::api::sbuf!(hint_joined, ", +", hint_total - 3)
    } else {
        hint_joined
    };
    let hint_view = if hint_text.is_empty() {
        empty()
    } else {
        span_t("field-hint", hint_text)
    };

    let (section_cls, focus_btn, mute_btn) = if by_language {
        let target_enc = lang_filter_code(&group_name);
        let is_focused = active_lang.eq_ignore_ascii_case(&target_enc);
        let lbl = if is_focused {
            "All languages".to_string()
        } else {
            "Only".to_string()
        };
        let lang_for_focus = group_name.clone();
        let st_focus = st.clone();
        (
            "prem-lang-group",
            sk::btn_boxed(
                "btn xs",
                lbl,
                false,
                Box::new(move || toggle_focus_language(&st_focus, &lang_for_focus)),
            ),
            empty(),
        )
    } else {
        let is_focused = focused_key == group_name.to_ascii_lowercase();
        let lbl = if is_focused {
            "All sources".to_string()
        } else {
            "Only".to_string()
        };
        let src_for_focus = group_name.clone();
        let st_focus = st.clone();
        let mute_btn = if named {
            let mute_lbl = group_name.clone();
            let st_mute = st.clone();
            sk::btn_aria_boxed(
                "btn xs ghost",
                "Hide source".to_string(),
                crate::api::fmt_pre("Hide source ", &mute_lbl),
                String::new(),
                false,
                Box::new(move || mute_source_label(app, &st_mute, &mute_lbl)),
            )
        } else {
            empty()
        };
        (
            "prem-source-group",
            sk::btn_boxed(
                "btn xs",
                lbl,
                false,
                Box::new(move || toggle_focus_source(&st_focus, &src_for_focus)),
            ),
            mute_btn,
        )
    };

    let cards: Vec<AnyView> = items
        .iter()
        .map(|ev| render_premiere_card(app, ev, st, true, focused_key, by_language, on_action_busy))
        .collect();

    sv::section(
        section_cls,
        vec![
            crate::components::dom::el2(
                "prem-source-head",
                el(
                    "flex wrap g-8",
                    vec![
                        sk::h3_t("m-0 fs-15", group_name),
                        span_t("badge mono", count.to_string()),
                        hint_view,
                    ],
                ),
                crate::components::dom::el2("flex g-6", focus_btn, mute_btn),
            ),
            el("cal-premieres-grid", cards),
        ],
    )
}

fn format_facet_langs(langs: &[String]) -> String {
    if langs.is_empty() {
        "Untagged".to_string()
    } else if langs.len() <= 4 {
        langs.join(", ")
    } else {
        let head = langs[..4].join(", ");
        let extra = langs.len() - 4;
        crate::api::sbuf!(head, ", +", extra)
    }
}

#[inline(never)]
fn render_sources_popover(
    app: AppState,
    premieres: RwSignal<PremieresGroups>,
    st: PremieresViewState,
) -> AnyView {
    sk::show_if_boxed(
        Box::new(move || st.sources_pop_open.get()),
        Box::new(move || {
            let st_close = st.sources_pop_open;
            let st_close_btn = st.sources_pop_open;
            let st_pop_q = st.source_pop_query;
            let st_body = st.clone();
            let pop_body = sk::dyn_v_boxed(Box::new(move || {
                let cat = PremiereCategory::from_str(&st_body.cat.get());
                let q = st_body.source_pop_query.get().trim().to_ascii_lowercase();
                let show_muted = st_body.sources_pop_tab.get();
                let muted_list = st_body.muted_sources.get();
                let muted_set = muted_keys(&muted_list);
                let facets = premieres.with(|all| compute_source_facets(&category_items(all, cat)));
                let facet_by_key: BTreeMap<&str, &SourceFacet> =
                    facets.iter().map(|f| (f.key.as_str(), f)).collect();
                let visible_total = facets
                    .iter()
                    .filter(|f| !muted_set.contains(&f.key))
                    .count();
                let muted_total = muted_list.len();

                let st_tab_v = st_body.sources_pop_tab;
                let st_tab_m = st_body.sources_pop_tab;
                let tabs = el(
                    "segmented prem-src-tabs",
                    vec![
                        sv::btn_pressed(
                            "seg-btn",
                            "seg-btn active",
                            !show_muted,
                            crate::api::fmt_wrap("Visible (", &visible_total, ")"),
                            Box::new(move || st_tab_v.set(false)),
                        ),
                        sv::btn_pressed(
                            "seg-btn",
                            "seg-btn active",
                            show_muted,
                            crate::api::fmt_wrap("Muted (", &muted_total, ")"),
                            Box::new(move || st_tab_m.set(true)),
                        ),
                    ],
                );

                let empty_with_clear = |msg: &'static str, show_clear: bool| -> AnyView {
                    if !show_clear {
                        return crate::components::dom::div_s("field-hint p-8", msg);
                    }
                    let q_sig = st_body.source_pop_query;
                    crate::components::dom::el2(
                        "flex wrap g-8 p-8",
                        crate::components::dom::span_s("field-hint", msg),
                        sk::btn_boxed(
                            "btn xs",
                            "Clear search".to_string(),
                            false,
                            Box::new(move || q_sig.set(String::new())),
                        ),
                    )
                };

                let tab_content = if !show_muted {
                    let non_en_unmuted: Vec<String> = facets
                        .iter()
                        .filter(|f| f.named && f.all_non_english && !muted_set.contains(&f.key))
                        .map(|f| f.label.clone())
                        .collect();

                    let bulk_btn = if !non_en_unmuted.is_empty() {
                        let count = non_en_unmuted.len();
                        let lbl = if count == 1 {
                            "Mute 1 non-English source".to_string()
                        } else {
                            crate::api::fmt_wrap("Mute ", &count, " non-English sources")
                        };
                        let st_bulk = st_body.clone();
                        let labels = non_en_unmuted;
                        el(
                            "prem-src-subbar",
                            vec![sk::btn_boxed(
                                "btn sm",
                                lbl,
                                false,
                                Box::new(move || {
                                    let cur_foc = st_bulk
                                        .focused_source
                                        .get_untracked()
                                        .trim()
                                        .to_ascii_lowercase();
                                    let added = labels.len();
                                    st_bulk.muted_sources.update(|list| {
                                        let mut existing = muted_keys(list);
                                        for name in &labels {
                                            let k = name.to_ascii_lowercase();
                                            if existing.insert(k) {
                                                list.push(name.clone());
                                            }
                                        }
                                        list.sort_by_key(|a| a.to_ascii_lowercase());
                                    });
                                    if labels
                                        .iter()
                                        .any(|name| name.to_ascii_lowercase() == cur_foc)
                                    {
                                        st_bulk.focused_source.set(String::new());
                                    }
                                    app.toast(
                                        "ok",
                                        crate::api::fmt_wrap(
                                            "Muted ",
                                            &added,
                                            " non-English source(s). Unhide anytime in Sources.",
                                        ),
                                    );
                                }),
                            )],
                        )
                    } else {
                        empty()
                    };

                    let unmuted_rows: Vec<AnyView> = facets
                        .iter()
                        .filter(|f| !muted_set.contains(&f.key))
                        .filter(|f| {
                            q.is_empty()
                                || f.key.contains(&q)
                                || f.languages
                                    .iter()
                                    .any(|l| l.to_ascii_lowercase().contains(&q))
                        })
                        .map(|f| {
                            let lbl_only = f.label.clone();
                            let lbl_hide = f.label.clone();
                            let st_only = st_body.clone();
                            let st_hide = st_body.clone();
                            let name_cls = if f.all_non_english && f.named {
                                "prem-src-name"
                            } else {
                                "prem-src-name fw-600"
                            };
                            crate::components::dom::el2(
                                "prem-src-row",
                                crate::components::dom::el2(
                                    "prem-src-row-info",
                                    crate::components::dom::el2(
                                        "prem-src-title-line",
                                        span_t(name_cls, f.label.clone()),
                                        span_t("badge mono", f.total.to_string()),
                                    ),
                                    span_t("prem-src-langs", format_facet_langs(&f.languages)),
                                ),
                                crate::components::dom::el2(
                                    "prem-src-row-act",
                                    sk::btn_boxed(
                                        "btn xs",
                                        "Only".to_string(),
                                        false,
                                        Box::new(move || {
                                            st_only.focused_source.set(lbl_only.clone());
                                            st_only.sources_pop_open.set(false);
                                        }),
                                    ),
                                    sk::btn_aria_boxed(
                                        "btn xs ghost",
                                        "Hide".to_string(),
                                        crate::api::fmt_pre("Hide source ", &lbl_hide),
                                        String::new(),
                                        false,
                                        Box::new(move || {
                                            mute_source_label(app, &st_hide, &lbl_hide)
                                        }),
                                    ),
                                ),
                            )
                        })
                        .collect();

                    let list_view = if unmuted_rows.is_empty() {
                        empty_with_clear("No matching visible sources.", !q.is_empty())
                    } else {
                        el("prem-src-list", unmuted_rows)
                    };
                    vec![tabs, bulk_btn, list_view]
                } else if muted_list.is_empty() {
                    vec![
                        tabs,
                        crate::components::dom::div_s("field-hint p-8", "No muted sources."),
                    ]
                } else {
                    let st_clear = st_body.clone();
                    let subbar = crate::components::dom::el2(
                        "prem-src-subbar",
                        span_t(
                            "field-hint",
                            crate::api::fmt_suf(
                                &muted_total,
                                " muted across Premieres & discovery",
                            ),
                        ),
                        sk::btn_boxed(
                            "btn xs",
                            "Unhide all".to_string(),
                            false,
                            Box::new(move || {
                                st_clear.muted_sources.set(Vec::new());
                                st_clear.sources_pop_tab.set(false);
                            }),
                        ),
                    );
                    let m_rows: Vec<AnyView> = muted_list
                        .iter()
                        .filter_map(|m| {
                            let m_key = m.trim().to_ascii_lowercase();
                            let facet_opt = facet_by_key.get(m_key.as_str()).copied();
                            let matches_q = q.is_empty()
                                || m_key.contains(&q)
                                || facet_opt.is_some_and(|f| {
                                    f.languages
                                        .iter()
                                        .any(|l| l.to_ascii_lowercase().contains(&q))
                                });
                            if !matches_q {
                                return None;
                            }
                            let lbl_peek = m.clone();
                            let lbl_unmute = m.clone();
                            let st_peek = st_body.clone();
                            let st_unmute = st_body.clone();
                            let title_line = match facet_opt {
                                Some(f) => crate::components::dom::el2(
                                    "prem-src-title-line",
                                    span_t("prem-src-name fw-600", m.clone()),
                                    span_t("badge mono", f.total.to_string()),
                                ),
                                None => el(
                                    "prem-src-title-line",
                                    vec![span_t("prem-src-name fw-600", m.clone())],
                                ),
                            };
                            let lang_text = match facet_opt {
                                Some(f) => format_facet_langs(&f.languages),
                                None => "Not in this month".to_string(),
                            };
                            Some(crate::components::dom::el2(
                                "prem-src-row muted",
                                crate::components::dom::el2(
                                    "prem-src-row-info",
                                    title_line,
                                    span_t("prem-src-langs", lang_text),
                                ),
                                crate::components::dom::el2(
                                    "prem-src-row-act",
                                    sk::btn_boxed(
                                        "btn xs ghost",
                                        "Only".to_string(),
                                        false,
                                        Box::new(move || {
                                            st_peek.focused_source.set(lbl_peek.clone());
                                            st_peek.sources_pop_open.set(false);
                                        }),
                                    ),
                                    sk::btn_boxed(
                                        "btn xs",
                                        "Unhide".to_string(),
                                        false,
                                        Box::new(move || {
                                            unmute_source_label(&st_unmute, &lbl_unmute)
                                        }),
                                    ),
                                ),
                            ))
                        })
                        .collect();
                    let list_view = if m_rows.is_empty() {
                        empty_with_clear("No matching muted sources.", !q.is_empty())
                    } else {
                        el("prem-src-list", m_rows)
                    };
                    vec![tabs, subbar, list_view]
                };

                el("prem-pop-body", tab_content)
            }));

            sk::el2(
                "prem-pop-layer",
                sk::el_click(
                    "prem-pop-backdrop",
                    Box::new(move || st_close.set(false)),
                    Vec::new(),
                ),
                sk::el_role(
                    "prem-src-pop",
                    "dialog",
                    "Sources filter".to_string(),
                    false,
                    vec![
                        sk::el2(
                            "prem-src-head",
                            sk::strong_cls_s("fs-14", "Sources"),
                            sk::btn("btn xs ghost", "Close", move || st_close_btn.set(false)),
                        ),
                        sk::input_aria(
                            "search",
                            "input-sm",
                            "Filter sources or languages...",
                            "Filter sources",
                            st_pop_q,
                            None,
                        ),
                        pop_body,
                    ],
                ),
            )
        }),
    )
}

#[inline(never)]
fn render_source_ribbon(premieres: RwSignal<PremieresGroups>, st: PremieresViewState) -> AnyView {
    sk::dyn_v_boxed(Box::new(move || {
        let cat = PremiereCategory::from_str(&st.cat.get());
        let lf = LanguageFilter::from_str(&st.lang.get());
        let focused = st.focused_source.get();
        let focused_key = focused.trim().to_ascii_lowercase();
        let muted = st.muted_sources.with(|v| muted_keys(v));

        let facets = premieres.with(|all| {
            let scoped: Vec<CalendarEvent> = category_items(all, cat)
                .into_iter()
                .filter(|ev| lf.matches(ev))
                .collect();
            compute_source_facets(&scoped)
        });
        let unmuted: Vec<_> = facets
            .into_iter()
            .filter(|f| !muted.contains(&f.key))
            .collect();
        if unmuted.is_empty() && focused_key.is_empty() {
            return empty();
        }

        let st_all = st.clone();
        let all_chip = sv::btn_pressed(
            "chip",
            "chip active",
            focused_key.is_empty(),
            "All sources".to_string(),
            Box::new(move || st_all.focused_source.set(String::new())),
        );

        let mut shown_chips: Vec<AnyView> = vec![all_chip];
        let mut rendered_keys = BTreeSet::new();
        if !focused_key.is_empty()
            && !unmuted
                .iter()
                .take(MAX_RIBBON_SOURCES)
                .any(|f| f.key == focused_key)
        {
            let foc_lbl = focused.clone();
            let foc_click = focused.clone();
            let st_f = st.clone();
            rendered_keys.insert(focused_key.clone());
            shown_chips.push(sv::btn_pressed(
                "chip",
                "chip active",
                true,
                foc_lbl,
                Box::new(move || toggle_focus_source(&st_f, &foc_click)),
            ));
        }

        let mut visible_count = 0usize;
        for f in &unmuted {
            if rendered_keys.contains(&f.key) {
                continue;
            }
            if visible_count >= MAX_RIBBON_SOURCES {
                break;
            }
            visible_count += 1;
            rendered_keys.insert(f.key.clone());
            let lbl_click = f.label.clone();
            let chip_text = crate::api::sbuf!(f.label, " ", f.total);
            let is_active = f.key == focused_key;
            let st_c = st.clone();
            shown_chips.push(sv::btn_pressed(
                "chip",
                "chip active",
                is_active,
                chip_text,
                Box::new(move || toggle_focus_source(&st_c, &lbl_click)),
            ));
        }

        let overflow = unmuted.len().saturating_sub(visible_count);
        if overflow > 0 {
            let st_more = st.clone();
            shown_chips.push(sk::btn_boxed(
                "chip prem-more-chip",
                crate::api::fmt_wrap("More (+", &overflow, ")"),
                false,
                Box::new(move || {
                    let was_open = st_more.sources_pop_open.get_untracked();
                    if !was_open {
                        st_more.sources_pop_tab.set(false);
                    }
                    st_more.sources_pop_open.set(!was_open);
                }),
            ));
        }

        el("prem-src-ribbon", shown_chips)
    }))
}

#[inline(never)]
fn render_active_filter_strip(st: PremieresViewState) -> AnyView {
    sk::dyn_v_boxed(Box::new(move || {
        let q = st.query.get();
        let lf = LanguageFilter::from_str(&st.lang.get());
        let focused = st.focused_source.get();
        let muted_list = st.muted_sources.get();
        let cat = PremiereCategory::from_str(&st.cat.get());

        let has_view_filter = !q.trim().is_empty()
            || lf != LanguageFilter::All
            || !focused.trim().is_empty()
            || cat != PremiereCategory::All;
        if q.trim().is_empty()
            && lf == LanguageFilter::All
            && focused.trim().is_empty()
            && muted_list.is_empty()
        {
            return empty();
        }

        let mut chips: Vec<AnyView> = Vec::new();
        if !q.trim().is_empty() {
            let st_q = st.clone();
            chips.push(sk::btn_boxed(
                "chip active prem-rm-chip",
                crate::api::fmt_wrap("Search: ", q.trim(), " ×"),
                false,
                Box::new(move || st_q.query.set(String::new())),
            ));
        }
        if lf != LanguageFilter::All {
            let st_l = st.clone();
            chips.push(sk::btn_boxed(
                "chip active prem-rm-chip",
                crate::api::fmt_wrap("Language: ", &lf.label(), " ×"),
                false,
                Box::new(move || st_l.lang.set("all".to_string())),
            ));
        }
        if !focused.trim().is_empty() {
            let st_f = st.clone();
            chips.push(sk::btn_boxed(
                "chip active prem-rm-chip",
                crate::api::fmt_wrap("Source: ", focused.trim(), " ×"),
                false,
                Box::new(move || st_f.focused_source.set(String::new())),
            ));
        }
        for name in muted_list.iter().take(MAX_ACTIVE_MUTED_CHIPS) {
            let nm = name.clone();
            let st_u = st.clone();
            chips.push(sk::btn_boxed(
                "chip prem-rm-chip prem-muted-chip",
                crate::api::fmt_wrap("Hidden: ", name, " ×"),
                false,
                Box::new(move || unmute_source_label(&st_u, &nm)),
            ));
        }
        if muted_list.len() > MAX_ACTIVE_MUTED_CHIPS {
            let extra = muted_list.len() - MAX_ACTIVE_MUTED_CHIPS;
            let st_pop = st.clone();
            chips.push(sk::btn_boxed(
                "chip prem-more-chip",
                crate::api::fmt_wrap("+", &extra, " more muted"),
                false,
                Box::new(move || {
                    st_pop.sources_pop_tab.set(true);
                    st_pop.sources_pop_open.set(true);
                }),
            ));
        }

        let mut right: Vec<AnyView> = Vec::new();
        if has_view_filter {
            let st_r = st.clone();
            right.push(sk::btn_boxed(
                "btn xs",
                "Reset filters".to_string(),
                false,
                Box::new(move || {
                    st_r.query.set(String::new());
                    st_r.lang.set("all".to_string());
                    st_r.focused_source.set(String::new());
                    st_r.cat.set("all".to_string());
                }),
            ));
        }
        if !muted_list.is_empty() {
            let st_un = st.clone();
            let mc = muted_list.len();
            right.push(sk::btn_boxed(
                "btn xs ghost",
                crate::api::fmt_wrap("Unhide all (", &mc, ")"),
                false,
                Box::new(move || st_un.muted_sources.set(Vec::new())),
            ));
        }

        crate::components::dom::el2(
            "prem-active-strip",
            el("prem-active-chips", chips),
            el("flex g-6", right),
        )
    }))
}

#[inline(never)]
fn render_premieres_triage_bar(
    app: AppState,
    premieres: RwSignal<PremieresGroups>,
    st: PremieresViewState,
) -> AnyView {
    let search_box = el(
        "prem-search",
        vec![
            sk::input_aria(
                "search",
                "input-sm",
                "Search title, source, language, genre...",
                "Search premieres",
                st.query,
                None,
            ),
            sk::dyn_v_boxed(Box::new(move || {
                if st.query.get().is_empty() {
                    empty()
                } else {
                    let q_sig = st.query;
                    sk::btn_aria_boxed(
                        "prem-search-clr",
                        "×".to_string(),
                        "Clear search".to_string(),
                        "Clear search".to_string(),
                        false,
                        Box::new(move || q_sig.set(String::new())),
                    )
                }
            })),
        ],
    );

    let cat_ctl = sk::dyn_v_boxed(Box::new(move || {
        let (all_n, new_n, ret_n, mov_n) = premieres.with(|p| {
            (
                p.new_tv.len() + p.returning_tv.len() + p.movies.len(),
                p.new_tv.len(),
                p.returning_tv.len(),
                p.movies.len(),
            )
        });
        let pairs: Vec<(&'static str, String)> = vec![
            ("all", crate::api::fmt_wrap("All (", &all_n, ")")),
            ("new_tv", crate::api::fmt_wrap("New TV (", &new_n, ")")),
            (
                "returning",
                crate::api::fmt_wrap("Returning (", &ret_n, ")"),
            ),
            ("movies", crate::api::fmt_wrap("Movies (", &mov_n, ")")),
        ];
        let active_cat = st.cat.get();
        let btns: Vec<AnyView> = pairs
            .into_iter()
            .map(|(val, label)| {
                let active_sig = st.cat;
                sv::btn_pressed(
                    "seg-btn",
                    "seg-btn active",
                    active_cat == val,
                    label,
                    Box::new(move || active_sig.set(val.to_string())),
                )
            })
            .collect();
        el("segmented", btns)
    }));

    let lang_sel = sk::select_ex(
        "",
        "input-sm prem-select",
        "Filter by language",
        Box::new(move || st.lang.get()),
        Box::new(move |val| st.lang.set(val)),
        Box::new(move || {
            let cat = PremiereCategory::from_str(&st.cat.get());
            let sum = premieres.with(|all| compute_language_summary(&category_items(all, cat)));
            let mut opts = vec![
                (
                    "all".to_string(),
                    crate::api::fmt_wrap("All languages (", &sum.total, ")"),
                ),
                (
                    "en_or_unknown".to_string(),
                    crate::api::fmt_wrap("English + untagged (", &sum.english_plus_untagged, ")"),
                ),
                (
                    "en".to_string(),
                    crate::api::fmt_wrap("English only (", &sum.english, ")"),
                ),
            ];
            for (lang, cnt) in sum.by_lang {
                if !lang.eq_ignore_ascii_case("English") {
                    opts.push((
                        crate::api::fmt_pre("lang:", &lang),
                        crate::api::sbuf!(lang, " (", cnt, ")"),
                    ));
                }
            }
            if sum.untagged > 0 {
                opts.push((
                    "untagged".to_string(),
                    crate::api::fmt_wrap("Untagged only (", &sum.untagged, ")"),
                ));
            }
            let cur = LanguageFilter::from_str(&st.lang.get());
            if let LanguageFilter::Specific(ref name) = cur {
                let enc = cur.encode();
                if !opts.iter().any(|(v, _)| v == &enc) {
                    opts.push((enc, crate::api::fmt_suf(name, " (0)")));
                }
            }
            opts
        }),
    );

    let sort_sel = sk::select_static(
        "input-sm prem-select",
        "Sort premieres",
        st.sort,
        &[
            ("date", "Sort: Date (earliest)"),
            ("source_group", "Sort: Group by Source"),
            ("source_asc", "Sort: Source (A–Z)"),
            ("lang_group", "Sort: Group by Language"),
            ("lang_asc", "Sort: Language (English first)"),
            ("heat", "Sort: Heat (highest)"),
            ("rating", "Sort: Rating (highest)"),
            ("title", "Sort: Title (A–Z)"),
        ],
    );

    let st_trig_open = st.sources_pop_open;
    let st_trig_tab = st.sources_pop_tab;
    let src_btn = sk::btn_expanded_kids(
        "btn sm prem-src-trigger",
        Box::new(move || st_trig_open.get()),
        Box::new(move || {
            let was_open = st_trig_open.get_untracked();
            if !was_open {
                st_trig_tab.set(false);
            }
            st_trig_open.set(!was_open);
        }),
        vec![sk::span_dyn(
            "",
            Box::new(move || {
                let cat = PremiereCategory::from_str(&st.cat.get());
                let total_src =
                    premieres.with(|all| compute_source_facets(&category_items(all, cat)).len());
                let muted_n = st.muted_sources.with(Vec::len);
                if muted_n > 0 {
                    crate::api::sbuf!("Sources (", total_src, " · ", muted_n, " muted) ▾")
                } else {
                    crate::api::fmt_wrap("Sources (", &total_src, ") ▾")
                }
            }),
        )],
    );

    let src_wrap = crate::components::dom::el2(
        "prem-src-wrap",
        src_btn,
        render_sources_popover(app, premieres, st.clone()),
    );

    let size_ctl = segmented_cb(
        vec![("s", "S"), ("m", "M"), ("l", "L"), ("xl", "XL")],
        st.card_size,
        move |sz| {
            let norm = normalize_card_size(sz);
            st.card_size.set(norm.to_string());
            set_stored("monarr_premieres_card_size", norm, true);
        },
    );

    el(
        "prem-controls",
        vec![
            el(
                "prem-bar",
                vec![
                    search_box,
                    cat_ctl,
                    lang_sel,
                    sort_sel,
                    src_wrap,
                    crate::components::dom::el2(
                        "prem-size-ctl",
                        crate::components::dom::span_s("field-hint fw-600", "Size"),
                        size_ctl,
                    ),
                ],
            ),
            render_source_ribbon(premieres, st.clone()),
            render_active_filter_strip(st),
        ],
    )
}

#[inline(never)]
pub fn render_premieres_view(
    app: AppState,
    _anchor: CalDate,
    premieres: RwSignal<PremieresGroups>,
    st: PremieresViewState,
    on_action_busy: RwSignal<Option<String>>,
) -> AnyView {
    let st_body = st.clone();
    let results = sk::dyn_v_boxed(Box::new(move || {
        let cat = PremiereCategory::from_str(&st_body.cat.get());
        let sort = PremiereSort::from_str(&st_body.sort.get());
        let lang = LanguageFilter::from_str(&st_body.lang.get());
        let focused = st_body.focused_source.get();
        let muted_list = st_body.muted_sources.get();
        let muted = muted_keys(&muted_list);
        let q = st_body.query.get();

        let (total_all, visible) = premieres.with(|all| {
            let total = all.new_tv.len() + all.returning_tv.len() + all.movies.len();
            let vis = visible_premieres(all, cat, &lang, &focused, &muted, &q, sort);
            (total, vis)
        });

        if total_all == 0 {
            let sync_cb = st_body.on_sync.clone();
            let busy_sig = st_body.sync_busy;
            return el(
                "empty-state",
                vec![
                    sk::h3_s("m-0 fs-15", "No premieres tracked for this month"),
                    crate::components::dom::div_s(
                        "field-hint",
                        "Sync Horizon sources to populate upcoming series and movie premieres.",
                    ),
                    sk::btn_dyn_boxed(
                        Box::new(|| "btn sm primary"),
                        Box::new(move || !app.module_active("horizon") || busy_sig.get()),
                        Box::new(move || {
                            if busy_sig.get() {
                                "Syncing...".to_string()
                            } else {
                                "Sync Horizon".to_string()
                            }
                        }),
                        Box::new(move || sync_cb()),
                    ),
                ],
            );
        }

        if visible.is_empty() {
            let st_reset = st_body.clone();
            let mut rec_btns: Vec<AnyView> = vec![sk::btn_boxed(
                "btn sm primary",
                "Reset filters".to_string(),
                false,
                Box::new(move || {
                    st_reset.query.set(String::new());
                    st_reset.lang.set("all".to_string());
                    st_reset.focused_source.set(String::new());
                    st_reset.cat.set("all".to_string());
                }),
            )];
            if lang != LanguageFilter::All {
                let st_l = st_body.clone();
                rec_btns.push(sk::btn_boxed(
                    "btn sm",
                    "Show all languages".to_string(),
                    false,
                    Box::new(move || st_l.lang.set("all".to_string())),
                ));
            }
            if !muted_list.is_empty() {
                let st_u = st_body.clone();
                let mc = muted_list.len();
                rec_btns.push(sk::btn_boxed(
                    "btn sm",
                    crate::api::fmt_wrap("Unhide all sources (", &mc, ")"),
                    false,
                    Box::new(move || st_u.muted_sources.set(Vec::new())),
                ));
            }
            return el(
                "empty-state",
                vec![
                    sk::h3_s("m-0 fs-15", "No premieres match your filters"),
                    div_t(
                        "field-hint",
                        crate::api::fmt_wrap(
                            "All ",
                            &total_all,
                            " premieres in this month are hidden by your active filters.",
                        ),
                    ),
                    el("flex wrap g-8 mt-8", rec_btns),
                ],
            );
        }

        let focused_key = focused.trim().to_ascii_lowercase();
        let active_lang = lang.encode();

        if sort == PremiereSort::SourceGroup || sort == PremiereSort::LangGroup {
            let by_language = sort == PremiereSort::LangGroup;
            let groups = if by_language {
                group_premieres_by_language(&visible)
            } else {
                group_premieres_by_source(&visible)
            };
            let sections: Vec<AnyView> = groups
                .into_iter()
                .map(|(group_name, items)| {
                    render_grouped_section(
                        app,
                        by_language,
                        group_name,
                        items,
                        &st_body,
                        &focused_key,
                        &active_lang,
                        on_action_busy,
                    )
                })
                .collect();
            return el("stack", sections);
        }

        let (mut new_tv, mut ret_tv, mut movies) = (Vec::new(), Vec::new(), Vec::new());
        for ev in visible {
            if ev.kind.eq_ignore_ascii_case("movie") {
                movies.push(ev);
            } else if ev.is_season_premiere() {
                ret_tv.push(ev);
            } else {
                new_tv.push(ev);
            }
        }
        let mut sections: Vec<AnyView> = Vec::new();
        if !new_tv.is_empty() {
            sort_premiere_events(&mut new_tv, sort);
            sections.push(render_premiere_section(
                app,
                "New TV Series",
                new_tv,
                &st_body,
                &focused_key,
                on_action_busy,
            ));
        }
        if !ret_tv.is_empty() {
            sort_premiere_events(&mut ret_tv, sort);
            sections.push(render_premiere_section(
                app,
                "Returning Seasons",
                ret_tv,
                &st_body,
                &focused_key,
                on_action_busy,
            ));
        }
        if !movies.is_empty() {
            sort_premiere_events(&mut movies, sort);
            sections.push(render_premiere_section(
                app,
                "Movie Releases",
                movies,
                &st_body,
                &focused_key,
                on_action_busy,
            ));
        }
        el("stack", sections)
    }));

    sv::premieres_wrap(
        st.card_size,
        vec![render_premieres_triage_bar(app, premieres, st), results],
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
    let mode_lbl = if is_dry { "Preview" } else { "Applied" };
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
                row_kids.push(span_t("field-hint brk-word sensitive-text", detail));
            }
            el("row fs-12 g-8", row_kids)
        })
        .collect();

    let mut stack = vec![sk::strong_t(header_line)];
    if !item_rows.is_empty() {
        stack.push(crate::components::dom::details_box_open(
            "stack g-4",
            "",
            item_rows.len() <= 4,
            crate::components::dom::text_s(format!("Decisions ({})", item_rows.len())),
            item_rows,
        ));
    }
    stack.push(sk::raw_json(report, "View technical report (JSON)"));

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
        None => crate::components::dom::el1("radar-card-poster empty", sk::icon(ico, 20)),
    };

    let type_badge = if ev.kind.eq_ignore_ascii_case("movie") {
        crate::components::dom::span_s("badge info", "Movie")
    } else if ev.is_series_premiere() {
        crate::components::dom::span_s("badge premiere-new", "Series Premiere")
    } else if ev.is_season_premiere() {
        crate::components::dom::span_s("badge premiere-ret", "Season Premiere")
    } else {
        empty()
    };

    let state = s_field(&it, &["curation_state", "status"]).to_string();
    let status_chip = if ev.in_library {
        crate::components::dom::badge_s("ok", "In Library")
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
        meta.push(crate::components::dom::span_s("badge info", "Streaming"));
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

    let mut body_kids = vec![crate::components::dom::el2(
        "radar-card-head",
        crate::components::dom::el2(
            "flex wrap g-6 mw-0",
            sk::strong_cls("sensitive-text", ev.display_title.clone()),
            type_badge,
        ),
        status_chip,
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
            crate::components::dom::el2(
                "radar-card-main",
                poster,
                el("radar-card-body", body_kids),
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
    let drawer_busy = crate::components::dom::sig_opt_str();

    sk::show_if_boxed(
        Box::new(move || open.get()),
        Box::new(move || {
            let today = super::model::local_today();

            let curate_dry_btn = sk::btn_busy_dis(
                "btn sm",
                "Preview conflict fixes",
                "Previewing…",
                Box::new(move || drawer_busy.get().as_deref() == Some("curate:dry")),
                Box::new(move || drawer_busy.get().is_some()),
                Box::new(move || spawn_curate(app, true, drawer_busy, curate_preview)),
            );

            let curate_apply_btn = sk::btn_busy_dis(
                "btn sm primary",
                "Run automatic fixes",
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
                        app.toast("warn", "Preview the proposed conflict fixes first.");
                        return;
                    };
                    if !b_field(&prev, &["dry_run"]) {
                        app.toast("warn", "Preview the proposed conflict fixes first.");
                        return;
                    }
                    let count = arr_field(&prev, &["items", "decisions", "actions"]).len();
                    app.danger_confirm.set(Some(crate::state::DangerConfirmReq {
                        title: "Resolve open conflicts automatically?".to_string(),
                        subtitle: "This starts a fresh check of open conflicts.".to_string(),
                        blast_summary: format!("Conflicts in the preview · {count}. Monarr will check the current list again and save qualifying decisions. The results can differ from the preview."),
                        confirm_label: "Run automatic fixes".to_string(),
                        ack_label: Some("I understand the results can change when the check runs again.".to_string()),
                        endpoint: "/api/v1/horizon/curate".to_string(),
                        method: "POST".to_string(),
                        payload: json!({ "dry_run": false }),
                        on_done_msg: "Automatic conflict check finished".to_string(),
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
                        return crate::components::dom::el2(
                            "stack",
                            preview_banner,
                            empty_state("No open conflicts", "No source conflicts to resolve."),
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

                        stack.push(crate::components::dom::el3(
                            "card",
                            crate::components::dom::el2(
                                "row",
                                sk::strong_cls(
                                    "sensitive-text",
                                    if summary.is_empty() {
                                        "Horizon Conflict".to_string()
                                    } else {
                                        summary
                                    },
                                ),
                                el("flex wrap g-6", badges),
                            ),
                            crate::components::dom::el2(
                                "row",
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
                            ),
                            sk::raw_json(it, "Inspect raw JSON"),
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
                            "Try another filter or choose Refresh discoveries to check for upcoming titles.",
                        )
                    } else {
                        el("stack", cards)
                    };
                    crate::components::dom::el3(
                        "stack",
                        preview_banner,
                        crate::components::dom::el1("row", filter_bar),
                        body,
                    )
                }
            }));

            sv::radar_drawer(
                open,
                vec![view!{<div class="flex wrap" hidden=move ||tab.get()!="conflicts"||conflicts.with(Vec::is_empty)>{curate_dry_btn}{curate_apply_btn}</div>}.into_any(), close_btn],
                vec![recent_tab_btn, conflicts_tab_btn],
                body_content,
            )
        }),
    )
}
