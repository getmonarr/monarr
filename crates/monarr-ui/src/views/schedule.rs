use crate::api::{
    api_get, arr_field, b_field, download_text_file, i_field, s_field, schedule_date_str,
    schedule_detail_str,
};
use crate::state::AppState;
use leptos::prelude::*;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use wasm_bindgen_futures::spawn_local;

/// Shared non-generic UI building blocks for Phase 5A views (`schedule`, `overview`,
/// `transition`, `library`) to collapse Leptos/tachys monomorphization bloat.
pub(super) mod kit {
    use crate::api::{api_post, api_put};
    use crate::components::icons::{Icon, IconKind};
    use crate::components::primitives::{
        EmptyState, KpiCard, ScoreBreakdown, SensitiveText, StatusBadge, StructuredData,
    };
    use crate::state::AppState;
    use leptos::prelude::*;
    use serde_json::Value;
    use wasm_bindgen_futures::spawn_local;

    pub fn empty() -> AnyView {
        ().into_any()
    }

    pub fn dyn_v(f: impl Fn() -> AnyView + Send + Sync + 'static) -> AnyView {
        dyn_v_boxed(Box::new(f))
    }

    fn dyn_v_boxed(f: Box<dyn Fn() -> AnyView + Send + Sync>) -> AnyView {
        (move || f()).into_any()
    }

    pub fn show_if(
        cond: impl Fn() -> bool + Send + Sync + 'static,
        body: impl Fn() -> AnyView + Send + Sync + 'static,
    ) -> AnyView {
        show_if_boxed(Box::new(cond), Box::new(body))
    }

    fn show_if_boxed(
        cond: Box<dyn Fn() -> bool + Send + Sync>,
        body: Box<dyn Fn() -> AnyView + Send + Sync>,
    ) -> AnyView {
        let open = Memo::new(move |_| cond());
        (move || if open.get() { body() } else { ().into_any() }).into_any()
    }

    pub fn el(cls: &'static str, kids: Vec<AnyView>) -> AnyView {
        view! { <div class=cls>{kids}</div> }.into_any()
    }

    pub fn el_s(cls: &'static str, style: &'static str, kids: Vec<AnyView>) -> AnyView {
        view! { <div class=cls style=style>{kids}</div> }.into_any()
    }

    pub fn el_cls_dyn(
        cls: impl Fn() -> &'static str + Send + Sync + 'static,
        kids: Vec<AnyView>,
    ) -> AnyView {
        el_cls_dyn_boxed(Box::new(cls), kids)
    }

    fn el_cls_dyn_boxed(
        cls: Box<dyn Fn() -> &'static str + Send + Sync>,
        kids: Vec<AnyView>,
    ) -> AnyView {
        view! { <div class=cls>{kids}</div> }.into_any()
    }

    pub fn div_t(cls: &'static str, text: String) -> AnyView {
        view! { <div class=cls>{text}</div> }.into_any()
    }

    pub fn div_ts(cls: &'static str, style: &'static str, text: String) -> AnyView {
        view! { <div class=cls style=style>{text}</div> }.into_any()
    }

    pub fn span_t(cls: &'static str, text: String) -> AnyView {
        view! { <span class=cls>{text}</span> }.into_any()
    }

    pub fn span_kids(cls: &'static str, kids: Vec<AnyView>) -> AnyView {
        view! { <span class=cls>{kids}</span> }.into_any()
    }

    pub fn strong_t(text: String) -> AnyView {
        view! { <strong>{text}</strong> }.into_any()
    }

    pub fn strong_cls(cls: &'static str, text: String) -> AnyView {
        view! { <strong class=cls>{text}</strong> }.into_any()
    }

    pub fn strong_s(style: &'static str, text: String) -> AnyView {
        view! { <strong style=style>{text}</strong> }.into_any()
    }

    pub fn text(s: &'static str) -> AnyView {
        s.into_any()
    }

    pub fn pre_code(content: String) -> AnyView {
        view! { <pre class="code-block">{content}</pre> }.into_any()
    }

    pub fn status_badge(tone: &'static str, label: String) -> AnyView {
        view! { <StatusBadge tone=tone label=label /> }.into_any()
    }

    pub fn kpi_card(label: &'static str, value: String, detail: String) -> AnyView {
        view! { <KpiCard label=label.to_string() value=value detail=detail /> }.into_any()
    }

    pub fn empty_state(title: &'static str, detail: &'static str) -> AnyView {
        view! { <EmptyState title=title.to_string() detail=detail.to_string() /> }.into_any()
    }

