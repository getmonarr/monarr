use crate::api::{arr_field, i_field, s_field};
use crate::components::icons::{Icon, IconKind};
use leptos::prelude::*;
use serde_json::Value;
use wasm_bindgen::JsCast;

// ---------------------------------------------------------------------------
// Pure-Rust Fixed-Row Viewport Virtualizer (~25-40 DOM rows for 1,500+ items)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VirtualWindow {
    pub start: usize,
    pub end: usize,
    pub top_pad_px: f64,
    pub bottom_pad_px: f64,
    pub row_h: f64,
}

pub fn calc_virtual_window(
    total: usize,
    scroll_top: f64,
    viewport_h: f64,
    row_h: f64,
    overscan: usize,
) -> VirtualWindow {
    if total == 0 || row_h <= 0.0 {
        return VirtualWindow {
            start: 0,
            end: 0,
            top_pad_px: 0.0,
            bottom_pad_px: 0.0,
            row_h: row_h.max(1.0),
        };
    }
    let first_visible = (scroll_top.max(0.0) / row_h).floor() as usize;
    let visible_count = (viewport_h / row_h).ceil() as usize + 1;
    let start = first_visible.saturating_sub(overscan).min(total);
    let end = (first_visible + visible_count + overscan).min(total);
    let top_pad_px = (start as f64) * row_h;
    let bottom_pad_px = (total.saturating_sub(end) as f64) * row_h;
    VirtualWindow {
        start,
        end,
        top_pad_px,
        bottom_pad_px,
        row_h,
    }
}

pub fn on_virtual_scroll(sig: RwSignal<f64>) -> impl Fn(web_sys::Event) + Copy {
    move |ev: web_sys::Event| {
        if let Some(el) = ev
            .current_target()
            .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
        {
            sig.set(el.scroll_top() as f64);
        }
    }
}

#[component]
pub fn StatusBadge(
    tone: &'static str,
    label: String,
    #[prop(optional)] icon: Option<IconKind>,
) -> impl IntoView {
    let icon_kind = icon.unwrap_or(match tone {
        "ok" => IconKind::Check,
        "warn" => IconKind::Warn,
        "danger" => IconKind::Alert,
        "accent" => IconKind::Play,
        "violet" => IconKind::Shield,
        _ => IconKind::Info,
    });
    let cls = format!("badge {tone}");
    view! {
        <span class=cls>
            <Icon kind=icon_kind size=12 />
            <span>{label}</span>
        </span>
    }
}

#[component]
pub fn KpiCard(
    label: String,
    value: String,
    #[prop(default = String::new())] detail: String,
    #[prop(default = "")] tone: &'static str,
) -> impl IntoView {
    let val_cls = if tone.is_empty() {
        "kpi-value".to_string()
    } else {
        format!("kpi-value {tone}")
    };
    view! {
        <div class="kpi-card">
            <div class="kpi-label"><span>{label}</span></div>
            <div class=val_cls>{value}</div>
            {(!detail.is_empty()).then(|| view! { <div class="kpi-detail">{detail}</div> })}
        </div>
    }
}

#[component]
pub fn EmptyState(title: String, #[prop(default = String::new())] detail: String) -> impl IntoView {
    view! {
        <div class="empty-state">
            <Icon kind=IconKind::Info size=22 />
            <div style="font-weight:600;color:var(--ink-1);">{title}</div>
            {(!detail.is_empty()).then(|| view! { <div class="field-hint">{detail}</div> })}
        </div>
    }
}

#[component]
pub fn SensitiveText(
    text: String,
    #[prop(default = String::new())] class: String,
) -> impl IntoView {
    let cls = if class.is_empty() {
        "sensitive-text".to_string()
    } else {
        format!("sensitive-text {class}")
    };
    view! { <span class=cls>{text}</span> }
}

fn humanize_key(k: &str) -> String {
    k.replace('_', " ")
}

fn format_scalar(v: &Value) -> String {
    match v {
        Value::Null => "—".to_string(),
        Value::Bool(b) => {
            if *b {
                "Yes".to_string()
            } else {
                "No".to_string()
            }
        }
        Value::Number(n) => n.to_string(),
        Value::String(s) => {
            if s.is_empty() {
                "—".to_string()
            } else {
                s.clone()
            }
        }
        Value::Array(a) => format!("{} item(s)", a.len()),
        Value::Object(m) => format!("{} field(s)", m.len()),
    }
}

