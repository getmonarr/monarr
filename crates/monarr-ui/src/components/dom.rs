pub use crate::api::{api_post, api_put, cat2, fmt_fixed0, fmt_fixed1};
pub use crate::components::icons::{icon, IconKind};
pub use crate::components::primitives::{
    badge_icon, empty_state, kpi_card, kpi_tone, raw_json, score_breakdown, sensitive,
    status_badge, structured,
};
use crate::json_lite::Value;
use crate::state::AppState;
use leptos::prelude::*;
use std::rc::Rc;
use std::sync::Arc;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

#[inline(never)]
pub fn sig_str(s: &str) -> RwSignal<String> {
    RwSignal::new(s.to_string())
}

#[inline(never)]
pub fn sig_bool(v: bool) -> RwSignal<bool> {
    RwSignal::new(v)
}

#[inline(never)]
pub fn sig_vals() -> RwSignal<Vec<Value>> {
    RwSignal::new(Vec::new())
}

#[inline(never)]
pub fn sig_null() -> RwSignal<Value> {
    RwSignal::new(Value::Null)
}

#[inline(never)]
pub fn sig_opt_str() -> RwSignal<Option<String>> {
    RwSignal::new(None)
}

#[inline(never)]
pub fn sig_u64(v: u64) -> RwSignal<u64> {
    RwSignal::new(v)
}

#[inline(never)]
pub fn sig_usize(v: usize) -> RwSignal<usize> {
    RwSignal::new(v)
}

#[inline(never)]
pub fn sig_opt_val() -> RwSignal<Option<Value>> {
    RwSignal::new(None)
}

#[inline(never)]
pub fn sig_set_str() -> RwSignal<std::collections::BTreeSet<String>> {
    RwSignal::new(std::collections::BTreeSet::new())
}

#[inline(never)]
pub fn empty() -> AnyView {
    ().into_any()
}

/// TMDB sends ISO codes, TVMaze and the channel directory also send names.
/// Use the browser's language tables without loading an admin-only catalog.
pub fn language_name(raw: &str) -> String {
    let raw = raw.trim();
    if matches!(
        raw.to_ascii_lowercase().as_str(),
        "" | "und" | "xx" | "unknown"
    ) {
        return String::new();
    }
    if !(2..=3).contains(&raw.len()) || !raw.bytes().all(|b| b.is_ascii_alphabetic()) {
        return raw.to_owned();
    }
    #[cfg(target_arch = "wasm32")]
    {
        use js_sys::Intl::{DisplayNames, DisplayNamesOptions, DisplayNamesType};
        thread_local! {
            static LANGUAGES: DisplayNames = {
                let options = DisplayNamesOptions::new();
                options.set_type(DisplayNamesType::Language);
                DisplayNames::new(&js_sys::Array::of1(&"en".into()), &options)
            };
        }
        if let Some(name) = LANGUAGES.with(|names| names.of(raw)) {
            return name.into();
        }
    }
    raw.to_ascii_uppercase()
}

pub fn original_language(row: &Value) -> String {
    language_name(crate::api::s_field(
        row,
        &["original_language", "originalLanguage", "language"],
    ))
}

/// Display hints only. Never infer a subtitle language or a download preference
/// from a country. Explicit regions win, and shared flags retain a short code.
pub fn language_symbol(code: &str, tag: &str) -> String {
    const REGIONS: &str = "af:za am:et ar:sa az:az be:by bg:bg bn:bd bs:ba ca:es cs:cz cy:gb \
        da:dk de:de el:gr en:gb es:es et:ee eu:es fa:ir fi:fi fil:ph fr:fr ga:ie gl:es \
        gu:in he:il hi:in hr:hr hu:hu hy:am id:id is:is it:it ja:jp ka:ge kk:kz km:kh \
        kn:in ko:kr ky:kg lo:la lt:lt lv:lv mk:mk ml:in mn:mn mr:in ms:my my:mm ne:np \
        nl:nl no:no nb:no nn:no pa:in pl:pl pt:pt ro:ro ru:ru si:lk sk:sk sl:si sq:al \
        sr:rs sv:se sw:tz ta:in te:in th:th tl:ph tr:tr uk:ua ur:pk uz:uz vi:vn \
        zh:cn cmn:cn yue:hk zu:za";
    let code = code.to_ascii_lowercase();
    let explicit = tag
        .split(['-', '_'])
        .skip(1)
        .take_while(|part| part.len() > 1)
        .find(|part| part.len() == 2 && part.bytes().all(|b| b.is_ascii_alphabetic()));
    let region = explicit.or_else(|| {
        REGIONS.split_ascii_whitespace().find_map(|pair| {
            let (lang, country) = pair.split_once(':')?;
            (lang == code).then_some(country)
        })
    });
    let Some(country) = region else {
        return code.to_ascii_uppercase();
    };
    let mut symbol: String = country
        .bytes()
        .filter_map(|c| char::from_u32(0x1f1e6 + u32::from(c.to_ascii_uppercase() - b'A')))
        .collect();
    if explicit.is_some()
        || matches!(
            code.as_str(),
            "ca" | "cy"
                | "eu"
                | "gl"
                | "gu"
                | "kn"
                | "ml"
                | "mr"
                | "nb"
                | "nn"
                | "pa"
                | "ta"
                | "te"
                | "tl"
                | "zu"
                | "cmn"
                | "yue"
        )
    {
        symbol.push(' ');
        symbol.push_str(&code.to_ascii_uppercase());
    }
    symbol
}