    pub fn sensitive(text: String) -> AnyView {
        view! { <SensitiveText text=text /> }.into_any()
    }

    pub fn structured(value: Value, empty_hint: &'static str, show_raw: bool) -> AnyView {
        view! { <StructuredData value=value empty_hint=empty_hint.to_string() show_raw=show_raw /> }
            .into_any()
    }

    pub fn score_breakdown(value: Value) -> AnyView {
        view! { <ScoreBreakdown value=value /> }.into_any()
    }

    pub fn icon(kind: IconKind, size: u32) -> AnyView {
        view! { <Icon kind=kind size=size /> }.into_any()
    }

    pub fn btn(cls: &'static str, label: &'static str, on_click: impl Fn() + 'static) -> AnyView {
        btn_boxed(cls, label.to_string(), false, Box::new(on_click))
    }

    pub fn btn_s(cls: &'static str, label: String, on_click: impl Fn() + 'static) -> AnyView {
        btn_boxed(cls, label, false, Box::new(on_click))
    }

    pub fn btn_dis(
        cls: &'static str,
        label: String,
        disabled: bool,
        on_click: impl Fn() + 'static,
    ) -> AnyView {
        btn_boxed(cls, label, disabled, Box::new(on_click))
    }

    fn btn_boxed(
        cls: &'static str,
        label: String,
        disabled: bool,
        on_click: Box<dyn Fn()>,
    ) -> AnyView {
        view! {
            <button class=cls type="button" disabled=disabled on:click=move |_| on_click()>{label}</button>
        }
        .into_any()
    }

    pub fn btn_busy(
        cls: &'static str,
        label: &'static str,
        busy: RwSignal<bool>,
        on_click: impl Fn() + 'static,
    ) -> AnyView {
        btn_dyn_boxed(
            Box::new(move || cls),
            Box::new(move || busy.get()),
            Box::new(move || label.to_string()),
            Box::new(on_click),
        )
    }

    pub fn btn_dyn(
        cls: impl Fn() -> &'static str + Send + Sync + 'static,
        disabled: impl Fn() -> bool + Send + Sync + 'static,
        label: impl Fn() -> String + Send + Sync + 'static,
        on_click: impl Fn() + 'static,
    ) -> AnyView {
        btn_dyn_boxed(
            Box::new(cls),
            Box::new(disabled),
            Box::new(label),
            Box::new(on_click),
        )
    }

    fn btn_dyn_boxed(
        cls: Box<dyn Fn() -> &'static str + Send + Sync>,
        disabled: Box<dyn Fn() -> bool + Send + Sync>,
        label: Box<dyn Fn() -> String + Send + Sync>,
        on_click: Box<dyn Fn()>,
    ) -> AnyView {
        view! {
            <button
                class=cls
                type="button"
                disabled=disabled
                on:click=move |_| on_click()
            >{move || label()}</button>
        }
        .into_any()
    }

    pub fn btn_icon(
        cls: &'static str,
        ico: IconKind,
        size: u32,
        label: &'static str,
        on_click: impl Fn() + 'static,
    ) -> AnyView {
        btn_icon_boxed(cls, ico, size, label, Box::new(on_click))
    }

    fn btn_icon_boxed(
        cls: &'static str,
        ico: IconKind,
        size: u32,
        label: &'static str,
        on_click: Box<dyn Fn()>,
    ) -> AnyView {
        view! {
            <button class=cls type="button" on:click=move |_| on_click()>
                <Icon kind=ico size=size />
                <span>{label}</span>
            </button>
        }
        .into_any()
    }

    pub fn input_sig(
        kind: &'static str,
        cls: &'static str,
        style: &'static str,
        placeholder: &'static str,
        sig: RwSignal<String>,
    ) -> AnyView {
        view! {
            <input
                type=kind
                class=cls
                style=style
                placeholder=placeholder
                prop:value=move || sig.get()
                on:input=move |ev| sig.set(event_target_value(&ev))
            />
        }
        .into_any()
    }

    pub fn textarea_sig(
        rows: &'static str,
        cls: &'static str,
        placeholder: &'static str,
        sig: RwSignal<String>,
    ) -> AnyView {
        view! {
            <textarea
                rows=rows
                class=cls
                placeholder=placeholder
                prop:value=move || sig.get()
                on:input=move |ev| sig.set(event_target_value(&ev))
            ></textarea>
        }
        .into_any()
    }