#[component]
pub fn RawJsonDetails(
    value: Value,
    #[prop(default = "Inspect raw JSON")] label: &'static str,
) -> impl IntoView {
    if value.is_null() {
        return view! { <span></span> }.into_any();
    }
    let pretty = serde_json::to_string_pretty(&value).unwrap_or_default();
    view! {
        <details class="debug-raw">
            <summary>{label}</summary>
            <pre class="code-block sensitive-text" style="max-height:260px;margin-top:6px;">{pretty}</pre>
        </details>
    }
    .into_any()
}

/// Renders structured API telemetry, inspector payloads, and dry-run summaries
/// as clean key-value tiles + item lists, keeping raw JSON collapsed on demand.
#[component]
pub fn StructuredData(
    value: Value,
    #[prop(default = String::new())] empty_hint: String,
    #[prop(default = true)] show_raw: bool,
) -> impl IntoView {
    if value.is_null() {
        return view! {
            <div class="field-hint">
                {if empty_hint.is_empty() { "No data available yet.".to_string() } else { empty_hint }}
            </div>
        }
        .into_any();
    }

    let raw_clone = value.clone();
    match value {
        Value::Object(map) => {
            if map.is_empty() {
                return view! {
                    <div class="field-hint">
                        {if empty_hint.is_empty() { "Empty response.".to_string() } else { empty_hint }}
                    </div>
                }
                .into_any();
            }
            let mut scalars = Vec::new();
            let mut nested = Vec::new();
            for (k, v) in map {
                match v {
                    Value::Object(_) | Value::Array(_) => nested.push((k, v)),
                    _ => scalars.push((k, v)),
                }
            }

            view! {
                <div class="stack">
                    {(!scalars.is_empty()).then(|| view! {
                        <div class="kv-grid">
                            {scalars.into_iter().map(|(k, v)| {
                                let key_lbl = humanize_key(&k);
                                let body = match v {
                                    Value::Bool(b) => view! {
                                        <StatusBadge
                                            tone={if b { "ok" } else { "info" }}
                                            label={if b { "Enabled / Yes".to_string() } else { "No".to_string() }}
                                        />
                                    }.into_any(),
                                    other => view! {
                                        <div class="kv-val sensitive-text">{format_scalar(&other)}</div>
                                    }.into_any(),
                                };
                                view! {
                                    <div class="kv-item">
                                        <div class="kv-key">{key_lbl}</div>
                                        {body}
                                    </div>
                                }
                            }).collect_view()}
                        </div>
                    })}

                    {nested.into_iter().map(|(k, v)| {
                        let key_lbl = humanize_key(&k);
                        match v {
                            Value::Array(items) => view! {
                                <div class="subbox stack">
                                    <div class="row">
                                        <strong style="font-size:12.5px;text-transform:uppercase;letter-spacing:0.04em;">{key_lbl}</strong>
                                        <span class="badge mono">{format!("{} item(s)", items.len())}</span>
                                    </div>
                                    {(!items.is_empty()).then(|| view! {
                                        <div class="stack">
                                            {items.into_iter().take(25).map(|it| {
                                                let title = s_field(&it, &["app_name", "name", "title", "path", "url", "release", "reason", "id"]).to_string();
                                                let sub = s_field(&it, &["stop_command", "start_command", "status", "state", "detail", "explanation", "tracker", "category", "domain"]).to_string();
                                                let line = if !title.is_empty() {
                                                    title
                                                } else {
                                                    format_scalar(&it)
                                                };
                                                view! {
                                                    <div class="row" style="font-size:12.5px;">
                                                        <span class="trunc sensitive-text">{line}</span>
                                                        {(!sub.is_empty()).then(|| view! { <span class="badge sensitive-text">{sub}</span> })}
                                                    </div>
                                                }
                                            }).collect_view()}
                                        </div>
                                    })}
                                </div>
                            }.into_any(),
                            Value::Object(inner) => view! {
                                <div class="subbox stack">
                                    <div class="row">
                                        <strong style="font-size:12.5px;text-transform:uppercase;letter-spacing:0.04em;">{key_lbl}</strong>
                                        <span class="badge mono">{format!("{} fields", inner.len())}</span>
                                    </div>
                                    <div class="kv-grid">
                                        {inner.into_iter().take(12).map(|(ik, iv)| view! {
                                            <div class="kv-item">
                                                <div class="kv-key">{humanize_key(&ik)}</div>
                                                <div class="kv-val sensitive-text">{format_scalar(&iv)}</div>
                                            </div>
                                        }).collect_view()}
                                    </div>
                                </div>
                            }.into_any(),
                            _ => view! { <span></span> }.into_any(),
                        }
                    }).collect_view()}

                    {show_raw.then(|| view! { <RawJsonDetails value=raw_clone.clone() /> })}
                </div>
            }.into_any()
        }
        Value::Array(items) => {
            if items.is_empty() {
                return view! {
                    <div class="field-hint">
                        {if empty_hint.is_empty() { "No entries returned.".to_string() } else { empty_hint }}
                    </div>
                }
                .into_any();
            }
            view! {
                <div class="stack">
                    {items.into_iter().take(40).map(|it| {
                        let title = s_field(&it, &["app_name", "name", "title", "path", "release", "url", "id"]).to_string();
                        let sub = s_field(&it, &["stop_command", "start_command", "status", "state", "reason", "detail", "tracker", "domain"]).to_string();
                        let line = if !title.is_empty() { title } else { format_scalar(&it) };
                        view! {
                            <div class="subbox row">
                                <span class="trunc sensitive-text" style="font-weight:500;">{line}</span>
                                {(!sub.is_empty()).then(|| view! { <span class="badge sensitive-text">{sub}</span> })}
                            </div>
                        }
                    }).collect_view()}
                    {show_raw.then(|| view! { <RawJsonDetails value=raw_clone.clone() /> })}
                </div>
            }.into_any()
        }
        other => view! {
            <div class="subbox sensitive-text">{format_scalar(&other)}</div>
        }
        .into_any(),
    }
}