pub fn dyn_v(f: impl Fn() -> AnyView + Send + Sync + 'static) -> AnyView {
    dyn_v_boxed(Box::new(f))
}

#[inline(never)]
pub fn dyn_v_boxed(f: Box<dyn Fn() -> AnyView + Send + Sync>) -> AnyView {
    view! { {move || f()} }.into_any()
}

pub fn show_if(
    when: impl Fn() -> bool + Send + Sync + 'static,
    body: impl Fn() -> AnyView + Send + Sync + 'static,
) -> AnyView {
    show_if_boxed(Box::new(when), Box::new(body))
}

#[inline(never)]
pub fn show_if_boxed(
    when: Box<dyn Fn() -> bool + Send + Sync>,
    body: Box<dyn Fn() -> AnyView + Send + Sync>,
) -> AnyView {
    let memo = Memo::new(move |_| when());
    view! { {move || if memo.get() { body() } else { ().into_any() }} }.into_any()
}

#[inline(never)]
pub fn el(cls: &'static str, kids: Vec<AnyView>) -> AnyView {
    view! { <div class=cls>{kids}</div> }.into_any()
}

#[inline(never)]
pub fn el0(cls: &'static str) -> AnyView {
    el(cls, Vec::new())
}

#[inline(never)]
pub fn el1(cls: &'static str, a: AnyView) -> AnyView {
    el(cls, vec![a])
}

#[inline(never)]
pub fn el2(cls: &'static str, a: AnyView, b: AnyView) -> AnyView {
    el(cls, vec![a, b])
}

#[inline(never)]
pub fn el3(cls: &'static str, a: AnyView, b: AnyView, c: AnyView) -> AnyView {
    el(cls, vec![a, b, c])
}

#[inline(never)]
pub fn el4(cls: &'static str, a: AnyView, b: AnyView, c: AnyView, d: AnyView) -> AnyView {
    el(cls, vec![a, b, c, d])
}

pub fn el_cls_dyn(
    cls: impl Fn() -> &'static str + Send + Sync + 'static,
    kids: Vec<AnyView>,
) -> AnyView {
    el_cls_dyn_boxed(Box::new(cls), kids)
}

#[inline(never)]
pub fn el_cls_dyn_boxed(
    cls: Box<dyn Fn() -> &'static str + Send + Sync>,
    kids: Vec<AnyView>,
) -> AnyView {
    view! { <div class=cls>{kids}</div> }.into_any()
}

#[inline(never)]
pub fn el_title(cls: &'static str, title: String, kids: Vec<AnyView>) -> AnyView {
    let t = (!title.is_empty()).then_some(title);
    view! { <div class=cls title=t>{kids}</div> }.into_any()
}

#[inline(never)]
pub fn el_role(
    cls: &'static str,
    role: &'static str,
    aria_label: String,
    aria_hidden: bool,
    kids: Vec<AnyView>,
) -> AnyView {
    let r = (!role.is_empty()).then_some(role);
    let a = (!aria_label.is_empty()).then_some(aria_label);
    let h = aria_hidden.then_some("true");
    view! { <div class=cls role=r aria-label=a aria-hidden=h>{kids}</div> }.into_any()
}

#[inline(never)]
pub fn el_click(cls: &'static str, on_click: Box<dyn Fn()>, kids: Vec<AnyView>) -> AnyView {
    view! { <div class=cls on:click=move |_| on_click()>{kids}</div> }.into_any()
}

#[inline(never)]
pub fn div_stop_prop(cls: &'static str, kids: Vec<AnyView>) -> AnyView {
    view! { <div class=cls on:click=move |ev| ev.stop_propagation()>{kids}</div> }.into_any()
}

#[inline(never)]
pub fn div_t(cls: &'static str, text: String) -> AnyView {
    view! { <div class=cls>{text}</div> }.into_any()
}

#[inline(never)]
pub fn div_s(cls: &'static str, text: &'static str) -> AnyView {
    div_t(cls, text.to_string())
}

#[inline(never)]
pub fn div_t_title(cls: &'static str, title: String, text: String) -> AnyView {
    let t = (!title.is_empty()).then_some(title);
    view! { <div class=cls title=t>{text}</div> }.into_any()
}

#[inline(never)]
pub fn span_t(cls: &'static str, text: String) -> AnyView {
    view! { <span class=cls>{text}</span> }.into_any()
}

#[inline(never)]
pub fn span_s(cls: &'static str, text: &'static str) -> AnyView {
    span_t(cls, text.to_string())
}

#[inline(never)]
pub fn span_t_title(cls: &'static str, title: String, text: String) -> AnyView {
    let t = (!title.is_empty()).then_some(title);
    view! { <span class=cls title=t>{text}</span> }.into_any()
}

#[inline(never)]
pub fn span_kids(cls: &'static str, kids: Vec<AnyView>) -> AnyView {
    view! { <span class=cls>{kids}</span> }.into_any()
}

#[inline(never)]
pub fn span_kids_title(cls: &'static str, title: String, kids: Vec<AnyView>) -> AnyView {
    let t = (!title.is_empty()).then_some(title);
    view! { <span class=cls title=t>{kids}</span> }.into_any()
}

