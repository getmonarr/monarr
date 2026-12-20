use crate::components::dom::{self, IconKind};
use crate::json_lite::Value;
use leptos::prelude::*;

pub fn empty() -> AnyView {
    dom::empty()
}

fn apply_cssom_style(el: &web_sys::HtmlElement, style: &str) {
    let decl = el.style();
    for part in style.split(';') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((raw_prop, raw_val)) = trimmed.split_once(':') else {
            continue;
        };
        let prop = raw_prop.trim();
        let val = raw_val.trim();
        if prop.is_empty() || val.is_empty() {
            continue;
        }
        if let Some(stripped) = val.strip_suffix("!important") {
            let _ = decl.set_property_with_priority(prop, stripped.trim(), "important");
        } else {
            let _ = decl.set_property(prop, val);
        }
    }
}

pub fn el_s(cls: &'static str, style: &'static str, kids: Vec<AnyView>) -> AnyView {
    if style.is_empty() {
        return view! { <div class=cls>{kids}</div> }.into_any();
    }
    let node_ref = NodeRef::<leptos::html::Div>::new();
    node_ref.on_load(move |el| {
        let html: &web_sys::HtmlElement = el.as_ref();
        apply_cssom_style(html, style);
    });
    view! { <div class=cls node_ref=node_ref>{kids}</div> }.into_any()
}

pub fn div_ts(cls: &'static str, style: &'static str, text: String) -> AnyView {
    if style.is_empty() {
        return view! { <div class=cls>{text}</div> }.into_any();
    }
    let node_ref = NodeRef::<leptos::html::Div>::new();
    node_ref.on_load(move |el| {
        let html: &web_sys::HtmlElement = el.as_ref();
        apply_cssom_style(html, style);
    });
    view! { <div class=cls node_ref=node_ref>{text}</div> }.into_any()
}

pub fn span_kids(cls: &'static str, kids: Vec<AnyView>) -> AnyView {
    dom::span_kids(cls, kids)
}

pub fn strong_cls(cls: &'static str, text: String) -> AnyView {
    dom::strong_cls(cls, text)
}

pub fn text(s: &'static str) -> AnyView {
    dom::text(s)
}

pub fn status_badge(tone: &'static str, label: String) -> AnyView {
    dom::status_badge(tone, label)
}

pub fn kpi_card(label: &'static str, value: String, detail: String) -> AnyView {
    dom::kpi_card(label, value, detail)
}

pub fn empty_state(title: &'static str, detail: &'static str) -> AnyView {
    dom::empty_state(title, detail)
}

pub fn sensitive(text: String) -> AnyView {
    dom::sensitive(text)
}

pub fn structured(value: Value, empty_hint: &'static str, show_raw: bool) -> AnyView {
    dom::structured(value, empty_hint, show_raw)
}

pub fn icon(kind: IconKind, size: u32) -> AnyView {
    dom::icon(kind, size)
}

pub fn btn_title(
    cls: &'static str,
    label: &'static str,
    title: &'static str,
    on_click: impl Fn() + 'static,
) -> AnyView {
    dom::btn_aria_boxed(
        cls,
        label.to_string(),
        String::new(),
        title.to_string(),
        false,
        Box::new(on_click),
    )
}

pub fn btn_aria(
    cls: &'static str,
    label: String,
    aria_label: String,
    title: String,
    disabled: bool,
    on_click: impl Fn() + 'static,
) -> AnyView {
    dom::btn_aria(cls, label, aria_label, title, disabled, on_click)
}

pub fn btn_dyn(
    cls: impl Fn() -> &'static str + Send + Sync + 'static,
    disabled: impl Fn() -> bool + Send + Sync + 'static,
    label: impl Fn() -> String + Send + Sync + 'static,
    on_click: impl Fn() + 'static,
) -> AnyView {
    dom::btn_dyn(cls, disabled, label, on_click)
}

pub fn btn_icon(
    cls: &'static str,
    ico: IconKind,
    size: u32,
    label: &'static str,
    on_click: impl Fn() + 'static,
) -> AnyView {
    dom::btn_icon(cls, ico, size, label, on_click)
}

pub fn input_sig(
    kind: &'static str,
    cls: &'static str,
    style: &'static str,
    placeholder: &'static str,
    sig: RwSignal<String>,
) -> AnyView {
    if style.is_empty() {
        return dom::input_sig(kind, cls, placeholder, sig);
    }
    let node_ref = NodeRef::<leptos::html::Input>::new();
    node_ref.on_load(move |el| {
        let html: &web_sys::HtmlElement = el.as_ref();
        apply_cssom_style(html, style);
    });
    view! {
        <input
            type=kind
            class=cls
            node_ref=node_ref
            placeholder=placeholder
            prop:value=move || sig.get()
            on:input=move |ev| sig.set(event_target_value(&ev))
        />
    }
    .into_any()
}

pub fn card_head(title: &'static str, sub: &'static str, right: Vec<AnyView>) -> AnyView {
    dom::card_head(title, sub, right)
}

pub fn segmented_cb(
    items: Vec<(&'static str, &'static str)>,
    active: RwSignal<String>,
    on_pick: impl Fn(&str) + 'static,
) -> AnyView {
    dom::segmented_cb(items, active, on_pick)
}

pub fn table_view(headers: &[&'static str], rows: Vec<AnyView>) -> AnyView {
    dom::table_view(headers, rows)
}

pub fn tr_cells(cells: Vec<AnyView>) -> AnyView {
    dom::tr_cells(cells)
}

pub fn td_v(cls: &'static str, child: AnyView) -> AnyView {
    dom::td_v(cls, child)
}

pub fn td_t(cls: &'static str, text: String) -> AnyView {
    dom::td_t(cls, text)
}