/// Renders `/api/v1/scoring/explain` output as quality/codec pills and CF score chips.
#[component]
pub fn ScoreBreakdown(value: Value) -> impl IntoView {
    if value.is_null() {
        return view! {
            <div class="field-hint">"Enter any release title above to inspect parsed tokens and custom-format weights."</div>
        }
        .into_any();
    }

    let raw_clone = value.clone();
    let total = i_field(&value, &["total_score", "score", "cf_score"]);
    let quality = s_field(&value, &["quality", "resolution", "quality_name"]).to_string();
    let source = s_field(&value, &["source", "media_source"]).to_string();
    let group = s_field(&value, &["release_group", "group"]).to_string();
    let decision = s_field(&value, &["decision", "verdict", "status"]).to_string();
    let cfs = arr_field(&value, &["custom_formats", "matched_formats", "formats"]).to_vec();

    view! {
        <div class="stack">
            <div class="flex wrap">
                <StatusBadge
                    tone={if total >= 0 { "ok" } else { "danger" }}
                    label=format!("Score: {total:+}")
                />
                {(!quality.is_empty()).then(|| view! { <span class="badge accent">{quality}</span> })}
                {(!source.is_empty()).then(|| view! { <span class="badge">{source}</span> })}
                {(!group.is_empty()).then(|| view! { <span class="badge mono">{group}</span> })}
                {(!decision.is_empty()).then(|| view! { <span class="badge info">{decision}</span> })}
            </div>

            {(!cfs.is_empty()).then(|| view! {
                <div class="flex wrap">
                    {cfs.into_iter().map(|cf| {
                        let name = s_field(&cf, &["name", "title", "id"]).to_string();
                        let pts = i_field(&cf, &["score", "weight"]);
                        let cls = if pts > 0 { "badge ok mono" } else if pts < 0 { "badge danger mono" } else { "badge mono" };
                        view! { <span class=cls>{format!("{name} ({pts:+})")}</span> }
                    }).collect_view()}
                </div>
            })}

            <RawJsonDetails value=raw_clone />
        </div>
    }
    .into_any()
}