#[inline(never)]
pub fn span_dyn(cls: &'static str, text: Box<dyn Fn() -> String + Send + Sync>) -> AnyView {
    view! { <span class=cls>{move || text()}</span> }.into_any()
}

#[inline(never)]
pub fn p_t(cls: &'static str, text: String) -> AnyView {
    view! { <p class=cls>{text}</p> }.into_any()
}

#[inline(never)]
pub fn p_s(cls: &'static str, text: &'static str) -> AnyView {
    p_t(cls, text.to_string())
}

#[inline(never)]
pub fn strong_t(text: String) -> AnyView {
    view! { <strong>{text}</strong> }.into_any()
}

#[inline(never)]
pub fn strong_s(text: &'static str) -> AnyView {
    strong_t(text.to_string())
}

#[inline(never)]
pub fn strong_cls(cls: &'static str, text: String) -> AnyView {
    view! { <strong class=cls>{text}</strong> }.into_any()
}

#[inline(never)]
pub fn strong_cls_s(cls: &'static str, text: &'static str) -> AnyView {
    strong_cls(cls, text.to_string())
}

#[inline(never)]
pub fn badge_s(tone: &'static str, label: &'static str) -> AnyView {
    status_badge(tone, label.to_string())
}

#[inline(never)]
pub fn h2_cls(cls: &'static str, kids: Vec<AnyView>) -> AnyView {
    view! { <h2 class=cls>{kids}</h2> }.into_any()
}

#[inline(never)]
pub fn h3_t(cls: &'static str, text: String) -> AnyView {
    view! { <h3 class=cls>{text}</h3> }.into_any()
}

#[inline(never)]
pub fn h3_s(cls: &'static str, text: &'static str) -> AnyView {
    h3_t(cls, text.to_string())
}

#[inline(never)]
pub fn h3_dyn(text: Box<dyn Fn() -> String + Send + Sync>) -> AnyView {
    view! { <h3>{move || text()}</h3> }.into_any()
}

#[inline(never)]
pub fn text(s: &'static str) -> AnyView {
    s.into_any()
}

#[inline(never)]
pub fn text_s(s: String) -> AnyView {
    s.into_any()
}

#[inline(never)]
pub fn pre_code(content: String) -> AnyView {
    view! { <pre class="code-block sensitive-text">{content}</pre> }.into_any()
}

#[inline(never)]
pub fn pre_dyn(cls: &'static str, text: Box<dyn Fn() -> String + Send + Sync>) -> AnyView {
    view! { <pre class=cls>{move || text()}</pre> }.into_any()
}

#[inline(never)]
pub fn section(cls: &'static str, kids: Vec<AnyView>) -> AnyView {
    view! { <section class=cls>{kids}</section> }.into_any()
}

#[inline(never)]
pub fn article(cls: &'static str, kids: Vec<AnyView>) -> AnyView {
    view! { <article class=cls>{kids}</article> }.into_any()
}

#[inline(never)]
pub fn aside_card(cls: &'static str, aria_label: &'static str, kids: Vec<AnyView>) -> AnyView {
    view! { <aside class=cls aria-label=aria_label>{kids}</aside> }.into_any()
}

#[inline(never)]
pub fn img(cls: &'static str, src: String, alt: String, lazy: bool) -> AnyView {
    let loading = lazy.then_some("lazy");
    view! { <img class=cls src=src alt=alt loading=loading /> }.into_any()
}

#[inline(never)]
pub fn ext_link(cls: &'static str, href: String, label: &'static str) -> AnyView {
    view! {
        <a class=cls href=href target="_blank" rel="noopener noreferrer">{label}</a>
    }
    .into_any()
}

#[inline(never)]
pub fn details_box(
    cls: &'static str,
    sum_cls: &'static str,
    summary: AnyView,
    body: Vec<AnyView>,
) -> AnyView {
    details_box_open(cls, sum_cls, false, summary, body)
}

#[inline(never)]
pub fn details_box_open(
    cls: &'static str,
    sum_cls: &'static str,
    open: bool,
    summary: AnyView,
    body: Vec<AnyView>,
) -> AnyView {
    view! {
        <details class=cls open=open>
            <summary class=sum_cls>{summary}</summary>
            {body}
        </details>
    }
    .into_any()
}

#[inline(never)]
pub fn fieldset_dis(
    cls: &'static str,
    disabled: Box<dyn Fn() -> bool + Send + Sync>,
    body: Vec<AnyView>,
) -> AnyView {
    view! {
        <fieldset class=cls disabled=disabled>{body}</fieldset>
    }
    .into_any()
}

#[inline(never)]
pub fn label_for_dyn(for_id: String, text: String) -> AnyView {
    view! { <label class="field-label" for=for_id>{text}</label> }.into_any()
}

#[inline(never)]
pub fn input_num_aria(
    cls: Box<dyn Fn() -> &'static str + Send + Sync>,
    step: &'static str,
    min: &'static str,
    ph: &'static str,
    aria: String,
    value: Box<dyn Fn() -> String + Send + Sync>,
    on_input: Box<dyn Fn(String)>,
) -> AnyView {
    let min_opt = (!min.is_empty()).then_some(min);
    let step_opt = (!step.is_empty()).then_some(step);
    let ph_opt = (!ph.is_empty()).then_some(ph);
    view! {
        <input
            type="number"
            class=cls
            min=min_opt
            step=step_opt
            placeholder=ph_opt
            aria-label=aria
            prop:value=value
            on:input=move |ev| on_input(event_target_value(&ev))
        />
    }
    .into_any()
}