    pub fn select_sig(
        cls: &'static str,
        style: &'static str,
        options: Vec<(String, String)>,
        sig: RwSignal<String>,
    ) -> AnyView {
        let opts: Vec<AnyView> = options
            .into_iter()
            .map(|(val, lbl)| view! { <option value=val>{lbl}</option> }.into_any())
            .collect();
        view! {
            <select
                class=cls
                style=style
                prop:value=move || sig.get()
                on:change=move |ev| sig.set(event_target_value(&ev))
            >{opts}</select>
        }
        .into_any()
    }

    pub fn checkbox_row(cls: &'static str, label: &'static str, sig: RwSignal<bool>) -> AnyView {
        view! {
            <label class=cls>
                <input
                    type="checkbox"
                    prop:checked=move || sig.get()
                    on:change=move |ev| sig.set(event_target_checked(&ev))
                />
                <span>{label}</span>
            </label>
        }
        .into_any()
    }

    pub fn field_input(
        label: &'static str,
        placeholder: &'static str,
        sig: RwSignal<String>,
    ) -> AnyView {
        el(
            "field",
            vec![
                view! { <label class="field-label">{label}</label> }.into_any(),
                input_sig("text", "", "", placeholder, sig),
            ],
        )
    }

    pub fn card_head(title: &'static str, sub: &'static str, right: Vec<AnyView>) -> AnyView {
        let mut left = vec![div_t("card-title", title.to_string())];
        if !sub.is_empty() {
            left.push(div_t("card-sub", sub.to_string()));
        }
        let mut kids = vec![el("", left)];
        if !right.is_empty() {
            kids.push(el("flex wrap", right));
        }
        el("card-head", kids)
    }

    pub fn segmented(
        items: Vec<(&'static str, &'static str)>,
        active: RwSignal<String>,
    ) -> AnyView {
        segmented_cb(items, active, move |s| active.set(s.to_string()))
    }

    pub fn segmented_cb(
        items: Vec<(&'static str, &'static str)>,
        active: RwSignal<String>,
        on_pick: impl Fn(&str) + 'static,
    ) -> AnyView {
        segmented_cb_boxed(items, active, std::rc::Rc::new(on_pick))
    }

    fn segmented_cb_boxed(
        items: Vec<(&'static str, &'static str)>,
        active: RwSignal<String>,
        on_pick: std::rc::Rc<dyn Fn(&str)>,
    ) -> AnyView {
        let btns: Vec<AnyView> = items
            .into_iter()
            .map(|(val, lbl)| {
                let cb = on_pick.clone();
                btn_dyn_boxed(
                    Box::new(move || {
                        if active.get() == val {
                            "seg-btn active"
                        } else {
                            "seg-btn"
                        }
                    }),
                    Box::new(|| false),
                    Box::new(move || lbl.to_string()),
                    Box::new(move || cb(val)),
                )
            })
            .collect();
        el("segmented", btns)
    }

