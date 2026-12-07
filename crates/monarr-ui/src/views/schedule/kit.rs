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

#[allow(dead_code)]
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

#[allow(dead_code)]
pub fn btn_title(
    cls: &'static str,
    label: &'static str,
    title: &'static str,
    on_click: impl Fn() + 'static,
) -> AnyView {
    btn_aria_boxed(
        cls,
        label.to_string(),
        String::new(),
        title.to_string(),
        false,
        Box::new(on_click),
    )
}

#[allow(dead_code)]
pub fn btn_aria(
    cls: &'static str,
    label: String,
    aria_label: String,
    title: String,
    disabled: bool,
    on_click: impl Fn() + 'static,
) -> AnyView {
    btn_aria_boxed(cls, label, aria_label, title, disabled, Box::new(on_click))
}

fn btn_boxed(cls: &'static str, label: String, disabled: bool, on_click: Box<dyn Fn()>) -> AnyView {
    view! {
        <button class=cls type="button" disabled=disabled on:click=move |_| on_click()>{label}</button>
    }
    .into_any()
}

#[allow(dead_code)]
fn btn_aria_boxed(
    cls: &'static str,
    label: String,
    aria_label: String,
    title: String,
    disabled: bool,
    on_click: Box<dyn Fn()>,
) -> AnyView {
    let aria_opt = (!aria_label.is_empty()).then_some(aria_label);
    let title_opt = (!title.is_empty()).then_some(title);
    view! {
        <button
            class=cls
            type="button"
            disabled=disabled
            aria-label=aria_opt
            title=title_opt
            on:click=move |_| on_click()
        >{label}</button>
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

pub fn segmented(items: Vec<(&'static str, &'static str)>, active: RwSignal<String>) -> AnyView {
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

fn fire_json(
    app: AppState,
    use_put: bool,
    ep: String,
    body: Value,
    ok_msg: &'static str,
    refresh: bool,
) {
    spawn_local(async move {
        let res = if use_put {
            api_put(&ep, body).await
        } else {
            api_post(&ep, body).await
        };
        match res {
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

pub fn fire_post(app: AppState, ep: String, body: Value, ok_msg: &'static str, refresh: bool) {
    fire_json(app, false, ep, body, ok_msg, refresh);
}

pub fn fire_post_silent(
    app: AppState,
    ep: String,
    body: Value,
    ok_msg: &'static str,
    refresh: bool,
) {
    fire_json(app, false, ep, body, ok_msg, refresh);
}

#[allow(dead_code)]
pub fn fire_put_silent(app: AppState, ep: String, body: Value, refresh: bool) {
    fire_json(app, true, ep, body, "", refresh);
}