#[inline(never)]
pub fn progress_track(fill_cls: &'static str, pct: f64) -> AnyView {
    let w = cat2(&fmt_fixed1(pct.clamp(0.0, 100.0)), "%");
    view! {
        <div class="progress-track">
            <div class=fill_cls style:width=w></div>
        </div>
    }
    .into_any()
}

#[inline(never)]
pub fn progress_bar(
    pct: f64,
    track_cls: &'static str,
    tone: &'static str,
    now: i64,
    max: i64,
) -> AnyView {
    let fill_cls = if tone.is_empty() {
        "progress-fill".to_string()
    } else {
        cat2("progress-fill ", tone)
    };
    let w = cat2(&fmt_fixed1(pct.clamp(0.0, 100.0)), "%");
    view! {
        <div
            class=track_cls
            role="progressbar"
            aria-valuemin="0"
            aria-valuenow=now.max(0).to_string()
            aria-valuemax=max.max(1).to_string()
        >
            <div class=fill_cls style:width=w></div>
        </div>
    }
    .into_any()
}

#[inline(never)]
pub fn progress_bar_i(fill_cls: &'static str, pct: i64) -> AnyView {
    let w = cat2(&pct.clamp(0, 100).to_string(), "%");
    view! {
        <div class="progress-track">
            <div class=fill_cls style:width=w></div>
        </div>
    }
    .into_any()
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

#[inline(never)]
pub fn btn_boxed(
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

#[inline(never)]
pub fn btn_aria_boxed(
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

#[inline(never)]
pub fn btn_dis_fn(
    cls: &'static str,
    label: &'static str,
    disabled: Box<dyn Fn() -> bool + Send + Sync>,
    title: &'static str,
    on_click: Box<dyn Fn()>,
) -> AnyView {
    let t = (!title.is_empty()).then_some(title);
    view! {
        <button class=cls type="button" disabled=disabled title=t on:click=move |_| on_click()>
            {label}
        </button>
    }
    .into_any()
}

pub fn btn_busy(
    cls: &'static str,
    label: &'static str,
    busy: RwSignal<bool>,
    on_click: impl Fn() + 'static,
) -> AnyView {
    btn_busy_boxed(cls, label, busy, Box::new(on_click))
}

#[inline(never)]
fn btn_busy_boxed(
    cls: &'static str,
    label: &'static str,
    busy: RwSignal<bool>,
    on_click: Box<dyn Fn()>,
) -> AnyView {
    btn_dyn_boxed(
        Box::new(move || cls),
        Box::new(move || busy.get()),
        Box::new(move || label.to_string()),
        on_click,
    )
}

#[inline(never)]
pub fn btn_busy_lbl(
    cls: &'static str,
    idle: &'static str,
    busy_lbl: &'static str,
    busy: Box<dyn Fn() -> bool + Send + Sync>,
    on_click: Box<dyn Fn()>,
) -> AnyView {
    let b = Arc::new(busy);
    let b1 = b.clone();
    btn_dyn_boxed(
        Box::new(move || cls),
        Box::new(move || b1()),
        Box::new(move || if b() { busy_lbl } else { idle }.to_string()),
        on_click,
    )
}

#[inline(never)]
pub fn btn_busy_dis(
    cls: &'static str,
    idle: &'static str,
    busy_lbl: &'static str,
    busy: Box<dyn Fn() -> bool + Send + Sync>,
    disabled: Box<dyn Fn() -> bool + Send + Sync>,
    on_click: Box<dyn Fn()>,
) -> AnyView {
    btn_dyn_boxed(
        Box::new(move || cls),
        disabled,
        Box::new(move || if busy() { busy_lbl } else { idle }.to_string()),
        on_click,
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

#[inline(never)]
pub fn btn_dyn_boxed(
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

#[inline(never)]
pub fn btn_dyn_title(
    cls: &'static str,
    disabled: Box<dyn Fn() -> bool + Send + Sync>,
    title: Box<dyn Fn() -> &'static str + Send + Sync>,
    label: Box<dyn Fn() -> String + Send + Sync>,
    on_click: Box<dyn Fn()>,
) -> AnyView {
    view! {
        <button
            class=cls
            type="button"
            disabled=disabled
            title=title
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

#[inline(never)]
fn btn_icon_boxed(
    cls: &'static str,
    ico: IconKind,
    size: u32,
    label: &'static str,
    on_click: Box<dyn Fn()>,
) -> AnyView {
    btn_icon_dis(
        cls,
        ico,
        size,
        Box::new(move || label.to_string()),
        Box::new(|| false),
        on_click,
    )
}

#[inline(never)]
pub fn btn_icon_dis(
    cls: &'static str,
    ico: IconKind,
    size: u32,
    label: Box<dyn Fn() -> String + Send + Sync>,
    disabled: Box<dyn Fn() -> bool + Send + Sync>,
    on_click: Box<dyn Fn()>,
) -> AnyView {
    view! {
        <button class=cls type="button" disabled=disabled on:click=move |_| on_click()>
            {icon(ico, size)}
            <span>{move || label()}</span>
        </button>
    }
    .into_any()
}

#[inline(never)]
pub fn btn_kids(
    cls: &'static str,
    title: String,
    aria: String,
    on_click: Box<dyn Fn()>,
    kids: Vec<AnyView>,
) -> AnyView {
    let t = (!title.is_empty()).then_some(title);
    let a = (!aria.is_empty()).then_some(aria);
    view! {
        <button
            class=cls
            type="button"
            title=t
            aria-label=a
            on:click=move |_| on_click()
        >{kids}</button>
    }
    .into_any()
}

#[inline(never)]
pub fn tab_btn_dyn(
    selected: Box<dyn Fn() -> bool + Send + Sync>,
    label: Box<dyn Fn() -> String + Send + Sync>,
    on_click: Box<dyn Fn()>,
) -> AnyView {
    let sel = Arc::new(selected);
    let s1 = sel.clone();
    view! {
        <button
            type="button"
            role="tab"
            aria-selected=move || if s1() { "true" } else { "false" }
            class=move || if sel() { "seg-btn active" } else { "seg-btn" }
            on:click=move |_| on_click()
        >{move || label()}</button>
    }
    .into_any()
}

#[inline(never)]
pub fn tab_btn(active: RwSignal<String>, key: &'static str, label: &'static str) -> AnyView {
    tab_btn_dyn(
        Box::new(move || active.get() == key),
        Box::new(move || label.to_string()),
        Box::new(move || active.set(key.to_string())),
    )
}

#[inline(never)]
pub fn btn_pressed_dyn(
    cls: &'static str,
    active_cls: &'static str,
    pressed: Box<dyn Fn() -> bool + Send + Sync>,
    label: String,
    on_click: Box<dyn Fn()>,
) -> AnyView {
    let p = Arc::new(pressed);
    let p1 = p.clone();
    view! {
        <button
            type="button"
            class=move || if !active_cls.is_empty() && p() { active_cls } else { cls }
            aria-pressed=move || if p1() { "true" } else { "false" }
            on:click=move |_| on_click()
        >{label}</button>
    }
    .into_any()
}

#[inline(never)]
pub fn btn_expanded_kids(
    cls: &'static str,
    expanded: Box<dyn Fn() -> bool + Send + Sync>,
    on_click: Box<dyn Fn()>,
    kids: Vec<AnyView>,
) -> AnyView {
    view! {
        <button
            type="button"
            class=cls
            aria-expanded=move || if expanded() { "true" } else { "false" }
            on:click=move |_| on_click()
        >{kids}</button>
    }
    .into_any()
}

#[inline(never)]
pub fn chip_btn_dyn(
    active: Box<dyn Fn() -> bool + Send + Sync>,
    label: Box<dyn Fn() -> String + Send + Sync>,
    on_click: Box<dyn Fn()>,
) -> AnyView {
    btn_dyn_boxed(
        Box::new(move || if active() { "chip active" } else { "chip" }),
        Box::new(|| false),
        label,
        on_click,
    )
}

#[inline(never)]
pub fn seg_btn(active: RwSignal<String>, val: &'static str, label: &'static str) -> AnyView {
    btn_dyn_boxed(
        Box::new(move || {
            if active.get() == val {
                "seg-btn active"
            } else {
                "seg-btn"
            }
        }),
        Box::new(|| false),
        Box::new(move || label.to_string()),
        Box::new(move || active.set(val.to_string())),
    )
}

#[inline(never)]
pub fn subnav_tab(
    active: Box<dyn Fn() -> bool + Send + Sync>,
    label: &'static str,
    on_click: Box<dyn Fn()>,
) -> AnyView {
    let selected = Memo::new(move |_| active());
    view! {
        <button type="button" class="subnav-tab" class:active=move || selected.get()
            aria-current=move || selected.get().then_some("page")
            on:click=move |_| on_click()>
            {label}
        </button>
    }
    .into_any()
}

pub struct InputCfg {
    pub id: &'static str,
    pub cls: &'static str,
    pub min: &'static str,
    pub step: &'static str,
    pub ty: Box<dyn Fn() -> &'static str + Send + Sync>,
    pub placeholder: Box<dyn Fn() -> String + Send + Sync>,
    pub value: Box<dyn Fn() -> String + Send + Sync>,
    pub on_input: Box<dyn Fn(String)>,
    pub on_enter: Option<Box<dyn Fn()>>,
}

#[inline(never)]
pub fn input_ex(cfg: InputCfg) -> AnyView {
    let InputCfg {
        id,
        cls,
        min,
        step,
        ty,
        placeholder,
        value,
        on_input,
        on_enter,
    } = cfg;
    let id_opt = (!id.is_empty()).then_some(id);
    let min_opt = (!min.is_empty()).then_some(min);
    let step_opt = (!step.is_empty()).then_some(step);
    view! {
        <input
            id=id_opt
            class=cls
            min=min_opt
            step=step_opt
            type=ty
            placeholder=placeholder
            prop:value=value
            on:input=move |ev| on_input(event_target_value(&ev))
            on:keydown=move |ev| {
                if let Some(cb) = on_enter.as_ref() {
                    if ev.key() == "Enter" {
                        cb();
                    }
                }
            }
        />
    }
    .into_any()
}

#[inline(never)]
pub fn label_for(for_id: &'static str, text: String) -> AnyView {
    let f = (!for_id.is_empty()).then_some(for_id);
    view! { <label class="field-label" for=f>{text}</label> }.into_any()
}

#[inline(never)]
pub fn label_field(for_id: &'static str, label: &'static str, control: AnyView) -> AnyView {
    if for_id.is_empty() {
        return labelled_control(label, control);
    }
    el("field", vec![label_for(for_id, label.to_string()), control])
}

#[inline(never)]
pub fn input_sig(
    kind: &'static str,
    cls: &'static str,
    placeholder: &'static str,
    sig: RwSignal<String>,
) -> AnyView {
    input_aria(kind, cls, placeholder, "", sig, None)
}

#[inline(never)]
pub fn input_aria(
    ty: &'static str,
    cls: &'static str,
    placeholder: &'static str,
    aria_label: &'static str,
    sig: RwSignal<String>,
    on_enter: Option<Box<dyn Fn()>>,
) -> AnyView {
    let aria = (!aria_label.is_empty()).then_some(aria_label);
    view! {
        <input
            type=ty
            class=cls
            placeholder=placeholder
            aria-label=aria
            prop:value=move || sig.get()
            on:input=move |ev| sig.set(event_target_value(&ev))
            on:keydown=move |ev: web_sys::KeyboardEvent| {
                if let Some(cb) = on_enter.as_ref() {
                    if ev.key() == "Enter" {
                        ev.prevent_default();
                        cb();
                    }
                }
            }
        />
    }
    .into_any()
}

#[inline(never)]
pub fn enter_input(
    ty: Box<dyn Fn() -> &'static str + Send + Sync>,
    cls: &'static str,
    ph: &'static str,
    sig: RwSignal<String>,
    on_enter: Box<dyn Fn()>,
) -> AnyView {
    input_ex(InputCfg {
        id: "",
        cls,
        min: "",
        step: "",
        ty,
        placeholder: Box::new(move || ph.to_string()),
        value: Box::new(move || sig.get()),
        on_input: Box::new(move |v| sig.set(v)),
        on_enter: Some(on_enter),
    })
}

#[inline(never)]
pub fn num_field(
    label: &'static str,
    min: &'static str,
    step: &'static str,
    ph: &'static str,
    sig: RwSignal<String>,
) -> AnyView {
    el(
        "field",
        vec![
            label_for("", label.to_string()),
            input_ex(InputCfg {
                id: "",
                cls: "",
                min,
                step,
                ty: Box::new(|| "number"),
                placeholder: Box::new(move || ph.to_string()),
                value: Box::new(move || sig.get()),
                on_input: Box::new(move |v| sig.set(v)),
                on_enter: None,
            }),
        ],
    )
}

#[inline(never)]
pub fn file_input(
    label: &'static str,
    accept: &'static str,
    disabled: Box<dyn Fn() -> bool + Send + Sync>,
    on_file: Box<dyn Fn(web_sys::HtmlInputElement, web_sys::File)>,
) -> AnyView {
    view! {
        <input
            type="file"
            aria-label=label
            accept=accept
            disabled=disabled
            on:change=move |ev| {
                if let Some(input) = ev
                    .target()
                    .and_then(|t| t.dyn_into::<web_sys::HtmlInputElement>().ok())
                {
                    if let Some(file) = input.files().and_then(|fl| fl.get(0)) {
                        on_file(input, file);
                    }
                }
            }
        />
    }
    .into_any()
}

#[inline(never)]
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

#[inline(never)]
pub fn select_sig(
    cls: &'static str,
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
            prop:value=move || sig.get()
            on:change=move |ev| sig.set(event_target_value(&ev))
        >{opts}</select>
    }
    .into_any()
}

#[inline(never)]
pub fn select_static(
    cls: &'static str,
    aria: &'static str,
    sig: RwSignal<String>,
    opts: &'static [(&'static str, &'static str)],
) -> AnyView {
    let opt_views: Vec<AnyView> = opts
        .iter()
        .map(|&(v, l)| view! { <option value=v>{l}</option> }.into_any())
        .collect();
    let aria_opt = (!aria.is_empty()).then_some(aria);
    view! {
        <select
            class=cls
            aria-label=aria_opt
            prop:value=move || sig.get()
            on:change=move |ev| sig.set(event_target_value(&ev))
        >{opt_views}</select>
    }
    .into_any()
}

#[inline(never)]
pub fn select_ex(
    id: &'static str,
    cls: &'static str,
    aria: &'static str,
    val: Box<dyn Fn() -> String + Send + Sync>,
    on_change: Box<dyn Fn(String)>,
    opts: Box<dyn Fn() -> Vec<(String, String)> + Send + Sync>,
) -> AnyView {
    let id_opt = (!id.is_empty()).then_some(id);
    let aria_opt = (!aria.is_empty()).then_some(aria);
    let val = Arc::new(val);
    let val_opt = val.clone();
    view! {
        <select
            id=id_opt
            class=cls
            aria-label=aria_opt
            prop:value=move || val()
            on:change=move |ev| on_change(event_target_value(&ev))
        >
            {move || {
                let cur = val_opt();
                opts()
                    .into_iter()
                    .map(|(v, l)| {
                        let sel = v == cur;
                        view! { <option value=v selected=sel>{l}</option> }.into_any()
                    })
                    .collect::<Vec<AnyView>>()
            }}
        </select>
    }
    .into_any()
}

#[inline(never)]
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

#[inline(never)]
pub fn check_ex(
    label: &'static str,
    checked: Box<dyn Fn() -> bool + Send + Sync>,
    disabled: Box<dyn Fn() -> bool + Send + Sync>,
    on_change: Box<dyn Fn(bool)>,
) -> AnyView {
    view! {
        <label class="check-row">
            <input
                type="checkbox"
                prop:checked=checked
                disabled=disabled
                on:change=move |ev| on_change(event_target_checked(&ev))
            />
            <span>{label}</span>
        </label>
    }
    .into_any()
}

#[inline(never)]
pub fn checkbox_aria(
    aria_label: String,
    checked: Box<dyn Fn() -> bool + Send + Sync>,
    on_change: Box<dyn Fn(bool)>,
) -> AnyView {
    view! {
        <input
            type="checkbox"
            aria-label=aria_label
            prop:checked=checked
            on:change=move |ev| on_change(event_target_checked(&ev))
        />
    }
    .into_any()
}

#[inline(never)]
pub fn field_input(
    label: &'static str,
    placeholder: &'static str,
    sig: RwSignal<String>,
) -> AnyView {
    field_input_ty(label, "text", placeholder, sig)
}

#[inline(never)]
pub fn field_input_ty(
    label: &'static str,
    ty: &'static str,
    placeholder: &'static str,
    sig: RwSignal<String>,
) -> AnyView {
    labelled_control(label, input_sig(ty, "", placeholder, sig))
}

#[inline(never)]
pub fn field_select(
    label: &'static str,
    sig: RwSignal<String>,
    opts: &'static [(&'static str, &'static str)],
) -> AnyView {
    labelled_control(label, select_static("", label, sig, opts))
}

/// A field with one control gets a clickable, persistent name without a global ID.
#[inline(never)]
pub fn labelled_control(label: &'static str, control: AnyView) -> AnyView {
    if label.is_empty() {
        return el1("field", control);
    }
    view! {<label class="field"><span class="field-label">{label}</span>{control}</label>}
        .into_any()
}

/// Preserve form edits and focus across background refreshes. Use only for
/// local controls, never as a substitute for gating a network request.
#[inline(never)]
pub fn hide_when(condition: Box<dyn Fn() -> bool + Send + Sync>, content: AnyView) -> AnyView {
    view! { <div class="conditional-content" hidden=move || condition()>{content}</div> }.into_any()
}

/// An empty workspace should answer both “where am I?” and “what can I do here?”.
#[inline(never)]
pub fn empty_state_actions(
    title: &'static str,
    detail: &'static str,
    actions: Vec<AnyView>,
) -> AnyView {
    el3(
        "card workspace-empty",
        h3_t("", title.into()),
        p_s("workspace-description", detail),
        el("flex wrap g-8", actions),
    )
}

#[inline(never)]
pub fn card_head(title: &'static str, sub: &'static str, right: Vec<AnyView>) -> AnyView {
    card_head_sub(title, sub.to_string(), right)
}

#[inline(never)]
pub fn card_head_sub(title: &'static str, sub: String, right: Vec<AnyView>) -> AnyView {
    let mut left = vec![div_t("card-title", title.to_string())];
    if !sub.is_empty() {
        left.push(div_t("card-sub", sub));
    }
    let mut kids = vec![el("", left)];
    if !right.is_empty() {
        kids.push(el("flex wrap", right));
    }
    el("card-head", kids)
}

#[inline(never)]
pub fn segmented(items: Vec<(&'static str, &'static str)>, active: RwSignal<String>) -> AnyView {
    segmented_cb(items, active, move |s| active.set(s.to_string()))
}

pub fn segmented_cb(
    items: Vec<(&'static str, &'static str)>,
    active: RwSignal<String>,
    on_pick: impl Fn(&str) + 'static,
) -> AnyView {
    segmented_cb_boxed(items, active, Rc::new(on_pick))
}

#[inline(never)]
fn segmented_cb_boxed(
    items: Vec<(&'static str, &'static str)>,
    active: RwSignal<String>,
    on_pick: Rc<dyn Fn(&str)>,
) -> AnyView {
    let btns: Vec<AnyView> = items
        .into_iter()
        .map(|(val, lbl)| {
            let cb = on_pick.clone();
            btn_pressed_dyn(
                "seg-btn",
                "seg-btn active",
                Box::new(move || active.get() == val),
                lbl.into(),
                Box::new(move || cb(val)),
            )
        })
        .collect();
    el("segmented", btns)
}

#[inline(never)]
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

#[inline(never)]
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

#[inline(never)]
pub fn table_custom(ths: Vec<AnyView>, extra_cls: &'static str, rows: Vec<AnyView>) -> AnyView {
    let cls = if extra_cls.is_empty() {
        "table-wrap".to_string()
    } else {
        cat2("table-wrap ", extra_cls)
    };
    view! {
        <div class=cls>
            <table>
                <thead><tr>{ths}</tr></thead>
                <tbody>{rows}</tbody>
            </table>
        </div>
    }
    .into_any()
}

#[inline(never)]
pub fn table_wrap(
    headers: &[&'static str],
    extra_cls: &'static str,
    rows: Vec<AnyView>,
) -> AnyView {
    let ths: Vec<AnyView> = headers
        .iter()
        .copied()
        .map(|h| view! { <th>{h}</th> }.into_any())
        .collect();
    table_custom(ths, extra_cls, rows)
}

#[inline(never)]
pub fn table_view(headers: &[&'static str], rows: Vec<AnyView>) -> AnyView {
    table_wrap(headers, "", rows)
}

#[inline(never)]
pub fn table_cells(
    headers: &'static [&'static str],
    rows: Vec<Vec<AnyView>>,
    extra_cls: &'static str,
) -> AnyView {
    let trs: Vec<AnyView> = rows
        .into_iter()
        .map(|cells| tr_cells(cells.into_iter().map(|c| td_v("", c)).collect()))
        .collect();
    table_wrap(headers, extra_cls, trs)
}

#[inline(never)]
pub fn th_cell(cls: &'static str, title: &'static str, child: AnyView) -> AnyView {
    let t = (!title.is_empty()).then_some(title);
    view! { <th class=cls title=t>{child}</th> }.into_any()
}

#[inline(never)]
pub fn tr_cells(cells: Vec<AnyView>) -> AnyView {
    view! { <tr>{cells}</tr> }.into_any()
}

#[inline(never)]
pub fn tr_cls(cls: &'static str, cells: Vec<AnyView>) -> AnyView {
    view! { <tr class=cls>{cells}</tr> }.into_any()
}

#[allow(dead_code)]
pub fn tr_clickable(cells: Vec<AnyView>, on_click: impl Fn() + 'static) -> AnyView {
    tr_clickable_cls("clickable", cells, Box::new(on_click))
}

#[inline(never)]
pub fn tr_clickable_cls(
    cls: &'static str,
    cells: Vec<AnyView>,
    on_click: Box<dyn Fn()>,
) -> AnyView {
    view! { <tr class=cls on:click=move |_| on_click()>{cells}</tr> }.into_any()
}

#[allow(dead_code)]
#[inline(never)]
pub fn tr_clickable_boxed(cells: Vec<AnyView>, on_click: Box<dyn Fn()>) -> AnyView {
    tr_clickable_cls("clickable", cells, on_click)
}

#[inline(never)]
pub fn vpad_tr(colspan: usize, height_px: f64) -> AnyView {
    let h = cat2(&fmt_fixed0(height_px), "px");
    view! {
        <tr aria-hidden="true" class="vpad-row">
            <td class="vpad-td" colspan=colspan style:height=h></td>
        </tr>
    }
    .into_any()
}

#[inline(never)]
pub fn td_v(cls: &'static str, child: AnyView) -> AnyView {
    view! { <td class=cls>{child}</td> }.into_any()
}

#[inline(never)]
pub fn td_ex(cls: &'static str, title: String, kids: Vec<AnyView>) -> AnyView {
    let t = (!title.is_empty()).then_some(title);
    view! { <td class=cls title=t>{kids}</td> }.into_any()
}

#[inline(never)]
pub fn td_t(cls: &'static str, text: String) -> AnyView {
    view! { <td class=cls>{text}</td> }.into_any()
}

#[inline(never)]
pub fn td_t_title(cls: &'static str, title: String, text: String) -> AnyView {
    let t = (!title.is_empty()).then_some(title);
    view! { <td class=cls title=t>{text}</td> }.into_any()
}

#[inline(never)]
pub fn td_stop(child: AnyView) -> AnyView {
    view! { <td on:click=move |ev| ev.stop_propagation()>{child}</td> }.into_any()
}

pub fn modal_narrow(
    open: RwSignal<bool>,
    title: &'static str,
    body: impl Fn() -> AnyView + Send + Sync + 'static,
) -> AnyView {
    modal_narrow_boxed(open, title, Arc::new(body))
}

#[inline(never)]
pub fn modal_narrow_boxed(
    open: RwSignal<bool>,
    title: &'static str,
    body: Arc<dyn Fn() -> AnyView + Send + Sync>,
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

#[inline(never)]
pub fn modal_wide(
    open: RwSignal<bool>,
    aria_label: &'static str,
    head_left: Box<dyn Fn() -> Vec<AnyView> + Send + Sync>,
    body: Box<dyn Fn() -> Vec<AnyView> + Send + Sync>,
    foot: Box<dyn Fn() -> Vec<AnyView> + Send + Sync>,
) -> AnyView {
    let head_left = Arc::new(head_left);
    let body = Arc::new(body);
    let foot = Arc::new(foot);
    show_if_boxed(
        Box::new(move || open.get()),
        Box::new(move || {
            let mut head = head_left();
            head.push(btn("btn sm", "Close", move || open.set(false)));
            let body_v = body();
            let foot_v = foot();
            let aria_opt = (!aria_label.is_empty()).then_some(aria_label);
            view! {
                <div class="backdrop" on:click=move |_| open.set(false)>
                    <div
                        class="modal-card wide"
                        role="dialog"
                        aria-modal="true"
                        aria-label=aria_opt
                        on:click=move |ev| ev.stop_propagation()
                    >
                        <div class="modal-head">{head}</div>
                        <div class="modal-body">{body_v}</div>
                        {(!foot_v.is_empty()).then(|| view! { <div class="modal-foot">{foot_v}</div> })}
                    </div>
                </div>
            }
            .into_any()
        }),
    )
}

#[inline(never)]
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

#[inline(never)]
pub fn fire_post_silent(
    app: AppState,
    ep: String,
    body: Value,
    ok_msg: &'static str,
    refresh: bool,
) {
    fire_json(app, false, ep, body, ok_msg, refresh);
}