    pub fn chip_bar_static(items: &[&'static str], active: RwSignal<String>) -> AnyView {
        let btns: Vec<AnyView> = items
            .iter()
            .copied()
            .map(|f| {
                btn_dyn_boxed(
                    Box::new(move || {
                        if active.get() == f {
                            "chip active"
                        } else {
                            "chip"
                        }
                    }),
                    Box::new(|| false),
                    Box::new(move || f.to_string()),
                    Box::new(move || active.set(f.to_string())),
                )
            })
            .collect();
        el("chip-bar", btns)
    }

    pub fn kv_grid(items: Vec<(&'static str, String, &'static str)>) -> AnyView {
        let kids: Vec<AnyView> = items
            .into_iter()
            .map(|(k, v, vcls)| {
                el(
                    "kv-item",
                    vec![div_t("kv-key", k.to_string()), div_t(vcls, v)],
                )
            })
            .collect();
        el("kv-grid", kids)
    }

    pub fn table_view(headers: &[&'static str], rows: Vec<AnyView>) -> AnyView {
        let ths: Vec<AnyView> = headers
            .iter()
            .copied()
            .map(|h| view! { <th>{h}</th> }.into_any())
            .collect();
        view! {
            <div class="table-wrap">
                <table>
                    <thead><tr>{ths}</tr></thead>
                    <tbody>{rows}</tbody>
                </table>
            </div>
        }
        .into_any()
    }

    pub fn tr_cells(cells: Vec<AnyView>) -> AnyView {
        view! { <tr>{cells}</tr> }.into_any()
    }

    pub fn tr_clickable(cells: Vec<AnyView>, on_click: impl Fn() + 'static) -> AnyView {
        tr_clickable_boxed(cells, Box::new(on_click))
    }

    fn tr_clickable_boxed(cells: Vec<AnyView>, on_click: Box<dyn Fn()>) -> AnyView {
        view! { <tr class="clickable" on:click=move |_| on_click()>{cells}</tr> }.into_any()
    }

    pub fn td_v(cls: &'static str, child: AnyView) -> AnyView {
        view! { <td class=cls>{child}</td> }.into_any()
    }

    pub fn td_t(cls: &'static str, text: String) -> AnyView {
        view! { <td class=cls>{text}</td> }.into_any()
    }

    pub fn subbox_row(title: AnyView, sub: String, right: AnyView) -> AnyView {
        el(
            "subbox row",
            vec![
                el_s(
                    "",
                    "min-width:0;",
                    vec![title, div_t("field-hint trunc", sub)],
                ),
                right,
            ],
        )
    }

    pub fn modal_narrow(
        open: RwSignal<bool>,
        title: &'static str,
        body: impl Fn() -> AnyView + Send + Sync + 'static,
    ) -> AnyView {
        modal_narrow_boxed(open, title, std::sync::Arc::new(body))
    }

    fn modal_narrow_boxed(
        open: RwSignal<bool>,
        title: &'static str,
        body: std::sync::Arc<dyn Fn() -> AnyView + Send + Sync>,
    ) -> AnyView {
        show_if_boxed(
            Box::new(move || open.get()),
            Box::new(move || {
                let inner = body();
                view! {
                    <div class="backdrop" on:click=move |_| open.set(false)>
                        <div class="modal-card narrow" role="dialog" aria-modal="true" on:click=move |ev| ev.stop_propagation()>
                            <div class="modal-head">
                                <h3>{title}</h3>
                                {btn("btn sm", "Close", move || open.set(false))}
                            </div>
                            <div class="modal-body">{inner}</div>
                        </div>
                    </div>
                }
                .into_any()
            }),
        )
    }

    pub fn fire_post(app: AppState, ep: String, body: Value, ok_msg: &'static str, refresh: bool) {
        spawn_local(async move {
            match api_post(&ep, body).await {
                Ok(_) => {
                    if !ok_msg.is_empty() {
                        app.toast("ok", ok_msg);
                    }
                    if refresh {
                        app.trigger_refresh();
                    }
                }
                Err(e) => app.toast("danger", e.to_string()),
            }
        });
    }

    pub fn fire_post_silent(
        app: AppState,
        ep: String,
        body: Value,
        ok_msg: &'static str,
        refresh: bool,
    ) {
        spawn_local(async move {
            let _ = api_post(&ep, body).await;
            if !ok_msg.is_empty() {
                app.toast("ok", ok_msg);
            }
            if refresh {
                app.trigger_refresh();
            }
        });
    }

    pub fn fire_put_silent(app: AppState, ep: String, body: Value, refresh: bool) {
        spawn_local(async move {
            let _ = api_put(&ep, body).await;
            if refresh {
                app.trigger_refresh();
            }
        });
    }
}

use kit::*;

fn schedule_badge(it: &Value) -> (&'static str, String) {
    if b_field(it, &["_radar"]) {
        (
            "violet",
            format!("Radar · Heat {}", i_field(it, &["heat_score", "heat"])),
        )
    } else if b_field(it, &["has_file", "downloaded"]) {
        ("ok", "Downloaded".to_string())
    } else {
        ("info", "Scheduled".to_string())
    }
}

fn cal_cell_view(
    day: String,
    arr: Vec<Value>,
    active: bool,
    selected_day: RwSignal<String>,
) -> AnyView {
    let d_click = day.clone();
    let count = arr.len().to_string();
    let pills: Vec<AnyView> = arr
        .into_iter()
        .take(4)
        .map(|it| {
            let t = s_field(&it, &["series_title", "title"]).to_string();
            let cls = if b_field(&it, &["_radar"]) {
                "cal-pill radar"
            } else if b_field(&it, &["has_file", "downloaded"]) {
                "cal-pill downloaded"
            } else {
                "cal-pill"
            };
            el(cls, vec![sensitive(t)])
        })
        .collect();
    let cls = if active {
        "cal-cell selected"
    } else {
        "cal-cell"
    };
    view! {
        <div
            class=cls
            style="border:1px solid var(--border-subtle);border-radius:var(--radius-sm);"
            on:click=move |_| selected_day.set(d_click.clone())
        >
            <div class="row"><strong class="mono">{day}</strong><span class="badge">{count}</span></div>
            {pills}
        </div>
    }
    .into_any()
}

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
                let _ = events.try_set(arr_field(&v, &["events", "items"]).to_vec());
            }
        });
    });

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        if !app.module_active("horizon") {
            horizon_premieres.set(Vec::new());
            horizon_next.set(Vec::new());
            horizon_conflicts.set(Vec::new());
            horizon_recent.set(Vec::new());
            return;
        }
        spawn_local(async move {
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
                let _ = horizon_premieres.try_set(list);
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
                let _ = horizon_next.try_set(list);
            }
            if let Ok(v) = api_get("/api/v1/horizon/conflicts").await {
                let _ = horizon_conflicts.try_set(arr_field(&v, &["conflicts", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/horizon/recent").await {
                let _ = horizon_recent.try_set(arr_field(&v, &["items", "recent"]).to_vec());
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

    let export_ics = move || {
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

    let toolbar = el(
        "toolbar",
        vec![
            el(
                "toolbar-group",
                vec![
                    segmented(
                        vec![
                            ("month", "Month"),
                            ("week", "Week"),
                            ("agenda", "Agenda"),
                            ("forecast", "Horizon"),
                        ],
                        view_mode,
                    ),
                    segmented(
                        vec![("all", "all"), ("tv", "tv"), ("movie", "movie")],
                        kind_filter,
                    ),
                ],
            ),
            el(
                "toolbar-group",
                vec![
                    input_sig(
                        "search",
                        "input-sm",
                        "width:200px;",
                        "Filter title, episode...",
                        search,
                    ),
                    btn_dyn(
                        || "btn sm",
                        move || !app.module_active("horizon"),
                        move || format!("Radar Ops ({})", horizon_conflicts.get().len()),
                        move || radar_drawer_open.set(true),
                    ),
                    btn("btn sm", "Export .ics", export_ics),
                ],
            ),
        ],
    );

    let main_card = el(
        "card",
        vec![
            el(
                "row",
                vec![
                    el(
                        "flex wrap",
                        vec![
                            span_t("field-label", "Horizon Radar Overlay".to_string()),
                            segmented(
                                vec![("off", "off"), ("premieres", "premieres"), ("all", "all")],
                                horizon_mode,
                            ),
                        ],
                    ),
                    btn_dyn(
                        || "btn sm primary",
                        move || !app.module_active("horizon"),
                        move || {
                            if app.module_active("horizon") {
                                "Sync Horizon Sources".to_string()
                            } else {
                                "Horizon Disabled".to_string()
                            }
                        },
                        move || {
                            fire_post(
                                app,
                                "/api/v1/horizon/sync".to_string(),
                                json!({}),
                                "Horizon synced",
                                true,
                            );
                        },
                    ),
                ],
            ),
            dyn_v(move || {
                let vm = view_mode.get();
                if vm == "forecast" && !app.module_active("horizon") {
                    return empty_state(
                        "Horizon Radar module is disabled",
                        "Enable [modules] horizon in Settings → Setup & Modules to track upcoming premieres.",
                    );
                }
                let mut list = merged_items();
                if list.is_empty() {
                    return empty_state(
                        "No scheduled releases in view",
                        "Adjust filters or sync Horizon sources.",
                    );
                }
                match vm.as_str() {
                    "agenda" | "forecast" => {
                        if vm == "forecast" {
                            list.retain(|it| b_field(it, &["_radar"]));
                        }
                        list.sort_by_key(schedule_date_str);
                        let rows: Vec<AnyView> = list
                            .into_iter()
                            .take(250)
                            .map(|it| {
                                let date = schedule_date_str(&it);
                                let title = s_field(&it, &["series_title", "title"]).to_string();
                                let sub = schedule_detail_str(&it);
                                let (tone, lbl) = schedule_badge(&it);
                                tr_cells(vec![
                                    td_t(
                                        "mono",
                                        if date.is_empty() {
                                            "TBD".to_string()
                                        } else {
                                            date
                                        },
                                    ),
                                    td_v("", sensitive(title)),
                                    td_t("field-hint", sub),
                                    td_v("", status_badge(tone, lbl)),
                                ])
                            })
                            .collect();
                        table_view(&["Date", "Title", "Detail", "Status / Heat"], rows)
                    }
                    _ => {
                        let mut by_day = BTreeMap::<String, Vec<Value>>::new();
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
                        let cells: Vec<AnyView> = by_day
                            .into_iter()
                            .map(|(day, arr)| {
                                let active = active_day == day;
                                cal_cell_view(day, arr, active, selected_day)
                            })
                            .collect();
                        let inspector_rows: Vec<AnyView> = day_items
                            .into_iter()
                            .map(|it| {
                                let (tone, lbl) = schedule_badge(&it);
                                let title = s_field(&it, &["series_title", "title"]).to_string();
                                subbox_row(
                                    el_s(
                                        "trunc sensitive-text",
                                        "font-weight:600;",
                                        vec![sensitive(title)],
                                    ),
                                    schedule_detail_str(&it),
                                    status_badge(tone, lbl),
                                )
                            })
                            .collect();
                        el(
                            "cal-layout",
                            vec![
                                el("auto-grid", cells),
                                el(
                                    "card",
                                    vec![
                                        div_t(
                                            "card-title",
                                            format!("Day Inspector — {active_day} ({day_count})"),
                                        ),
                                        el("stack", inspector_rows),
                                    ],
                                ),
                            ],
                        )
                    }
                }
            }),
        ],
    );

    let radar_drawer = show_if(
        move || radar_drawer_open.get(),
        move || {
            let head_btns = el(
                "flex",
                vec![
                    btn("btn sm", "Curate Dry", move || {
                        fire_post_silent(
                            app,
                            "/api/v1/horizon/curate".to_string(),
                            json!({ "dry_run": true }),
                            "Curate dry-run complete",
                            false,
                        );
                    }),
                    btn("btn sm primary", "Curate Apply", move || {
                        fire_post_silent(
                            app,
                            "/api/v1/horizon/curate".to_string(),
                            json!({ "dry_run": false }),
                            "Curate applied",
                            true,
                        );
                    }),
                    btn("btn sm", "Close", move || radar_drawer_open.set(false)),
                ],
            );
            let tab_btns = el(
                "subnav-tabs",
                vec![
                    btn_dyn(
                        move || {
                            if radar_tab.get() == "recent" {
                                "subnav-tab active"
                            } else {
                                "subnav-tab"
                            }
                        },
                        || false,
                        || "Recent Additions".to_string(),
                        move || radar_tab.set("recent".to_string()),
                    ),
                    btn_dyn(
                        move || {
                            if radar_tab.get() == "conflicts" {
                                "subnav-tab active"
                            } else {
                                "subnav-tab"
                            }
                        },
                        || false,
                        || "Conflicts".to_string(),
                        move || radar_tab.set("conflicts".to_string()),
                    ),
                ],
            );
            let body = dyn_v(move || {
                let list = if radar_tab.get() == "conflicts" {
                    horizon_conflicts.get()
                } else {
                    horizon_recent.get()
                };
                if list.is_empty() {
                    return empty_state("Nothing in queue", "");
                }
                let cards: Vec<AnyView> = list
                    .into_iter()
                    .map(|it| {
                        let title =
                            s_field(&it, &["title", "series_title", "name", "id"]).to_string();
                        let sub =
                            s_field(&it, &["reason", "status", "source", "air_date"]).to_string();
                        let mut head_kids = vec![strong_cls(
                            "sensitive-text",
                            if title.is_empty() {
                                "Radar Item".to_string()
                            } else {
                                title
                            },
                        )];
                        if !sub.is_empty() {
                            head_kids.push(span_t("badge info", sub));
                        }
                        el("card", vec![el("row", head_kids), structured(it, "", true)])
                    })
                    .collect();
                cards.into_any()
            });
            view! {
                <div class="drawer-backdrop" on:click=move |_| radar_drawer_open.set(false)>
                    <aside class="drawer-panel wide" role="dialog" aria-modal="true" on:click=move |ev| ev.stop_propagation()>
                        <div class="drawer-head">
                            <div><h3>"Horizon Radar Ops"</h3><div class="card-sub">"Recent discoveries, source conflicts & curation"</div></div>
                            {head_btns}
                        </div>
                        <div class="subnav-bar" style="padding:8px 20px;">{tab_btns}</div>
                        <div class="drawer-body">{body}</div>
                    </aside>
                </div>
            }
            .into_any()
        },
    );

    el("page-wrap", vec![toolbar, main_card, radar_drawer])
}
