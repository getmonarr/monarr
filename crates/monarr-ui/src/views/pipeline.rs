use crate::api::{
    api_get, api_patch, api_post, api_post_form, api_post_urlencoded, api_req, arr_field, b_field,
    document_is_visible, f_field, fmt_bytes, fmt_duration, fmt_speed, format_indexer_badge,
    format_local_time_parts, i_field, s_field, schedule_date_str, schedule_detail_str,
    short_iso_time, spawn_mutation, url_encode, window,
};
use crate::components::icons::IconKind;
use crate::components::modals::ui_kit as k;
use crate::components::primitives::{calc_virtual_window, on_virtual_scroll};
use crate::state::{
    AppState, DetailTarget, ISearchTarget, PipelineTab, Route, SettingsTab, TransferRemoveTarget,
};
use crate::views::schedule::kit as sk;
use crate::views::settings_setup::set_kit as hk;
use leptos::prelude::*;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;
use std::sync::Arc;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::{spawn_local, JsFuture};

const MAX_TORRENT_FILE_BYTES: usize = 32 * 1024 * 1024;
const MAX_CROSSSEED_UPLOAD_BYTES: f64 = (2 * 1024 * 1024) as f64;

/// Local non-generic `AnyView` leaf helpers for HTML shapes specific to `pipeline.rs`.
/// Every element shape monomorphizes once here instead of at every call site.
mod pk {
    use super::*;

    pub struct BtnCfg {
        pub cls: Box<dyn Fn() -> &'static str + Send + Sync>,
        pub disabled: Box<dyn Fn() -> bool + Send + Sync>,
        pub title: &'static str,
        pub role: &'static str,
        pub stop_prop: bool,
        pub on_click: Box<dyn Fn()>,
        pub kids: Vec<AnyView>,
    }

    pub fn btn_ex(cfg: BtnCfg) -> AnyView {
        let BtnCfg {
            cls,
            disabled,
            title,
            role,
            stop_prop,
            on_click,
            kids,
        } = cfg;
        let title_opt = (!title.is_empty()).then_some(title);
        let role_opt = (!role.is_empty()).then_some(role);
        view! {
            <button
                class=cls
                type="button"
                role=role_opt
                title=title_opt
                disabled=disabled
                on:click=move |ev| {
                    if stop_prop {
                        ev.stop_propagation();
                    }
                    on_click();
                }
            >{kids}</button>
        }
        .into_any()
    }

    pub fn btn_cls(
        cls: Box<dyn Fn() -> &'static str + Send + Sync>,
        label: &'static str,
        on_click: Box<dyn Fn()>,
    ) -> AnyView {
        btn_ex(BtnCfg {
            cls,
            disabled: Box::new(|| false),
            title: "",
            role: "",
            stop_prop: false,
            on_click,
            kids: vec![sk::text(label)],
        })
    }

    pub fn btn_tab(
        cls: Box<dyn Fn() -> &'static str + Send + Sync>,
        label: &'static str,
        on_click: Box<dyn Fn()>,
    ) -> AnyView {
        btn_ex(BtnCfg {
            cls,
            disabled: Box::new(|| false),
            title: "",
            role: "tab",
            stop_prop: false,
            on_click,
            kids: vec![sk::text(label)],
        })
    }

    pub fn btn_chip(
        active: Box<dyn Fn() -> bool + Send + Sync>,
        label: &'static str,
        count: usize,
        on_click: Box<dyn Fn()>,
    ) -> AnyView {
        btn_ex(BtnCfg {
            cls: Box::new(move || if active() { "chip active" } else { "chip" }),
            disabled: Box::new(|| false),
            title: "",
            role: "",
            stop_prop: false,
            on_click,
            kids: vec![
                k::span("", label.to_string()),
                k::span("mono", count.to_string()),
            ],
        })
    }

    pub fn btn_stop(
        cls: &'static str,
        label: &'static str,
        disabled: Box<dyn Fn() -> bool + Send + Sync>,
        on_click: Box<dyn Fn()>,
    ) -> AnyView {
        btn_ex(BtnCfg {
            cls: Box::new(move || cls),
            disabled,
            title: "",
            role: "",
            stop_prop: true,
            on_click,
            kids: vec![sk::text(label)],
        })
    }

    pub fn drawer(
        aria_label: &'static str,
        on_close: Box<dyn Fn()>,
        head_left: Vec<AnyView>,
        head_right: AnyView,
        body: Vec<AnyView>,
    ) -> AnyView {
        view! {
            <div class="drawer-backdrop" on:click=move |_| on_close()>
                <aside
                    class="drawer-panel wide"
                    role="dialog"
                    aria-modal="true"
                    aria-label=aria_label
                    on:click=move |ev| ev.stop_propagation()
                >
                    <div class="drawer-head">
                        <div style="min-width:0;">{head_left}</div>
                        {head_right}
                    </div>
                    <div class="drawer-body">{body}</div>
                </aside>
            </div>
        }
        .into_any()
    }

    pub fn modal(
        card_cls: &'static str,
        aria_label: &'static str,
        on_close: Rc<dyn Fn()>,
        head_left: AnyView,
        body: Vec<AnyView>,
    ) -> AnyView {
        let aria = (!aria_label.is_empty()).then_some(aria_label);
        let close_btn_cb = on_close.clone();
        view! {
            <div class="backdrop" on:click=move |_| on_close()>
                <div
                    class=card_cls
                    role="dialog"
                    aria-modal="true"
                    aria-label=aria
                    on:click=move |ev| ev.stop_propagation()
                >
                    <div class="modal-head">
                        {head_left}
                        {k::btn("btn sm", "Close", Box::new(move || close_btn_cb()))}
                    </div>
                    <div class="modal-body">{body}</div>
                </div>
            </div>
        }
        .into_any()
    }

    pub fn h3_cls(cls: &'static str, text: Box<dyn Fn() -> String + Send + Sync>) -> AnyView {
        view! { <h3 class=cls>{move || text()}</h3> }.into_any()
    }

    pub fn span_kids_title(cls: &'static str, title: String, kids: Vec<AnyView>) -> AnyView {
        let t = (!title.is_empty()).then_some(title);
        view! { <span class=cls title=t>{kids}</span> }.into_any()
    }

    pub fn div_title(
        cls: &'static str,
        style: &'static str,
        title: String,
        kids: Vec<AnyView>,
    ) -> AnyView {
        let t = (!title.is_empty()).then_some(title);
        view! { <div class=cls style=style title=t>{kids}</div> }.into_any()
    }

    pub fn progress_track(fill_cls: &'static str, pct: f64) -> AnyView {
        view! {
            <div class="progress-track">
                <div class=fill_cls style=format!("width:{pct:.1}%;")></div>
            </div>
        }
        .into_any()
    }

    pub fn select_aria(
        cls: &'static str,
        aria_label: &'static str,
        val: Box<dyn Fn() -> String + Send + Sync>,
        on_change: Box<dyn Fn(String)>,
        opts: Box<dyn Fn() -> Vec<(String, String)> + Send + Sync>,
    ) -> AnyView {
        let aria = (!aria_label.is_empty()).then_some(aria_label);
        let val = Arc::new(val);
        let val_opt = val.clone();
        view! {
            <select
                class=cls
                aria-label=aria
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

    pub fn input_aria(
        ty: &'static str,
        cls: &'static str,
        style: &'static str,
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
                style=style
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

    pub fn dial_input(
        ty: &'static str,
        cls: &'static str,
        style: &'static str,
        min: String,
        max: String,
        val: Box<dyn Fn() -> String + Send + Sync>,
        on_input: Box<dyn Fn(String)>,
    ) -> AnyView {
        view! {
            <input
                type=ty
                class=cls
                style=style
                min=min
                max=max
                prop:value=val
                on:input=move |ev| on_input(event_target_value(&ev))
            />
        }
        .into_any()
    }

    pub fn file_input(
        accept: &'static str,
        disabled: Box<dyn Fn() -> bool + Send + Sync>,
        on_file: Box<dyn Fn(web_sys::HtmlInputElement, web_sys::File)>,
    ) -> AnyView {
        view! {
            <input
                type="file"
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

    pub fn drop_zone(
        drag_over: RwSignal<bool>,
        on_drop_file: Box<dyn Fn(web_sys::File)>,
        kids: Vec<AnyView>,
    ) -> AnyView {
        view! {
            <div
                class="subbox stack"
                style=move || {
                    if drag_over.get() {
                        "border:1px dashed var(--accent);background:var(--surface-2);gap:8px;"
                    } else {
                        "border:1px dashed var(--border);gap:8px;"
                    }
                }
                on:dragover=move |ev: web_sys::DragEvent| {
                    ev.prevent_default();
                    drag_over.set(true);
                }
                on:dragleave=move |_| drag_over.set(false)
                on:drop=move |ev: web_sys::DragEvent| {
                    ev.prevent_default();
                    drag_over.set(false);
                    if let Some(file) = ev
                        .data_transfer()
                        .and_then(|dt| dt.files())
                        .and_then(|fl| fl.get(0))
                    {
                        on_drop_file(file);
                    }
                }
            >{kids}</div>
        }
        .into_any()
    }

    pub fn checkbox(
        aria_label: &'static str,
        checked: Box<dyn Fn() -> bool + Send + Sync>,
        on_change: Box<dyn Fn(bool)>,
    ) -> AnyView {
        let aria = (!aria_label.is_empty()).then_some(aria_label);
        view! {
            <input
                type="checkbox"
                aria-label=aria
                prop:checked=checked
                on:change=move |ev| on_change(event_target_checked(&ev))
            />
        }
        .into_any()
    }

    pub fn img(src: String, style: &'static str) -> AnyView {
        view! { <img src=src alt="" style=style /> }.into_any()
    }

    pub fn th_cell(style: &'static str, child: AnyView) -> AnyView {
        view! { <th style=style>{child}</th> }.into_any()
    }

    pub fn sortable_th(
        label: Box<dyn Fn() -> String + Send + Sync>,
        on_click: Box<dyn Fn()>,
    ) -> AnyView {
        view! { <th class="sortable-th" on:click=move |_| on_click()>{move || label()}</th> }
            .into_any()
    }

    pub fn table_custom_cls(
        ths: Vec<AnyView>,
        extra_cls: &'static str,
        max_h: &'static str,
        rows: Vec<AnyView>,
    ) -> AnyView {
        let cls = if extra_cls.is_empty() {
            "table-wrap".to_string()
        } else {
            format!("table-wrap {extra_cls}")
        };
        view! {
            <div class=cls style=max_h>
                <table>
                    <thead><tr>{ths}</tr></thead>
                    <tbody>{rows}</tbody>
                </table>
            </div>
        }
        .into_any()
    }

    pub fn table_raw_cls(
        headers: &'static [&'static str],
        extra_cls: &'static str,
        max_h: &'static str,
        rows: Vec<AnyView>,
    ) -> AnyView {
        let ths: Vec<AnyView> = headers
            .iter()
            .map(|&h| view! { <th>{h}</th> }.into_any())
            .collect();
        table_custom_cls(ths, extra_cls, max_h, rows)
    }

    pub fn td_stop(child: AnyView) -> AnyView {
        view! { <td on:click=move |ev| ev.stop_propagation()>{child}</td> }.into_any()
    }

    pub fn vpad_tr(height_px: f64) -> AnyView {
        view! {
            <tr aria-hidden="true" class="vpad-row">
                <td colspan="8" style=format!("height:{height_px:.0}px;padding:0;border:none;")></td>
            </tr>
        }
        .into_any()
    }

    pub fn transfer_tr(
        cls: Box<dyn Fn() -> String + Send + Sync>,
        style: Box<dyn Fn() -> String + Send + Sync>,
        on_click: Box<dyn Fn()>,
        cells: Vec<AnyView>,
    ) -> AnyView {
        view! {
            <tr class=cls style=style on:click=move |_| on_click()>{cells}</tr>
        }
        .into_any()
    }

    pub fn card_head_sub(title: &'static str, sub: String, right: AnyView) -> AnyView {
        k::div(
            "card-head",
            vec![
                k::div(
                    "",
                    vec![
                        k::div_text("card-title", title.to_string()),
                        k::div_text("card-sub", sub),
                    ],
                ),
                right,
            ],
        )
    }

    pub fn kv_line(
        key: &'static str,
        val_cls: &'static str,
        val_style: &'static str,
        val: String,
    ) -> AnyView {
        k::div(
            "",
            vec![
                k::span("kv-key", key.to_string()),
                hk::span_ex(val_cls, val_style, String::new(), val),
            ],
        )
    }
}

#[derive(Clone, PartialEq)]
struct TransferRow {
    hash: String,
    name: String,
    tracker: String,
    state: String,
    client_state: String,
    tracker_status: String,
    backend: String,
    category: String,
    tags: Vec<String>,
    is_private: bool,
    pct: f64,
    dl: u64,
    ul: u64,
    total_bytes: u64,
    downloaded_bytes: u64,
    uploaded_bytes: u64,
    ratio: f64,
    seed_secs: i64,
    added_at: String,
    last_activity_at: String,
}

impl TransferRow {
    fn from_value(t: &Value) -> Self {
        let raw_p = f_field(t, &["progress"]);
        let pct = (raw_p * if raw_p <= 1.0 { 100.0 } else { 1.0 }).clamp(0.0, 100.0);
        Self {
            hash: s_field(t, &["info_hash", "hash"]).to_string(),
            name: s_field(t, &["name"]).to_string(),
            tracker: s_field(t, &["tracker_domain", "tracker_host"]).to_string(),
            state: s_field(t, &["state"]).to_string(),
            client_state: s_field(t, &["client_state"]).to_string(),
            tracker_status: s_field(t, &["tracker_status"]).to_string(),
            backend: s_field(t, &["backend", "client"]).to_string(),
            category: s_field(t, &["category"]).to_string(),
            tags: arr_field(t, &["tags"])
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect(),
            is_private: b_field(t, &["is_private"]),
            pct,
            dl: i_field(t, &["download_rate_bps", "dl_speed_bps", "download_rate"]).max(0) as u64,
            ul: i_field(t, &["upload_rate_bps", "ul_speed_bps", "upload_rate"]).max(0) as u64,
            total_bytes: i_field(t, &["total_bytes", "size_bytes", "total_size"]).max(0) as u64,
            downloaded_bytes: i_field(t, &["downloaded_bytes", "completed_bytes"]).max(0) as u64,
            uploaded_bytes: i_field(t, &["uploaded_bytes"]).max(0) as u64,
            ratio: f_field(t, &["ratio"]),
            seed_secs: i_field(t, &["seeding_time_secs", "seed_time_secs"]),
            added_at: s_field(t, &["added_at"]).to_string(),
            last_activity_at: s_field(t, &["last_activity_at"]).to_string(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TransferBucket {
    Error,
    Checking,
    Queued,
    StalledDl,
    Downloading,
    Seeding,
    Paused,
}

fn transfer_bucket(state: &str, client_state: &str) -> TransferBucket {
    let st = state.to_ascii_lowercase();
    let cs = client_state.to_ascii_lowercase();
    if st.contains("err") || cs.contains("missing") || cs.contains("error") {
        TransferBucket::Error
    } else if st.contains("check")
        || cs.contains("check")
        || st.contains("meta")
        || cs.contains("metadl")
    {
        TransferBucket::Checking
    } else if st.contains("queue") || cs.contains("queued") {
        TransferBucket::Queued
    } else if cs == "stalledup" || (st.contains("seed") && cs.contains("stall")) {
        TransferBucket::Seeding
    } else if cs.contains("stall") || st.contains("stall") {
        TransferBucket::StalledDl
    } else if st.contains("pause")
        || st.contains("stop")
        || st.contains("complet")
        || cs.contains("paused")
        || cs.contains("stopped")
    {
        TransferBucket::Paused
    } else if st.contains("seed") || cs.contains("up") {
        TransferBucket::Seeding
    } else if st.contains("down") || cs.contains("dl") {
        TransferBucket::Downloading
    } else {
        TransferBucket::Paused
    }
}

fn transfer_matches_state(t: &TransferRow, filter: &str) -> bool {
    let b = transfer_bucket(&t.state, &t.client_state);
    match filter {
        "all" => true,
        "active" => t.dl > 0 || t.ul > 0,
        "downloading" => matches!(b, TransferBucket::Downloading | TransferBucket::StalledDl),
        "seeding" => b == TransferBucket::Seeding,
        "stalled_dl" | "stalled" => b == TransferBucket::StalledDl,
        "paused" => b == TransferBucket::Paused,
        "queued" => b == TransferBucket::Queued,
        "checking" => b == TransferBucket::Checking,
        "error" => b == TransferBucket::Error,
        other => {
            t.state.to_ascii_lowercase().contains(other)
                || t.client_state.to_ascii_lowercase().contains(other)
        }
    }
}

fn transfer_status_visual(state: &str, client_state: &str) -> (&'static str, IconKind, String) {
    let st = state.to_ascii_lowercase();
    let cs = client_state.to_ascii_lowercase();
    if st.contains("err") || cs.contains("missing") || cs.contains("error") {
        let lbl = if !client_state.is_empty() {
            client_state.to_string()
        } else {
            "error".to_string()
        };
        ("danger", IconKind::Alert, lbl)
    } else if cs == "stalledup" || (st.contains("seed") && cs.contains("stall")) {
        ("ok", IconKind::Check, "seeding (idle)".to_string())
    } else if cs.contains("stall") || st.contains("stall") {
        ("warn", IconKind::Warn, "stalled".to_string())
    } else if st.contains("meta") || cs.contains("metadl") {
        ("accent", IconKind::Search, "fetching metadata".to_string())
    } else if st.contains("check") || cs.contains("check") {
        ("violet", IconKind::Refresh, "checking".to_string())
    } else if st.contains("queue") || cs.contains("queued") {
        ("info", IconKind::Clock, "queued".to_string())
    } else if st.contains("pause")
        || st.contains("stop")
        || st.contains("complet")
        || cs.contains("paused")
        || cs.contains("stopped")
    {
        ("info", IconKind::Pause, "paused".to_string())
    } else if st.contains("seed") || cs.contains("up") {
        ("ok", IconKind::Check, "seeding".to_string())
    } else if st.contains("down") || cs.contains("dl") {
        ("accent", IconKind::Play, "downloading".to_string())
    } else {
        ("info", IconKind::Info, state.to_string())
    }
}

fn dial_presets() -> Vec<(&'static str, &'static str, Value)> {
    vec![
        (
            "NAS 256MiB Safe",
            "Low-RAM conservative buffers for NAS / 256 MiB containers",
            json!({
                "in_flight_mem_budget_mib": 32,
                "max_in_flight_pieces_cap": 96,
                "write_queue_max_mib": 16,
                "disk_backpressure_threshold_mib": 12,
                "write_workers_target": 2,
                "max_peers_per_torrent": 35,
                "max_global_peers": 200,
                "max_pipeline_depth": 512,
                "max_unchoked_peers": 4
            }),
        ),
        (
            "Balanced",
            "Recommended default throughput & safety envelope",
            json!({
                "in_flight_mem_budget_mib": 128,
                "max_in_flight_pieces_cap": 384,
                "write_queue_max_mib": 48,
                "disk_backpressure_threshold_mib": 32,
                "write_workers_target": 4,
                "max_peers_per_torrent": 50,
                "max_global_peers": 500,
                "max_pipeline_depth": 1024,
                "max_unchoked_peers": 5
            }),
        ),
        (
            "High-BDP Seedbox",
            "High concurrency, deep pipeline & large write queues for 1-10 Gbps links",
            json!({
                "in_flight_mem_budget_mib": 256,
                "max_in_flight_pieces_cap": 512,
                "write_queue_max_mib": 128,
                "disk_backpressure_threshold_mib": 96,
                "write_workers_target": 8,
                "max_peers_per_torrent": 150,
                "max_global_peers": 1500,
                "max_pipeline_depth": 1536,
                "bdp_window_max_ms": 4000,
                "max_unchoked_peers": 16
            }),
        ),
    ]
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn prio_options() -> Vec<(String, String)> {
    vec![
        ("0".to_string(), "0 · Skip".to_string()),
        ("1".to_string(), "1 · Normal".to_string()),
        ("6".to_string(), "6 · High".to_string()),
        ("7".to_string(), "7 · Maximal".to_string()),
    ]
}

fn state_filter_options() -> Vec<(String, String)> {
    [
        ("all", "All States"),
        ("active", "Active"),
        ("downloading", "Downloading"),
        ("seeding", "Seeding"),
        ("stalled_dl", "Stalled DL"),
        ("paused", "Paused"),
        ("queued", "Queued"),
        ("checking", "Checking"),
        ("error", "Error"),
    ]
    .into_iter()
    .map(|(v, l)| (v.to_string(), l.to_string()))
    .collect()
}

// ── Shared async action helpers (collapse duplicated Future state machines) ───

fn fetch_transfers(app: AppState, transfers: RwSignal<Vec<TransferRow>>) {
    spawn_local(async move {
        if let Ok(v) = api_get("/api/v1/transfers").await {
            let items: Vec<TransferRow> = arr_field(&v, &["transfers", "items"])
                .iter()
                .map(TransferRow::from_value)
                .collect();
            let mut dl = 0u64;
            let mut ul = 0u64;
            for t in &items {
                dl = dl.saturating_add(t.dl);
                ul = ul.saturating_add(t.ul);
            }
            let _ = app.dl_rate_bps.try_set(dl);
            let _ = app.ul_rate_bps.try_set(ul);
            let _ = transfers.try_set(items);
        }
    });
}

fn fetch_bt_health(app: AppState, bt_telemetry: RwSignal<Value>, bt_diagnose: RwSignal<Value>) {
    if !app.is_module_running("bt-native") {
        return;
    }
    spawn_local(async move {
        if let Ok(v) = api_get("/api/v1/transfers/bt-telemetry?include_torrents=false").await {
            let _ = bt_telemetry.try_set(v);
        }
        if let Ok(v) = api_get("/api/v1/transfers/bt-diagnose").await {
            let _ = bt_diagnose.try_set(v);
        }
    });
}

fn load_bt_dials(
    app: AppState,
    bt_dials: RwSignal<Value>,
    draft_dials: RwSignal<BTreeMap<String, u64>>,
) {
    if !app.is_module_running("bt-native") {
        return;
    }
    spawn_local(async move {
        if let Ok(v) = api_get("/api/v1/transfers/bt-dials").await {
            let _ = bt_dials.try_set(v);
            let _ = draft_dials.try_set(BTreeMap::new());
        }
    });
}

fn refresh_inspector(
    hash: String,
    inspected_hash: RwSignal<Option<String>>,
    inspect_data: RwSignal<Value>,
    inspect_diag: RwSignal<Value>,
) {
    spawn_local(async move {
        let enc = url_encode(&hash);
        if let Ok(v) = api_get(&format!("/api/v1/transfers/{enc}")).await {
            if inspected_hash
                .try_get_untracked()
                .and_then(|o| o)
                .as_deref()
                == Some(hash.as_str())
            {
                let _ = inspect_data.try_set(v);
            }
        }
        if let Ok(v) = api_get(&format!("/api/v1/transfers/{enc}/diagnose")).await {
            if inspected_hash
                .try_get_untracked()
                .and_then(|o| o)
                .as_deref()
                == Some(hash.as_str())
            {
                let _ = inspect_diag.try_set(v);
            }
        }
    });
}

fn open_inspector(
    hash: String,
    inspected_hash: RwSignal<Option<String>>,
    inspect_data: RwSignal<Value>,
    inspect_diag: RwSignal<Value>,
    inspect_tab: RwSignal<String>,
) {
    if inspected_hash.try_set(Some(hash.clone())).is_some() {
        return;
    }
    let _ = inspect_data.try_set(Value::Null);
    let _ = inspect_diag.try_set(Value::Null);
    let _ = inspect_tab.try_set("general".to_string());
    refresh_inspector(hash, inspected_hash, inspect_data, inspect_diag);
}

fn read_torrent_file(
    app: AppState,
    file: web_sys::File,
    torrent_b64: RwSignal<Option<String>>,
    torrent_filename: RwSignal<String>,
    torrent_reading: RwSignal<bool>,
) {
    let fname = file.name();
    if (file.size() as usize) > MAX_TORRENT_FILE_BYTES {
        app.toast("warn", "Torrent file exceeds 32 MiB limit");
        return;
    }
    torrent_reading.set(true);
    let promise = file.array_buffer();
    spawn_local(async move {
        match JsFuture::from(promise).await {
            Ok(buf) => {
                let bytes = js_sys::Uint8Array::new(&buf).to_vec();
                if bytes.is_empty() {
                    let _ = torrent_b64.try_set(None);
                    let _ = torrent_filename.try_set(String::new());
                    app.toast("warn", "Selected .torrent file is empty");
                } else {
                    let _ = torrent_b64.try_set(Some(encode_base64(&bytes)));
                    let _ = torrent_filename.try_set(fname);
                }
            }
            Err(e) => {
                let _ = torrent_b64.try_set(None);
                let _ = torrent_filename.try_set(String::new());
                app.toast("danger", format!("Failed to read .torrent file: {e:?}"));
            }
        }
        let _ = torrent_reading.try_set(false);
    });
}

fn run_batch_control(
    app: AppState,
    selected_hashes: RwSignal<BTreeSet<String>>,
    batch_busy: RwSignal<bool>,
    action: &'static str,
    ok_label: &'static str,
) {
    let hashes: Vec<String> = selected_hashes.get_untracked().into_iter().collect();
    if hashes.is_empty() {
        return;
    }
    batch_busy.set(true);
    spawn_local(async move {
        let mut ok = 0usize;
        let mut errs = Vec::new();
        for h in &hashes {
            match api_post(
                &format!("/api/v1/transfers/{}/control", url_encode(h)),
                json!({ "action": action }),
            )
            .await
            {
                Ok(_) => ok += 1,
                Err(e) => errs.push(e.to_string()),
            }
        }
        let _ = batch_busy.try_set(false);
        if errs.is_empty() {
            app.toast("ok", format!("{ok_label} ({ok} transfer(s))"));
        } else {
            app.toast(
                "danger",
                format!(
                    "{ok_label}: {ok}/{} succeeded; error: {}",
                    hashes.len(),
                    errs[0]
                ),
            );
        }
        app.trigger_refresh();
    });
}

#[allow(clippy::too_many_arguments)]
fn spawn_dials_post(
    app: AppState,
    ep: &'static str,
    body: Value,
    bt_dials: RwSignal<Value>,
    clear_drafts: Option<RwSignal<BTreeMap<String, u64>>>,
    busy: Option<RwSignal<bool>>,
    ok_msg: String,
    err_prefix: &'static str,
) {
    if let Some(b) = busy {
        b.set(true);
    }
    spawn_local(async move {
        let res = api_post(ep, body).await;
        if let Some(b) = busy {
            let _ = b.try_set(false);
        }
        match res {
            Ok(v) => {
                let _ = bt_dials.try_set(v);
                if let Some(d) = clear_drafts {
                    let _ = d.try_set(BTreeMap::new());
                }
                app.toast("ok", ok_msg);
            }
            Err(e) => app.toast("danger", format!("{err_prefix}: {e}")),
        }
    });
}

type InspectSignals = (RwSignal<Option<String>>, RwSignal<Value>, RwSignal<Value>);

#[allow(clippy::too_many_arguments)]
fn spawn_transfer_control(
    app: AppState,
    hash: String,
    action: &'static str,
    ok_msg: String,
    err_prefix: Option<&'static str>,
    busy: Option<RwSignal<bool>>,
    refresh_list: Option<RwSignal<Vec<TransferRow>>>,
    inspect_sigs: Option<InspectSignals>,
) {
    if let Some(b) = busy {
        b.set(true);
    }
    spawn_local(async move {
        let res = api_post(
            &format!("/api/v1/transfers/{}/control", url_encode(&hash)),
            json!({ "action": action }),
        )
        .await;
        if let Some(b) = busy {
            let _ = b.try_set(false);
        }
        match res {
            Ok(_) => {
                app.toast("ok", ok_msg);
                if let Some(tr) = refresh_list {
                    fetch_transfers(app, tr);
                } else {
                    app.trigger_refresh();
                }
                if let Some((ih, id, idiag)) = inspect_sigs {
                    refresh_inspector(hash, ih, id, idiag);
                }
            }
            Err(e) => {
                if let Some(pref) = err_prefix {
                    app.toast("danger", format!("{pref}: {e}"));
                } else {
                    app.toast("danger", e.to_string());
                }
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn spawn_file_priority(
    app: AppState,
    hash: String,
    file_ids: Vec<usize>,
    prio: u8,
    ok_msg: &'static str,
    clear_sel: Option<RwSignal<BTreeSet<usize>>>,
    file_policy_err: RwSignal<Option<String>>,
    inspected_hash: RwSignal<Option<String>>,
    inspect_data: RwSignal<Value>,
    inspect_diag: RwSignal<Value>,
) {
    file_policy_err.set(None);
    spawn_local(async move {
        match api_post(
            &format!("/api/v1/transfers/{}/file-priority", url_encode(&hash)),
            json!({ "file_ids": file_ids, "priority": prio }),
        )
        .await
        {
            Ok(_) => {
                app.toast("ok", ok_msg);
                if let Some(sel) = clear_sel {
                    let _ = sel.try_set(BTreeSet::new());
                }
                refresh_inspector(hash, inspected_hash, inspect_data, inspect_diag);
            }
            Err(e) => {
                let _ = file_policy_err.try_set(Some(e.to_string()));
                app.toast("danger", e.to_string());
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn spawn_inspect_req(
    app: AppState,
    use_patch: bool,
    url: String,
    body: Value,
    ok_msg: &'static str,
    err_prefix: &'static str,
    trigger_global: bool,
    hash: String,
    inspected_hash: RwSignal<Option<String>>,
    inspect_data: RwSignal<Value>,
    inspect_diag: RwSignal<Value>,
) {
    spawn_local(async move {
        let res = if use_patch {
            api_patch(&url, body).await
        } else {
            api_post(&url, body).await
        };
        match res {
            Ok(_) => {
                app.toast("ok", ok_msg);
                refresh_inspector(hash, inspected_hash, inspect_data, inspect_diag);
                if trigger_global {
                    app.trigger_refresh();
                }
            }
            Err(e) => app.toast("danger", format!("{err_prefix}: {e}")),
        }
    });
}

fn update_draft_dial(
    draft_dials: RwSignal<BTreeMap<String, u64>>,
    key: &str,
    raw: &str,
    cur_val: u64,
    hmin: u64,
    hmax: u64,
) {
    if let Ok(n) = raw.trim().parse::<u64>() {
        let clamped = n.clamp(hmin, hmax);
        draft_dials.update(|m| {
            if clamped == cur_val {
                m.remove(key);
            } else {
                m.insert(key.to_string(), clamped);
            }
        });
    }
}

fn toggle_sort(
    sort_col: RwSignal<String>,
    sort_asc: RwSignal<bool>,
    scroll_top: RwSignal<f64>,
    col: &'static str,
) {
    if sort_col.get_untracked() == col {
        sort_asc.update(|a| *a = !*a);
    } else {
        sort_col.set(col.to_string());
        sort_asc.set(true);
    }
    scroll_top.set(0.0);
}

// ── Top-level PipelineView ───────────────────────────────────────────────────

#[component]
pub fn PipelineView(tab: Signal<PipelineTab>) -> impl IntoView {
    let app = expect_context::<AppState>();
    let tab_btns: Vec<AnyView> = [
        (PipelineTab::Transfers, "Transfers & Queue"),
        (PipelineTab::Wanted, "Wanted & Subtitles"),
        (PipelineTab::CrossSeed, "Cross-Seed"),
        (PipelineTab::History, "History & Blocklist"),
    ]
    .into_iter()
    .map(|(t, lbl)| {
        pk::btn_cls(
            Box::new(move || {
                if tab.get() == t {
                    "subnav-tab active"
                } else {
                    "subnav-tab"
                }
            }),
            lbl,
            Box::new(move || app.navigate(Route::Pipeline(t))),
        )
    })
    .collect();

    k::div(
        "",
        vec![
            k::div("subnav-bar", vec![k::div("subnav-tabs", tab_btns)]),
            k::dyn_v(Box::new(move || match tab.get() {
                PipelineTab::Transfers => transfers_workspace(app),
                PipelineTab::Wanted => wanted_workspace(app),
                PipelineTab::CrossSeed => crossseed_workspace(app),
                PipelineTab::History => history_workspace(app),
            })),
        ],
    )
}

// ── Transfers Workspace ──────────────────────────────────────────────────────

fn render_dial_list(
    list: Vec<Value>,
    cur_map: &serde_json::Map<String, Value>,
    draft_dials: RwSignal<BTreeMap<String, u64>>,
) -> AnyView {
    let items: Vec<AnyView> = list
        .into_iter()
        .map(|spec| {
            let key = s_field(&spec, &["key"]).to_string();
            let unit = s_field(&spec, &["unit"]).to_string();
            let subsys = s_field(&spec, &["subsystem"]).to_string();
            let desc = s_field(&spec, &["description"]).to_string();
            let hmin = i_field(&spec, &["hard_min"]).max(0) as u64;
            let hmax = i_field(&spec, &["hard_max"]).max(0) as u64;
            let cur_val = cur_map
                .get(&key)
                .and_then(Value::as_u64)
                .unwrap_or_else(|| i_field(&spec, &["default"]).max(0) as u64);
            let label = key.replace('_', " ");
            let k_rv = key.clone();
            let k_ri = key.clone();
            let k_nv = key.clone();
            let k_ni = key;
            k::div(
                "subbox dial-item",
                vec![
                    sk::el_s(
                        "row",
                        "gap:6px;",
                        vec![
                            k::span("field-label", label),
                            k::span("badge mono", format!("{subsys} · {hmin}..{hmax} {unit}")),
                        ],
                    ),
                    k::div_text("field-hint", desc),
                    sk::el_s(
                        "flex",
                        "gap:8px;margin-top:4px;",
                        vec![
                            pk::dial_input(
                                "range",
                                "",
                                "flex:1;",
                                hmin.to_string(),
                                hmax.to_string(),
                                Box::new(move || {
                                    draft_dials
                                        .get()
                                        .get(&k_rv)
                                        .copied()
                                        .unwrap_or(cur_val)
                                        .to_string()
                                }),
                                Box::new(move |raw| {
                                    update_draft_dial(draft_dials, &k_ri, &raw, cur_val, hmin, hmax)
                                }),
                            ),
                            pk::dial_input(
                                "number",
                                "input-sm mono",
                                "width:92px;",
                                hmin.to_string(),
                                hmax.to_string(),
                                Box::new(move || {
                                    draft_dials
                                        .get()
                                        .get(&k_nv)
                                        .copied()
                                        .unwrap_or(cur_val)
                                        .to_string()
                                }),
                                Box::new(move |raw| {
                                    update_draft_dial(draft_dials, &k_ni, &raw, cur_val, hmin, hmax)
                                }),
                            ),
                        ],
                    ),
                ],
            )
        })
        .collect();
    k::div("dial-grid", items)
}

fn render_bt_health_strip(
    app: AppState,
    bt_telemetry: RwSignal<Value>,
    bt_diagnose: RwSignal<Value>,
    bt_dials: RwSignal<Value>,
    compliance_open: RwSignal<bool>,
) -> AnyView {
    k::show_if(
        Box::new(move || app.is_module_running("bt-native")),
        Box::new(move || {
            k::dyn_v(Box::new(move || {
                let tel = bt_telemetry.get();
                let diag = bt_diagnose.get();
                let dials_v = bt_dials.get();

                // 1. VPN / Proxy Guard
                let ng = tel.get("network_guard");
                let iface = ng.map(|x| s_field(x, &["bind_interface"])).unwrap_or("");
                let iface_up = ng.map(|x| b_field(x, &["interface_up"])).unwrap_or(false);
                let proxy_on = ng
                    .map(|x| b_field(x, &["proxy_configured"]))
                    .unwrap_or(false);
                let ks_tripped = ng
                    .map(|x| b_field(x, &["kill_switch_tripped"]))
                    .unwrap_or(false);
                let ks_blocks = ng
                    .map(|x| i_field(x, &["kill_switch_blocks"]))
                    .unwrap_or(0)
                    .max(
                        tel.get("counters")
                            .map(|c| i_field(c, &["vpn_kill_switch_blocks"]))
                            .unwrap_or(0),
                    );
                let (vpn_tone, vpn_icon, vpn_lbl) = if tel.is_null() {
                    (
                        "info",
                        IconKind::Shield,
                        "VPN Guard: Loading...".to_string(),
                    )
                } else if ks_tripped {
                    (
                        "danger",
                        IconKind::Alert,
                        format!("VPN Kill Switch: Blocked ({iface} down · {ks_blocks} blk)"),
                    )
                } else if !iface.is_empty() && iface_up {
                    ("ok", IconKind::Shield, format!("VPN Guard: {iface} Bound"))
                } else if proxy_on {
                    ("ok", IconKind::Shield, "Proxy Guard: Active".to_string())
                } else if ks_blocks > 0 {
                    (
                        "warn",
                        IconKind::Warn,
                        format!("VPN Guard: {ks_blocks} blk"),
                    )
                } else {
                    ("info", IconKind::Info, "Network: Direct".to_string())
                };

                // 2. Port Reachability
                let pm = tel.get("port_mapping");
                let pm_active = pm.map(|x| b_field(x, &["active"])).unwrap_or(false);
                let pm_proto = pm.map(|x| s_field(x, &["protocol"])).unwrap_or("");
                let pm_port = pm
                    .map(|x| i_field(x, &["mapped_external_port"]))
                    .unwrap_or(0);
                let pm_err = pm.map(|x| s_field(x, &["last_error"])).unwrap_or("");
                let listen_port = i_field(&tel, &["listen_port"]);
                let listener_on = b_field(&tel, &["listener_running"]);
                let inbound_cnt = tel
                    .get("counters")
                    .map(|c| i_field(c, &["inbound_connections_accepted"]))
                    .unwrap_or(0);
                let (port_tone, port_icon, port_lbl) = if tel.is_null() {
                    ("info", IconKind::Info, "Port: Checking...".to_string())
                } else if pm_active {
                    let p = if pm_port > 0 { pm_port } else { listen_port };
                    (
                        "ok",
                        IconKind::Check,
                        format!("Port {p} Open ({pm_proto} · {inbound_cnt} in)"),
                    )
                } else if inbound_cnt > 0 {
                    (
                        "ok",
                        IconKind::Check,
                        format!("Port {listen_port} Reachable ({inbound_cnt} in)"),
                    )
                } else if !pm_err.is_empty() {
                    (
                        "warn",
                        IconKind::Warn,
                        format!("Port {listen_port}: {pm_err}"),
                    )
                } else if listener_on {
                    (
                        "info",
                        IconKind::Info,
                        format!("Port {listen_port} Listening (0 in)"),
                    )
                } else {
                    ("warn", IconKind::Warn, "Port Listener Off".to_string())
                };

                // 3. BTN/PTP Gate
                let strict = b_field(&tel, &["strict_private_mode_active"]);
                let audit = tel.get("compliance_audit");
                let compliant = audit
                    .map(|a| b_field(a, &["overall_compliant"]))
                    .unwrap_or(true);
                let checks_passed = audit
                    .and_then(Value::as_object)
                    .map(|m| {
                        m.iter()
                            .filter(|(k, v)| {
                                k.as_str() != "overall_compliant" && v.as_bool() == Some(true)
                            })
                            .count()
                    })
                    .unwrap_or(0);
                let wl_blocks = tel
                    .get("counters")
                    .map(|c| i_field(c, &["strict_whitelist_blocks"]))
                    .unwrap_or(0);
                let (gate_tone, gate_icon, gate_lbl) = if tel.is_null() {
                    (
                        "info",
                        IconKind::Shield,
                        "BTN/PTP Gate: Loading...".to_string(),
                    )
                } else if !compliant {
                    (
                        "danger",
                        IconKind::Alert,
                        format!("BTN/PTP Gate: Violation ({checks_passed}/13)"),
                    )
                } else if strict {
                    (
                        "ok",
                        IconKind::Shield,
                        format!("BTN/PTP Gate: Fail-Closed · {checks_passed}/13 ({wl_blocks} blk)"),
                    )
                } else {
                    (
                        "warn",
                        IconKind::Warn,
                        format!("BTN/PTP Gate: Strict Off · {checks_passed}/13"),
                    )
                };

                // 4. Memory / Autopilot
                let rss_bytes = tel
                    .get("host_memory")
                    .map(|h| i_field(h, &["process_rss_bytes"]))
                    .unwrap_or(0)
                    .max(i_field(&tel, &["process_rss_bytes"]))
                    .max(0) as u64;
                let rss_mib = rss_bytes / (1024 * 1024);
                let pressure = tel
                    .get("host_memory")
                    .map(|h| s_field(h, &["pressure_level"]))
                    .filter(|s| !s.is_empty())
                    .unwrap_or("normal");
                let auto_on = if !dials_v.is_null() {
                    b_field(&dials_v, &["auto_tune_enabled"])
                } else {
                    b_field(&diag, &["auto_tune_enabled"])
                };
                let (mem_tone, mem_icon) = match pressure.to_ascii_lowercase().as_str() {
                    "high" | "critical" => ("danger", IconKind::Alert),
                    "elevated" => ("warn", IconKind::Warn),
                    _ => ("ok", IconKind::Sliders),
                };
                let mem_lbl = format!(
                    "RSS {rss_mib} MiB · {pressure} · Auto-Tune {}",
                    if auto_on { "On" } else { "Off" }
                );

                // Bottlenecks from /api/v1/transfers/bt-diagnose
                let bottlenecks = arr_field(&diag, &["bottlenecks"]).to_vec();
                let top_bn = bottlenecks.first().cloned();
                let bn_count = bottlenecks.len();

                let mut strip_kids = vec![hk::div_role(
                    "bt-health-strip",
                    "",
                    "region",
                    "BitTorrent Health and Safety Strip",
                    vec![
                        pk::span_kids_title(
                            "bt-health-pill",
                            "Network Guard / VPN Kill-Switch status".to_string(),
                            vec![hk::badge_icon(vpn_tone, vpn_lbl, vpn_icon)],
                        ),
                        pk::span_kids_title(
                            "bt-health-pill",
                            "Listener & NAT-PMP/UPnP Port Reachability".to_string(),
                            vec![hk::badge_icon(port_tone, port_lbl, port_icon)],
                        ),
                        hk::btn_kids(
                            "bt-health-btn",
                            "",
                            "Click to inspect Private Tracker Compliance Audit & Whitelist Gate"
                                .to_string(),
                            String::new(),
                            Box::new(move || compliance_open.update(|v| *v = !*v)),
                            vec![hk::badge_icon(gate_tone, gate_lbl, gate_icon)],
                        ),
                        hk::btn_kids(
                            "bt-health-btn",
                            "",
                            "Click to open BT Tuning Dials & RL Autopilot Drawer".to_string(),
                            String::new(),
                            Box::new(move || app.transfer_dials_open.update(|v| *v = !*v)),
                            vec![hk::badge_icon(mem_tone, mem_lbl, mem_icon)],
                        ),
                    ],
                )];

                if let Some(bn) = top_bn {
                    let sev = s_field(&bn, &["severity"]).to_string();
                    let sum = s_field(&bn, &["summary"]).to_string();
                    let act = s_field(&bn, &["suggested_action"]).to_string();
                    let high = sev.eq_ignore_ascii_case("high");
                    let cls = if high { "banner danger" } else { "banner warn" };
                    let tone = if high { "danger" } else { "warn" };
                    let mut left = vec![
                        sk::status_badge(tone, format!("BT Bottleneck ({bn_count})")),
                        hk::span_ex("", "font-weight:600;", String::new(), sum),
                    ];
                    if !act.is_empty() {
                        left.push(k::span("field-hint", act));
                    }
                    strip_kids.push(hk::div_role(
                        cls,
                        "",
                        "status",
                        "",
                        vec![
                            sk::el_s("flex wrap", "min-width:0;flex:1;", left),
                            k::btn(
                                "btn xs",
                                "Open Dials",
                                Box::new(move || app.transfer_dials_open.set(true)),
                            ),
                        ],
                    ));
                }

                strip_kids.push(k::show_if(
                    Box::new(move || compliance_open.get()),
                    Box::new(move || {
                        k::dyn_v(Box::new(move || {
                            let t = bt_telemetry.get();
                            let audit_obj = t
                                .get("compliance_audit")
                                .and_then(Value::as_object)
                                .cloned();
                            let violations = t
                                .get("compliance_audit")
                                .map(|a| arr_field(a, &["violations"]).to_vec())
                                .unwrap_or_default();
                            let ssrf = t
                                .get("counters")
                                .map(|c| i_field(c, &["ssrf_blocks"]))
                                .unwrap_or(0);
                            let wl = t
                                .get("counters")
                                .map(|c| i_field(c, &["strict_whitelist_blocks"]))
                                .unwrap_or(0);
                            let bep27 = t
                                .get("counters")
                                .map(|c| i_field(c, &["bep27_private_guards_enforced"]))
                                .unwrap_or(0);
                            let mut card_kids = vec![pk::card_head_sub(
                                "Private Tracker Compliance Audit & BTN/PTP Gate",
                                format!(
                                    "Whitelist blocks: {wl} · SSRF blocks: {ssrf} · BEP-27 guards: {bep27}"
                                ),
                                k::btn(
                                    "btn xs",
                                    "Close",
                                    Box::new(move || compliance_open.set(false)),
                                ),
                            )];
                            if !violations.is_empty() {
                                let joined = violations
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .collect::<Vec<_>>()
                                    .join("; ");
                                card_kids.push(k::div(
                                    "banner danger",
                                    vec![k::span("", format!("Violations: {joined}"))],
                                ));
                            }
                            let badges: Vec<AnyView> = audit_obj
                                .unwrap_or_default()
                                .into_iter()
                                .filter_map(|(key, val)| {
                                    val.as_bool().map(|ok| {
                                        sk::status_badge(
                                            if ok { "ok" } else { "danger" },
                                            key.replace('_', " "),
                                        )
                                    })
                                })
                                .collect();
                            card_kids.push(k::div("flex wrap", badges));
                            k::div("card", card_kids)
                        }))
                    }),
                ));

                sk::el_s("stack", "gap:8px;", strip_kids)
            }))
        }),
    )
}

fn render_dials_drawer(
    app: AppState,
    bt_dials: RwSignal<Value>,
    draft_dials: RwSignal<BTreeMap<String, u64>>,
    dials_busy: RwSignal<bool>,
) -> AnyView {
    k::show_if(
        Box::new(move || app.transfer_dials_open.get()),
        Box::new(move || {
            k::dyn_v(Box::new(move || {
                let dv = bt_dials.get();
                let epoch = i_field(&dv, &["tuning_epoch"]);
                let auto_on = b_field(&dv, &["auto_tune_enabled"]);
                let pressure = s_field(&dv, &["pressure_level"]).to_string();
                let specs = arr_field(&dv, &["specs"]).to_vec();
                let current_dials = dv
                    .get("dials")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let canary = dv
                    .get("canary")
                    .filter(|c| b_field(c, &["active"]))
                    .cloned();

                let macro_specs: Vec<Value> = specs
                    .iter()
                    .filter(|s| s_field(s, &["tier"]) == "macro")
                    .cloned()
                    .collect();
                let adv_specs: Vec<Value> = specs
                    .iter()
                    .filter(|s| s_field(s, &["tier"]) != "macro")
                    .cloned()
                    .collect();
                let macro_cnt = macro_specs.len();
                let adv_cnt = adv_specs.len();

                let preset_btns: Vec<AnyView> = dial_presets()
                    .into_iter()
                    .map(|(name, tip, patch)| {
                        let p_name = name.to_string();
                        pk::btn_ex(pk::BtnCfg {
                            cls: Box::new(|| "btn sm"),
                            disabled: Box::new(move || dials_busy.get()),
                            title: tip,
                            role: "",
                            stop_prop: false,
                            on_click: Box::new(move || {
                                let payload = json!({
                                    "patch": patch.clone(),
                                    "canary_ttl_secs": 180,
                                    "reason": format!("preset:{p_name}")
                                });
                                spawn_dials_post(
                                    app,
                                    "/api/v1/transfers/bt-dials",
                                    payload,
                                    bt_dials,
                                    Some(draft_dials),
                                    Some(dials_busy),
                                    format!("Applied preset '{p_name}' (180s canary)"),
                                    "Preset apply failed",
                                );
                            }),
                            kids: vec![sk::text(name)],
                        })
                    })
                    .collect();

                let mut body = vec![k::div(
                    "subbox stack",
                    vec![
                        k::div(
                            "row",
                            vec![
                                k::span(
                                    "field-label",
                                    "Layer 1 · Safe Presets & RL Autopilot".to_string(),
                                ),
                                k::div(
                                    "flex wrap",
                                    vec![
                                        k::btn_dis(
                                            if auto_on { "btn sm primary" } else { "btn sm" },
                                            if auto_on {
                                                "RL Auto-Tune: ON"
                                            } else {
                                                "RL Auto-Tune: OFF"
                                            },
                                            Box::new(move || dials_busy.get()),
                                            "",
                                            Box::new(move || {
                                                let next = !auto_on;
                                                spawn_dials_post(
                                                    app,
                                                    "/api/v1/transfers/bt-rl",
                                                    json!({ "action": "set_enabled", "enabled": next }),
                                                    bt_dials,
                                                    None,
                                                    Some(dials_busy),
                                                    if next {
                                                        "RL Auto-Tune enabled"
                                                    } else {
                                                        "RL Auto-Tune paused"
                                                    }
                                                    .to_string(),
                                                    "RL toggle failed",
                                                );
                                            }),
                                        ),
                                        k::btn_dis(
                                            "btn sm",
                                            "Reset RL",
                                            Box::new(move || dials_busy.get()),
                                            "",
                                            Box::new(move || {
                                                spawn_dials_post(
                                                    app,
                                                    "/api/v1/transfers/bt-rl",
                                                    json!({ "action": "reset_all" }),
                                                    bt_dials,
                                                    None,
                                                    Some(dials_busy),
                                                    "RL bandit state reset".to_string(),
                                                    "RL reset failed",
                                                );
                                            }),
                                        ),
                                    ],
                                ),
                            ],
                        ),
                        k::div("flex wrap", preset_btns),
                    ],
                )];

                if let Some(c) = canary {
                    let ttl = i_field(&c, &["ttl_secs"]);
                    let exp = short_iso_time(s_field(&c, &["expires_at_utc"]));
                    let reason = s_field(&c, &["reason"]).to_string();
                    let prev = c
                        .get("previous_dials")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    let patch = c
                        .get("applied_patch")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    let diffs: Vec<String> = patch
                        .iter()
                        .map(|(key, val)| {
                            let old = prev
                                .get(key)
                                .and_then(Value::as_u64)
                                .map(|x| x.to_string())
                                .unwrap_or_else(|| "?".to_string());
                            let new = val
                                .as_u64()
                                .map(|x| x.to_string())
                                .unwrap_or_else(|| val.to_string());
                            format!("{key}: {old} → {new}")
                        })
                        .collect();
                    body.push(hk::div_role(
                        "banner warn",
                        "",
                        "status",
                        "",
                        vec![
                            sk::el_s(
                                "stack",
                                "gap:4px;flex:1;min-width:0;",
                                vec![
                                    k::div(
                                        "flex wrap",
                                        vec![
                                            sk::status_badge(
                                                "warn",
                                                format!("Canary Active · TTL {ttl}s (exp {exp})"),
                                            ),
                                            k::span("field-hint", reason),
                                        ],
                                    ),
                                    k::div_text("mono field-hint", diffs.join(" · ")),
                                ],
                            ),
                            k::div(
                                "flex",
                                vec![
                                    k::btn(
                                        "btn sm primary",
                                        "Commit",
                                        Box::new(move || {
                                            spawn_dials_post(
                                                app,
                                                "/api/v1/transfers/bt-dials/commit",
                                                json!({}),
                                                bt_dials,
                                                None,
                                                None,
                                                "Canary dials committed".to_string(),
                                                "Commit failed",
                                            );
                                        }),
                                    ),
                                    k::btn(
                                        "btn sm danger",
                                        "Rollback",
                                        Box::new(move || {
                                            spawn_dials_post(
                                                app,
                                                "/api/v1/transfers/bt-dials/rollback",
                                                json!({}),
                                                bt_dials,
                                                Some(draft_dials),
                                                None,
                                                "Canary rolled back".to_string(),
                                                "Rollback failed",
                                            );
                                        }),
                                    ),
                                ],
                            ),
                        ],
                    ));
                }

                body.push(k::show_if(
                    Box::new(move || !draft_dials.with(|m| m.is_empty())),
                    Box::new(move || {
                        k::div(
                            "banner info",
                            vec![
                                k::dyn_v(Box::new(move || {
                                    k::span(
                                        "",
                                        format!(
                                            "{} pending dial change(s) ready to apply as a 180s canary.",
                                            draft_dials.with(|m| m.len())
                                        ),
                                    )
                                })),
                                k::div(
                                    "flex",
                                    vec![
                                        k::btn(
                                            "btn sm ghost",
                                            "Discard",
                                            Box::new(move || draft_dials.set(BTreeMap::new())),
                                        ),
                                        k::btn_dis(
                                            "btn sm primary",
                                            "Apply Canary",
                                            Box::new(move || dials_busy.get()),
                                            "",
                                            Box::new(move || {
                                                let patch_map = draft_dials.get_untracked();
                                                if patch_map.is_empty() {
                                                    return;
                                                }
                                                spawn_dials_post(
                                                    app,
                                                    "/api/v1/transfers/bt-dials",
                                                    json!({
                                                        "patch": patch_map,
                                                        "canary_ttl_secs": 180,
                                                        "reason": "ui_dials_drawer"
                                                    }),
                                                    bt_dials,
                                                    Some(draft_dials),
                                                    Some(dials_busy),
                                                    "Applied dial changes (180s canary)".to_string(),
                                                    "Dial update failed",
                                                );
                                            }),
                                        ),
                                    ],
                                ),
                            ],
                        )
                    }),
                ));

                // Layer 2: Macro Dials
                let macro_body = if specs.is_empty() {
                    k::div_text("field-hint", "Loading tuning dials...".to_string())
                } else {
                    render_dial_list(macro_specs, &current_dials, draft_dials)
                };
                body.push(sk::el_s(
                    "stack",
                    "gap:8px;",
                    vec![
                        k::div(
                            "row",
                            vec![
                                k::span(
                                    "field-label",
                                    format!("Layer 2 · Macro Dials ({macro_cnt})"),
                                ),
                                k::span(
                                    "field-hint",
                                    "Server-driven schema from /api/v1/transfers/bt-dials"
                                        .to_string(),
                                ),
                            ],
                        ),
                        macro_body,
                    ],
                ));

                // Layer 3: Advanced Dials
                if !adv_specs.is_empty() {
                    body.push(hk::details_box(
                        "subbox",
                        "",
                        "",
                        "cursor:pointer;font-weight:600;font-size:13px;",
                        format!("Layer 3 · Advanced Dials ({adv_cnt})"),
                        vec![sk::el_s(
                            "",
                            "margin-top:10px;",
                            vec![render_dial_list(adv_specs, &current_dials, draft_dials)],
                        )],
                    ));
                }

                pk::drawer(
                    "Native BT Dials and Autopilot",
                    Box::new(move || app.transfer_dials_open.set(false)),
                    vec![
                        pk::h3_cls(
                            "",
                            Box::new(|| "Native BT Engine — 3-Layer Tuning Dials".to_string()),
                        ),
                        k::div_text(
                            "field-hint mono",
                            format!(
                                "Epoch #{epoch} · Pressure: {pressure} · {} server specs",
                                specs.len()
                            ),
                        ),
                    ],
                    k::div(
                        "flex",
                        vec![
                            k::btn(
                                "btn sm",
                                "Refresh",
                                Box::new(move || load_bt_dials(app, bt_dials, draft_dials)),
                            ),
                            k::btn(
                                "btn sm",
                                "Close",
                                Box::new(move || app.transfer_dials_open.set(false)),
                            ),
                        ],
                    ),
                    body,
                )
            }))
        }),
    )
}

#[allow(clippy::too_many_arguments)]
fn render_transfer_row(
    app: AppState,
    idx: usize,
    hash: String,
    transfers: RwSignal<Vec<TransferRow>>,
    filtered_rows: Memo<Vec<TransferRow>>,
    row_by_hash: Memo<HashMap<String, TransferRow>>,
    selected_hashes: RwSignal<BTreeSet<String>>,
    focused_idx: RwSignal<Option<usize>>,
    inspected_hash: RwSignal<Option<String>>,
    inspect_data: RwSignal<Value>,
    inspect_diag: RwSignal<Value>,
    inspect_tab: RwSignal<String>,
) -> AnyView {
    let h_cls = hash.clone();
    let h_foc = hash.clone();
    let h_chk = hash.clone();
    let h_chk_val = hash.clone();
    let h_open = hash.clone();
    let h_cell = hash.clone();
    let h_st = hash.clone();
    let h_pct = hash.clone();
    let h_spd = hash.clone();
    let h_sz = hash.clone();
    let h_rat = hash.clone();
    let h_act = hash;

    let cells = vec![
        pk::td_stop(pk::checkbox(
            "Select transfer",
            Box::new(move || selected_hashes.with(|s| s.contains(&h_chk_val))),
            Box::new(move |checked| {
                let h = h_chk.clone();
                selected_hashes.update(|s| {
                    if checked {
                        s.insert(h);
                    } else {
                        s.remove(&h);
                    }
                });
            }),
        )),
        hk::td_ex(
            "",
            "",
            String::new(),
            vec![k::dyn_v(Box::new(move || {
                let Some(r) = row_by_hash.with(|m| m.get(&h_cell).cloned()) else {
                    return sk::empty();
                };
                let show_err_hint = !r.tracker_status.is_empty()
                    && (r.client_state.to_ascii_lowercase().contains("stall")
                        || r.state.to_ascii_lowercase().contains("err")
                        || r.tracker_status.to_ascii_lowercase().contains("err")
                        || r.tracker_status
                            .to_ascii_lowercase()
                            .contains("unregistered"));
                let tracker_line = if show_err_hint && !r.tracker.is_empty() {
                    format!("{} · {}", r.tracker, r.tracker_status)
                } else if show_err_hint {
                    r.tracker_status.clone()
                } else {
                    r.tracker.clone()
                };
                let mut top = vec![hk::span_ex(
                    "sensitive-text trunc",
                    "font-weight:600;",
                    String::new(),
                    r.name,
                )];
                if r.is_private {
                    top.push(pk::span_kids_title(
                        "badge violet",
                        "Private tracker (BEP-27 locked)".to_string(),
                        vec![
                            sk::icon(IconKind::Shield, 11),
                            k::span("", "Priv".to_string()),
                        ],
                    ));
                }
                let mut bot = Vec::new();
                if !tracker_line.is_empty() {
                    bot.push(k::span("field-hint sensitive-text trunc", tracker_line));
                }
                if !r.category.is_empty() {
                    bot.push(k::span("badge info", r.category));
                }
                for tg in r.tags.into_iter().take(2) {
                    bot.push(k::span("badge", tg));
                }
                k::div(
                    "",
                    vec![
                        sk::el_s("flex", "gap:6px;min-width:0;", top),
                        sk::el_s("flex", "gap:4px;min-width:0;overflow:hidden;", bot),
                    ],
                )
            }))],
        ),
        hk::td_ex(
            "",
            "",
            String::new(),
            vec![k::dyn_v(Box::new(move || {
                let Some(r) = row_by_hash.with(|m| m.get(&h_st).cloned()) else {
                    return sk::empty();
                };
                let (tone, icon, lbl) = transfer_status_visual(&r.state, &r.client_state);
                let tip = if r.tracker_status.is_empty() {
                    format!("state={} client_state={}", r.state, r.client_state)
                } else {
                    format!("{} · {}", r.client_state, r.tracker_status)
                };
                pk::span_kids_title("", tip, vec![hk::badge_icon(tone, lbl, icon)])
            }))],
        ),
        hk::td_ex(
            "",
            "min-width:120px;",
            String::new(),
            vec![k::dyn_v(Box::new(move || {
                let Some(r) = row_by_hash.with(|m| m.get(&h_pct).cloned()) else {
                    return sk::empty();
                };
                let eta = if r.pct < 100.0 && r.dl > 0 && r.total_bytes > r.downloaded_bytes {
                    let secs = ((r.total_bytes - r.downloaded_bytes) / r.dl) as i64;
                    format!(" · ETA {}", fmt_duration(secs))
                } else {
                    String::new()
                };
                let fill_cls = match transfer_bucket(&r.state, &r.client_state) {
                    TransferBucket::Error => "progress-fill danger",
                    TransferBucket::StalledDl => "progress-fill warn",
                    TransferBucket::Seeding => "progress-fill ok",
                    _ if r.pct >= 100.0 => "progress-fill ok",
                    _ => "progress-fill",
                };
                k::div(
                    "",
                    vec![
                        sk::div_ts("mono", "font-size:12px;", format!("{:.1}%{eta}", r.pct)),
                        pk::progress_track(fill_cls, r.pct),
                    ],
                )
            }))],
        ),
        hk::td_ex(
            "mono nowrap",
            "",
            String::new(),
            vec![k::dyn_v(Box::new(move || {
                let (dl, ul) =
                    row_by_hash.with(|m| m.get(&h_spd).map(|r| (r.dl, r.ul)).unwrap_or((0, 0)));
                k::div(
                    "",
                    vec![
                        k::div_text("", format!("↓ {}", fmt_speed(dl))),
                        k::div_text("field-hint", format!("↑ {}", fmt_speed(ul))),
                    ],
                )
            }))],
        ),
        hk::td_ex(
            "mono nowrap",
            "",
            String::new(),
            vec![k::dyn_v(Box::new(move || {
                k::span(
                    "",
                    fmt_bytes(
                        row_by_hash.with(|m| m.get(&h_sz).map(|r| r.total_bytes).unwrap_or(0)),
                    ),
                )
            }))],
        ),
        hk::td_ex(
            "mono nowrap sensitive-text",
            "",
            String::new(),
            vec![k::dyn_v(Box::new(move || {
                let (ratio, seed_secs, up_b, tip) = row_by_hash.with(|m| {
                    m.get(&h_rat)
                        .map(|r| {
                            let t = format!(
                                "Added: {} · Last active: {}",
                                if r.added_at.is_empty() {
                                    "—".to_string()
                                } else {
                                    short_iso_time(&r.added_at)
                                },
                                if r.last_activity_at.is_empty() {
                                    "—".to_string()
                                } else {
                                    short_iso_time(&r.last_activity_at)
                                },
                            );
                            (r.ratio, r.seed_secs, r.uploaded_bytes, t)
                        })
                        .unwrap_or((0.0, 0, 0, String::new()))
                });
                let top = if seed_secs > 0 {
                    format!("{ratio:.2} · {}", fmt_duration(seed_secs))
                } else {
                    format!("{ratio:.2}")
                };
                pk::div_title(
                    "",
                    "",
                    tip,
                    vec![
                        k::div_text("", top),
                        k::div_text("field-hint", format!("↑ {}", fmt_bytes(up_b))),
                    ],
                )
            }))],
        ),
        hk::td_ex(
            "",
            "",
            String::new(),
            vec![k::dyn_v(Box::new(move || {
                let is_paused = row_by_hash.with(|m| {
                    m.get(&h_act).is_some_and(|r| {
                        transfer_bucket(&r.state, &r.client_state) == TransferBucket::Paused
                    })
                });
                let act_busy = hk::sig_bool(false);
                let h_i = h_act.clone();
                let h_c = h_act.clone();
                let h_g = h_act.clone();
                let act = if is_paused { "resume" } else { "pause" };
                let act_lbl = if is_paused { "Resume" } else { "Pause" };
                sk::el_s(
                    "flex",
                    "gap:4px;",
                    vec![
                        pk::btn_stop(
                            "btn xs",
                            "Inspect",
                            Box::new(|| false),
                            Box::new(move || {
                                focused_idx.set(Some(idx));
                                open_inspector(
                                    h_i.clone(),
                                    inspected_hash,
                                    inspect_data,
                                    inspect_diag,
                                    inspect_tab,
                                );
                            }),
                        ),
                        pk::btn_stop(
                            "btn xs",
                            act_lbl,
                            Box::new(move || act_busy.get()),
                            Box::new(move || {
                                spawn_transfer_control(
                                    app,
                                    h_c.clone(),
                                    act,
                                    format!("Transfer {act}d"),
                                    None,
                                    Some(act_busy),
                                    Some(transfers),
                                    None,
                                );
                            }),
                        ),
                        pk::btn_stop(
                            "btn xs",
                            "Globe",
                            Box::new(|| false),
                            Box::new(move || {
                                app.globe_hash_filter.set(Some(h_g.clone()));
                                app.navigate(Route::Globe);
                            }),
                        ),
                    ],
                )
            }))],
        ),
    ];

    pk::transfer_tr(
        Box::new(move || {
            let mut cls = "clickable".to_string();
            if selected_hashes.with(|s| s.contains(&h_cls)) {
                cls.push_str(" row-selected");
            }
            if focused_idx
                .get()
                .and_then(|fi| filtered_rows.with(|v| v.get(fi).map(|r| r.hash == h_foc)))
                == Some(true)
            {
                cls.push_str(" row-focused");
            }
            cls
        }),
        Box::new(move || {
            let h = if app.density.get() == "compact" {
                46
            } else {
                58
            };
            format!("height:{h}px;")
        }),
        Box::new(move || {
            focused_idx.set(Some(idx));
            open_inspector(
                h_open.clone(),
                inspected_hash,
                inspect_data,
                inspect_diag,
                inspect_tab,
            );
        }),
        cells,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_transfers_table(
    app: AppState,
    transfers: RwSignal<Vec<TransferRow>>,
    filtered_rows: Memo<Vec<TransferRow>>,
    row_by_hash: Memo<HashMap<String, TransferRow>>,
    vwin: Memo<crate::components::primitives::VirtualWindow>,
    scroll_top: RwSignal<f64>,
    sort_col: RwSignal<String>,
    sort_asc: RwSignal<bool>,
    selected_hashes: RwSignal<BTreeSet<String>>,
    focused_idx: RwSignal<Option<usize>>,
    inspected_hash: RwSignal<Option<String>>,
    inspect_data: RwSignal<Value>,
    inspect_diag: RwSignal<Value>,
    inspect_tab: RwSignal<String>,
) -> AnyView {
    let sort_th = |col: &'static str, label: &'static str| {
        pk::sortable_th(
            Box::new(move || {
                let arrow = if sort_col.get() == col {
                    if sort_asc.get() {
                        " ▲"
                    } else {
                        " ▼"
                    }
                } else {
                    ""
                };
                format!("{label}{arrow}")
            }),
            Box::new(move || toggle_sort(sort_col, sort_asc, scroll_top, col)),
        )
    };
    let select_all = pk::checkbox(
        "Select all visible transfers",
        Box::new(move || {
            let list = filtered_rows.get();
            !list.is_empty() && selected_hashes.with(|s| list.iter().all(|r| s.contains(&r.hash)))
        }),
        Box::new(move |checked| {
            let list = filtered_rows.get_untracked();
            selected_hashes.update(|s| {
                if checked {
                    for r in list {
                        s.insert(r.hash);
                    }
                } else {
                    s.clear();
                }
            });
        }),
    );
    let ths = vec![
        pk::th_cell("width:36px;", select_all),
        sort_th("name", "Name & Tracker"),
        sort_th("state", "State"),
        sort_th("progress", "Progress"),
        sort_th("speed", "Speed (↓ / ↑)"),
        sort_th("size", "Size"),
        sort_th("ratio", "Ratio / Up"),
        pk::th_cell("", sk::text("Actions")),
    ];

    view! {
        <div class="table-wrap vscroll-table" on:scroll=on_virtual_scroll(scroll_top)>
            <table>
                <thead><tr>{ths}</tr></thead>
                <tbody>
                    {move || {
                        let top = vwin.get().top_pad_px;
                        (top > 0.0).then(|| pk::vpad_tr(top))
                    }}
                    <For
                        each=move || {
                            let w = vwin.get();
                            let list = filtered_rows.get();
                            let start = w.start.min(list.len());
                            let end = w.end.min(list.len());
                            (start..end)
                                .map(|idx| (idx, list[idx].hash.clone()))
                                .collect::<Vec<_>>()
                        }
                        key=|(_idx, hash)| hash.clone()
                        children=move |(idx, hash)| {
                            render_transfer_row(
                                app,
                                idx,
                                hash,
                                transfers,
                                filtered_rows,
                                row_by_hash,
                                selected_hashes,
                                focused_idx,
                                inspected_hash,
                                inspect_data,
                                inspect_diag,
                                inspect_tab,
                            )
                        }
                    />
                    {move || {
                        let bot = vwin.get().bottom_pad_px;
                        (bot > 0.0).then(|| pk::vpad_tr(bot))
                    }}
                </tbody>
            </table>
        </div>
    }
    .into_any()
}

#[allow(clippy::too_many_arguments)]
fn render_add_transfer_modal(
    app: AppState,
    bt_telemetry: RwSignal<Value>,
    magnet_in: RwSignal<String>,
    cat_in: RwSignal<String>,
    paused_in: RwSignal<bool>,
    torrent_b64: RwSignal<Option<String>>,
    torrent_filename: RwSignal<String>,
    torrent_reading: RwSignal<bool>,
    drag_over: RwSignal<bool>,
) -> AnyView {
    k::show_if(
        Box::new(move || app.transfer_add_open.get()),
        Box::new(move || {
            k::dyn_v(Box::new(move || {
                let public_disc_off = bt_telemetry
                    .get()
                    .get("public_discovery_compiled")
                    .and_then(Value::as_bool)
                    == Some(false);
                let title = if public_disc_off {
                    "Add .torrent File (Primary)"
                } else {
                    "Add Torrent or Magnet"
                };
                let mut drop_head = vec![k::span(
                    "field-label",
                    if public_disc_off {
                        ".torrent File (Primary)"
                    } else {
                        ".torrent File"
                    }
                    .to_string(),
                )];
                if public_disc_off {
                    drop_head.push(k::span("badge ok", "Primary".to_string()));
                }
                let mut body = Vec::new();
                if public_disc_off {
                    body.push(k::div(
                        "banner info",
                        vec![k::span(
                            "",
                            "Private-tracker build: Monarr BT public discovery (DHT/BEP-9) is disabled. Upload a .torrent file as the primary method; magnet links are only accepted by backends with public discovery.".to_string(),
                        )],
                    ));
                }
                body.push(pk::drop_zone(
                    drag_over,
                    Box::new(move |file| {
                        read_torrent_file(
                            app,
                            file,
                            torrent_b64,
                            torrent_filename,
                            torrent_reading,
                        );
                    }),
                    vec![
                        k::div("row", drop_head),
                        pk::file_input(
                            ".torrent,application/x-bittorrent",
                            Box::new(|| false),
                            Box::new(move |_input, file| {
                                read_torrent_file(
                                    app,
                                    file,
                                    torrent_b64,
                                    torrent_filename,
                                    torrent_reading,
                                );
                            }),
                        ),
                        k::div(
                            "field-hint",
                            vec![k::dyn_v(Box::new(move || {
                                let msg = if torrent_reading.get() {
                                    "Reading .torrent file...".to_string()
                                } else if !torrent_filename.get().is_empty() {
                                    format!("Loaded: {}", torrent_filename.get())
                                } else {
                                    "Drop a .torrent file here or browse from disk.".to_string()
                                };
                                k::span("", msg)
                            }))],
                        ),
                        k::show_if(
                            Box::new(move || torrent_b64.get().is_some()),
                            Box::new(move || {
                                k::btn(
                                    "btn xs",
                                    "Clear .torrent File",
                                    Box::new(move || {
                                        torrent_b64.set(None);
                                        torrent_filename.set(String::new());
                                    }),
                                )
                            }),
                        ),
                    ],
                ));
                body.push(sk::el_s(
                    "stack",
                    "gap:4px;",
                    vec![
                        hk::label_for(
                            "",
                            if public_disc_off {
                                "Magnet URI (External / Public Backends Only)"
                            } else {
                                "Or Magnet URI"
                            }
                            .to_string(),
                        ),
                        sk::input_sig("text", "", "", "magnet:?xt=urn:btih:...", magnet_in),
                    ],
                ));
                body.push(sk::input_sig(
                    "text",
                    "",
                    "",
                    "Category (optional, e.g. tv-sonarr)",
                    cat_in,
                ));
                body.push(k::check("Start paused", paused_in));
                body.push(k::btn_dis(
                    "btn primary",
                    "Add Transfer",
                    Box::new(move || torrent_reading.get()),
                    "",
                    Box::new(move || {
                        let b64 = torrent_b64.get_untracked();
                        let m = magnet_in.get_untracked();
                        let m_trim = m.trim();
                        let c = cat_in.get_untracked();
                        let c_trim = c.trim();
                        let paused = paused_in.get_untracked();

                        let mut req_body = serde_json::Map::new();
                        if let Some(encoded) = b64.filter(|s| !s.is_empty()) {
                            req_body.insert("torrent_base64".to_string(), Value::String(encoded));
                        } else if m_trim.len() >= 7 && m_trim[..7].eq_ignore_ascii_case("magnet:") {
                            req_body
                                .insert("magnet".to_string(), Value::String(m_trim.to_string()));
                        } else if !m_trim.is_empty() {
                            app.toast(
                                "warn",
                                "Enter a valid magnet: URI or upload a .torrent file",
                            );
                            return;
                        } else {
                            app.toast("warn", "Upload a .torrent file or enter a magnet: URI");
                            return;
                        }
                        if !c_trim.is_empty() {
                            req_body
                                .insert("category".to_string(), Value::String(c_trim.to_string()));
                        }
                        if paused {
                            req_body.insert("paused".to_string(), Value::Bool(true));
                        }

                        spawn_local(async move {
                            match api_post("/api/v1/transfers", Value::Object(req_body)).await {
                                Ok(_) => {
                                    app.transfer_add_open.set(false);
                                    let _ = magnet_in.try_set(String::new());
                                    let _ = cat_in.try_set(String::new());
                                    let _ = paused_in.try_set(false);
                                    let _ = torrent_b64.try_set(None);
                                    let _ = torrent_filename.try_set(String::new());
                                    app.toast("ok", "Transfer added");
                                    app.trigger_refresh();
                                }
                                Err(e) => app.toast("danger", e.to_string()),
                            }
                        });
                    }),
                ));

                pk::modal(
                    "modal-card narrow",
                    "",
                    Rc::new(move || app.transfer_add_open.set(false)),
                    pk::h3_cls("", Box::new(move || title.to_string())),
                    body,
                )
            }))
        }),
    )
}

fn transfers_workspace(app: AppState) -> AnyView {
    let transfers = RwSignal::new(Vec::<TransferRow>::new());
    let search_raw = hk::sig_str("");
    let search_debounced = hk::sig_str("");
    let search_seq = RwSignal::new(0u64);
    let state_filter = hk::sig_str("all");
    let backend_filter = hk::sig_str("all");
    let tracker_filter = hk::sig_str("all");
    let category_filter = hk::sig_str("all");
    let sort_col = hk::sig_str("activity");
    let sort_asc = hk::sig_bool(true);
    let scroll_top = RwSignal::new(0.0f64);
    let selected_hashes = RwSignal::new(BTreeSet::<String>::new());
    let focused_idx = RwSignal::new(Option::<usize>::None);
    let batch_busy = hk::sig_bool(false);

    // Inspector signals
    let inspected_hash = RwSignal::new(Option::<String>::None);
    let inspect_data = hk::sig_null();
    let inspect_diag = hk::sig_null();
    let inspect_tab = hk::sig_str("general");

    // BT Health & Dials signals
    let bt_telemetry = hk::sig_null();
    let bt_diagnose = hk::sig_null();
    let bt_dials = hk::sig_null();
    let compliance_open = hk::sig_bool(false);
    let draft_dials = RwSignal::new(BTreeMap::<String, u64>::new());
    let dials_busy = hk::sig_bool(false);

    // Add Transfer modal signals
    let magnet_in = hk::sig_str("");
    let cat_in = hk::sig_str("");
    let paused_in = hk::sig_bool(false);
    let torrent_b64 = RwSignal::new(Option::<String>::None);
    let torrent_filename = hk::sig_str("");
    let torrent_reading = hk::sig_bool(false);
    let drag_over = hk::sig_bool(false);

    // Initial load + manual refresh trigger
    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        fetch_transfers(app, transfers);
        fetch_bt_health(app, bt_telemetry, bt_diagnose);
        if app.transfer_dials_open.get_untracked() {
            load_bt_dials(app, bt_dials, draft_dials);
        }
        if let Some(h) = inspected_hash.get_untracked() {
            refresh_inspector(h, inspected_hash, inspect_data, inspect_diag);
        }
    });

    // Load dials when Dials Drawer opens (including via Cmd+K)
    Effect::new(move |_| {
        if app.transfer_dials_open.get() {
            load_bt_dials(app, bt_dials, draft_dials);
            fetch_bt_health(app, bt_telemetry, bt_diagnose);
        }
    });

    // Focus transfer requested by Command Palette (⌘K)
    Effect::new(move |_| {
        if let Some(hash) = app.focus_transfer_hash.get() {
            app.focus_transfer_hash.set(None);
            open_inspector(
                hash,
                inspected_hash,
                inspect_data,
                inspect_diag,
                inspect_tab,
            );
        }
    });

    // Close local inspector/popovers when global Escape fires
    let last_esc = RwSignal::new(app.escape_tick.get_untracked());
    Effect::new(move |_| {
        let cur = app.escape_tick.get();
        if cur != last_esc.get_untracked() {
            last_esc.set(cur);
            inspected_hash.set(None);
            compliance_open.set(false);
        }
    });

    // 150ms debounced search
    Effect::new(move |_| {
        let val = search_raw.get();
        let seq = search_seq.get_untracked().wrapping_add(1);
        search_seq.set(seq);
        let cb = Closure::once(move || {
            if search_seq.try_get_untracked() == Some(seq) {
                let _ = search_debounced.try_set(val);
                let _ = scroll_top.try_set(0.0);
                let _ = focused_idx.try_set(None);
            }
        });
        let _ = window().set_timeout_with_callback_and_timeout_and_arguments_0(
            cb.as_ref().unchecked_ref(),
            150,
        );
        cb.forget();
    });

    // Visibility-gated 2s live polling (cleaned up on unmount!)
    {
        let poll_tick = RwSignal::new(0u64);
        let poll_cb = Closure::<dyn FnMut()>::new(move || {
            if !document_is_visible() {
                return;
            }
            let Some(prev) = poll_tick.try_get_untracked() else {
                return;
            };
            let n = prev.wrapping_add(1);
            let _ = poll_tick.try_set(n);
            fetch_transfers(app, transfers);
            if n % 3 == 0 {
                fetch_bt_health(app, bt_telemetry, bt_diagnose);
                if app.transfer_dials_open.get_untracked() {
                    load_bt_dials(app, bt_dials, draft_dials);
                }
            }
            if let Some(Some(h)) = inspected_hash.try_get_untracked() {
                refresh_inspector(h, inspected_hash, inspect_data, inspect_diag);
            }
        });
        let poll_stored = StoredValue::new_local(poll_cb);
        let poll_id = poll_stored
            .with_value(|c| {
                window().set_interval_with_callback_and_timeout_and_arguments_0(
                    c.as_ref().unchecked_ref(),
                    2000,
                )
            })
            .ok();
        on_cleanup(move || {
            if let Some(id) = poll_id {
                window().clear_interval_with_handle(id);
            }
            poll_stored.dispose();
        });
    }

    // Filtered & sorted list memo
    let filtered_rows = Memo::new(move |_| -> Vec<TransferRow> {
        let q = search_debounced.get().trim().to_lowercase();
        let sf = state_filter.get();
        let bf = backend_filter.get();
        let tf = tracker_filter.get();
        let cf = category_filter.get();
        let col = sort_col.get();
        let asc = sort_asc.get();
        let mut out: Vec<TransferRow> = transfers
            .get()
            .into_iter()
            .filter(|t| {
                if !transfer_matches_state(t, &sf) {
                    return false;
                }
                if bf != "all" && !t.backend.to_lowercase().contains(&bf) {
                    return false;
                }
                if tf != "all" && t.tracker != tf {
                    return false;
                }
                if cf != "all" && t.category != cf {
                    return false;
                }
                if !q.is_empty() {
                    let hit = t.name.to_lowercase().contains(&q)
                        || t.hash.to_lowercase().contains(&q)
                        || t.tracker.to_lowercase().contains(&q)
                        || t.category.to_lowercase().contains(&q)
                        || t.client_state.to_lowercase().contains(&q)
                        || t.tags.iter().any(|tg| tg.to_lowercase().contains(&q));
                    if !hit {
                        return false;
                    }
                }
                true
            })
            .collect();

        out.sort_by(|a, b| {
            let ord = match col.as_str() {
                "activity" => {
                    let rank = |t: &TransferRow| -> (u8, std::cmp::Reverse<u64>) {
                        if t.dl > 0 || t.ul > 0 {
                            return (0, std::cmp::Reverse(t.dl.saturating_add(t.ul)));
                        }
                        let tier = match transfer_bucket(&t.state, &t.client_state) {
                            TransferBucket::Checking => 1,
                            TransferBucket::Queued => 2,
                            TransferBucket::StalledDl | TransferBucket::Error => 3,
                            TransferBucket::Downloading => 3,
                            TransferBucket::Seeding => 4,
                            TransferBucket::Paused => 5,
                        };
                        (tier, std::cmp::Reverse(0))
                    };
                    rank(a)
                        .cmp(&rank(b))
                        .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                }
                "state" => a
                    .state
                    .cmp(&b.state)
                    .then_with(|| a.client_state.cmp(&b.client_state)),
                "progress" => a.pct.total_cmp(&b.pct),
                "speed" => (a.dl + a.ul).cmp(&(b.dl + b.ul)),
                "size" => a.total_bytes.cmp(&b.total_bytes),
                "ratio" => a.ratio.total_cmp(&b.ratio),
                _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            };
            if asc {
                ord
            } else {
                ord.reverse()
            }
        });
        out
    });

    let row_by_hash = Memo::new(move |_| -> HashMap<String, TransferRow> {
        transfers
            .get()
            .into_iter()
            .map(|r| (r.hash.clone(), r))
            .collect()
    });

    let vwin = Memo::new(move |_| {
        let total = filtered_rows.with(|v| v.len());
        let row_h = if app.density.get() == "compact" {
            46.0
        } else {
            58.0
        };
        let vp_h = window()
            .inner_height()
            .ok()
            .and_then(|v| v.as_f64())
            .filter(|h| *h > 0.0)
            .unwrap_or(720.0);
        let table_vp = (vp_h - 290.0).max(420.0);
        calc_virtual_window(total, scroll_top.get(), table_vp, row_h, 6)
    });

    // Keyboard row navigation (j/k/Space/Enter), cleaned up on unmount
    {
        let on_key =
            Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new(move |ev: web_sys::KeyboardEvent| {
                if app.cmd_open.get_untracked()
                    || app.transfer_add_open.get_untracked()
                    || app.transfer_remove_target.get_untracked().is_some()
                    || app.danger_confirm.get_untracked().is_some()
                    || inspected_hash.get_untracked().is_some()
                {
                    return;
                }
                if let Some(target) = ev
                    .target()
                    .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
                {
                    let tag = target.tag_name().to_ascii_uppercase();
                    if matches!(tag.as_str(), "INPUT" | "TEXTAREA" | "SELECT" | "BUTTON") {
                        return;
                    }
                }
                let list = filtered_rows.get_untracked();
                if list.is_empty() {
                    return;
                }
                match ev.key().as_str() {
                    "j" | "ArrowDown" => {
                        ev.prevent_default();
                        let next = match focused_idx.get_untracked() {
                            Some(i) => (i + 1).min(list.len() - 1),
                            None => 0,
                        };
                        focused_idx.set(Some(next));
                    }
                    "k" | "ArrowUp" => {
                        ev.prevent_default();
                        let next = match focused_idx.get_untracked() {
                            Some(i) => i.saturating_sub(1),
                            None => 0,
                        };
                        focused_idx.set(Some(next));
                    }
                    " " => {
                        if let Some(idx) = focused_idx.get_untracked() {
                            if let Some(row) = list.get(idx) {
                                ev.prevent_default();
                                let h = row.hash.clone();
                                selected_hashes.update(|set| {
                                    if !set.remove(&h) {
                                        set.insert(h);
                                    }
                                });
                            }
                        }
                    }
                    "Enter" => {
                        if let Some(idx) = focused_idx.get_untracked() {
                            if let Some(row) = list.get(idx) {
                                ev.prevent_default();
                                open_inspector(
                                    row.hash.clone(),
                                    inspected_hash,
                                    inspect_data,
                                    inspect_diag,
                                    inspect_tab,
                                );
                            }
                        }
                    }
                    _ => {}
                }
            });
        let key_stored = StoredValue::new_local(on_key);
        if let Some(doc) = window().document() {
            let _ = key_stored.with_value(|c| {
                doc.add_event_listener_with_callback("keydown", c.as_ref().unchecked_ref())
            });
        }
        on_cleanup(move || {
            if let Some(doc) = window().document() {
                let _ = key_stored.with_value(|c| {
                    doc.remove_event_listener_with_callback("keydown", c.as_ref().unchecked_ref())
                });
            }
            key_stored.dispose();
        });
    }

    let toolbar = k::div(
        "toolbar",
        vec![
            k::div(
                "toolbar-group",
                vec![
                    sk::btn_icon(
                        "btn sm primary",
                        IconKind::Plus,
                        14,
                        "Add Transfer",
                        move || {
                            app.transfer_add_open.set(true);
                            if bt_telemetry.get_untracked().is_null() {
                                fetch_bt_health(app, bt_telemetry, bt_diagnose);
                            }
                        },
                    ),
                    k::show_if(
                        Box::new(move || app.is_module_running("bt-native")),
                        Box::new(move || {
                            pk::btn_ex(pk::BtnCfg {
                                cls: Box::new(move || {
                                    if app.transfer_dials_open.get() {
                                        "btn sm primary"
                                    } else {
                                        "btn sm"
                                    }
                                }),
                                disabled: Box::new(|| false),
                                title: "",
                                role: "",
                                stop_prop: false,
                                on_click: Box::new(move || {
                                    app.transfer_dials_open.update(|v| *v = !*v)
                                }),
                                kids: vec![
                                    sk::icon(IconKind::Sliders, 14),
                                    k::span("", "BT Dials & RL".to_string()),
                                ],
                            })
                        }),
                    ),
                    sk::btn_icon("btn sm", IconKind::Globe, 14, "Swarm Globe", move || {
                        app.navigate(Route::Globe)
                    }),
                ],
            ),
            k::div(
                "toolbar-group",
                vec![
                    sk::input_sig(
                        "search",
                        "input-sm",
                        "width:220px;",
                        "Filter name, hash, tracker, tag...",
                        search_raw,
                    ),
                    hk::select_ex(
                        "",
                        "input-sm",
                        "",
                        Box::new(move || state_filter.get()),
                        Box::new(move |v| {
                            state_filter.set(v);
                            scroll_top.set(0.0);
                        }),
                        Box::new(state_filter_options),
                    ),
                    hk::select_ex(
                        "",
                        "input-sm",
                        "",
                        Box::new(move || backend_filter.get()),
                        Box::new(move |v| {
                            backend_filter.set(v);
                            scroll_top.set(0.0);
                        }),
                        Box::new(move || {
                            let mut opts = vec![
                                ("all".to_string(), "All Backends".to_string()),
                                ("qbittorrent".to_string(), "qBittorrent".to_string()),
                            ];
                            for (m, val, lbl) in [
                                ("bt-native", "native", "Monarr BT"),
                                ("usenet", "usenet", "Usenet"),
                            ] {
                                if app.is_module_compiled(m) {
                                    opts.push((val.to_string(), lbl.to_string()));
                                }
                            }
                            opts
                        }),
                    ),
                    k::show_if(
                        Box::new(move || sort_col.get() != "activity"),
                        Box::new(move || {
                            k::btn_dis(
                                "btn xs",
                                "Sort: Activity",
                                Box::new(|| false),
                                "Reset sort to active speed / activity order",
                                Box::new(move || {
                                    sort_col.set("activity".to_string());
                                    sort_asc.set(true);
                                    scroll_top.set(0.0);
                                }),
                            )
                        }),
                    ),
                    pk::span_kids_title(
                        "badge mono",
                        "Filtered / total transfers".to_string(),
                        vec![k::dyn_v(Box::new(move || {
                            k::span(
                                "",
                                format!(
                                    "{}/{}",
                                    filtered_rows.with(|v| v.len()),
                                    transfers.with(|v| v.len())
                                ),
                            )
                        }))],
                    ),
                ],
            ),
        ],
    );

    let fleet_summary = k::dyn_v(Box::new(move || {
        let all = transfers.get();
        let mut c_active = 0usize;
        let mut c_dl = 0usize;
        let mut c_seed = 0usize;
        let mut c_stalled = 0usize;
        let mut c_paused = 0usize;
        let mut c_err = 0usize;
        let mut total_sz = 0u64;
        let mut total_dl = 0u64;
        let mut total_ul = 0u64;
        let mut trackers = BTreeSet::<String>::new();
        let mut cats = BTreeSet::<String>::new();
        for t in &all {
            total_sz = total_sz.saturating_add(t.total_bytes);
            total_dl = total_dl.saturating_add(t.dl);
            total_ul = total_ul.saturating_add(t.ul);
            if t.dl > 0 || t.ul > 0 {
                c_active += 1;
            }
            match transfer_bucket(&t.state, &t.client_state) {
                TransferBucket::Downloading => c_dl += 1,
                TransferBucket::StalledDl => {
                    c_dl += 1;
                    c_stalled += 1;
                }
                TransferBucket::Seeding => c_seed += 1,
                TransferBucket::Paused => c_paused += 1,
                TransferBucket::Error => c_err += 1,
                TransferBucket::Checking | TransferBucket::Queued => {}
            }
            if !t.tracker.is_empty() {
                trackers.insert(t.tracker.clone());
            }
            if !t.category.is_empty() {
                cats.insert(t.category.clone());
            }
        }
        let chip_btns: Vec<AnyView> = [
            ("all", "All", all.len()),
            ("active", "Active", c_active),
            ("downloading", "Downloading", c_dl),
            ("seeding", "Seeding", c_seed),
            ("stalled_dl", "Stalled DL", c_stalled),
            ("paused", "Paused", c_paused),
            ("error", "Error", c_err),
        ]
        .into_iter()
        .map(|(id, lbl, cnt)| {
            pk::btn_chip(
                Box::new(move || state_filter.get() == id),
                lbl,
                cnt,
                Box::new(move || {
                    state_filter.set(id.to_string());
                    scroll_top.set(0.0);
                }),
            )
        })
        .collect();
        let tracker_opts: Vec<(String, String)> =
            std::iter::once(("all".to_string(), "All Trackers".to_string()))
                .chain(trackers.into_iter().map(|t| (t.clone(), t)))
                .collect();
        let cat_opts: Vec<(String, String)> =
            std::iter::once(("all".to_string(), "All Categories".to_string()))
                .chain(cats.into_iter().map(|c| (c.clone(), c)))
                .collect();
        hk::div_role(
            "transfers-summary-bar",
            "",
            "region",
            "Fleet Summary and Filters",
            vec![
                k::div("chip-bar", chip_btns),
                k::div(
                    "toolbar-group",
                    vec![
                        pk::select_aria(
                            "input-sm",
                            "Filter by tracker",
                            Box::new(move || tracker_filter.get()),
                            Box::new(move |v| {
                                tracker_filter.set(v);
                                scroll_top.set(0.0);
                            }),
                            Box::new(move || tracker_opts.clone()),
                        ),
                        pk::select_aria(
                            "input-sm",
                            "Filter by category",
                            Box::new(move || category_filter.get()),
                            Box::new(move |v| {
                                category_filter.set(v);
                                scroll_top.set(0.0);
                            }),
                            Box::new(move || cat_opts.clone()),
                        ),
                        hk::span_ex(
                            "badge mono",
                            "",
                            "Fleet total size & live transfer speed".to_string(),
                            format!(
                                "{} · ↓ {} · ↑ {}",
                                fmt_bytes(total_sz),
                                fmt_speed(total_dl),
                                fmt_speed(total_ul)
                            ),
                        ),
                    ],
                ),
            ],
        )
    }));

    let batch_bar = k::show_if(
        Box::new(move || !selected_hashes.with(|s| s.is_empty())),
        Box::new(move || {
            hk::div_role(
                "batch-bar",
                "",
                "toolbar",
                "Batch Transfer Actions",
                vec![
                    k::dyn_v(Box::new(move || {
                        k::span(
                            "badge accent mono",
                            format!("{} selected", selected_hashes.with(|s| s.len())),
                        )
                    })),
                    k::div(
                        "flex wrap",
                        vec![
                            k::btn_dis(
                                "btn sm",
                                "Pause",
                                Box::new(move || batch_busy.get()),
                                "",
                                Box::new(move || {
                                    run_batch_control(
                                        app,
                                        selected_hashes,
                                        batch_busy,
                                        "pause",
                                        "Paused",
                                    )
                                }),
                            ),
                            k::btn_dis(
                                "btn sm primary",
                                "Resume",
                                Box::new(move || batch_busy.get()),
                                "",
                                Box::new(move || {
                                    run_batch_control(
                                        app,
                                        selected_hashes,
                                        batch_busy,
                                        "resume",
                                        "Resumed",
                                    )
                                }),
                            ),
                            k::btn_dis(
                                "btn sm",
                                "Recheck",
                                Box::new(move || batch_busy.get()),
                                "",
                                Box::new(move || {
                                    run_batch_control(
                                        app,
                                        selected_hashes,
                                        batch_busy,
                                        "recheck",
                                        "Recheck started",
                                    )
                                }),
                            ),
                            k::btn_dis(
                                "btn sm danger",
                                "Remove",
                                Box::new(move || batch_busy.get()),
                                "",
                                Box::new(move || {
                                    let hashes: Vec<String> =
                                        selected_hashes.get_untracked().into_iter().collect();
                                    let map = row_by_hash.get_untracked();
                                    let any_priv = hashes
                                        .iter()
                                        .any(|h| map.get(h).map(|r| r.is_private).unwrap_or(false));
                                    let label = if hashes.len() == 1 {
                                        map.get(&hashes[0])
                                            .map(|r| r.name.clone())
                                            .unwrap_or_else(|| hashes[0].clone())
                                    } else {
                                        format!("{} selected transfers", hashes.len())
                                    };
                                    let tracker = if hashes.len() == 1 {
                                        map.get(&hashes[0])
                                            .map(|r| r.tracker.clone())
                                            .unwrap_or_default()
                                    } else {
                                        "Multiple trackers".to_string()
                                    };
                                    app.transfer_remove_target.set(Some(TransferRemoveTarget {
                                        hashes,
                                        label,
                                        is_private: any_priv,
                                        tracker,
                                    }));
                                }),
                            ),
                            k::btn(
                                "btn sm ghost",
                                "Clear",
                                Box::new(move || selected_hashes.set(BTreeSet::new())),
                            ),
                        ],
                    ),
                ],
            )
        }),
    );

    let table_is_empty = Memo::new(move |_| filtered_rows.with(|v| v.is_empty()));
    let table_section = k::dyn_v(Box::new(move || {
        if table_is_empty.get() {
            sk::empty_state("No transfers match filters", "")
        } else {
            render_transfers_table(
                app,
                transfers,
                filtered_rows,
                row_by_hash,
                vwin,
                scroll_top,
                sort_col,
                sort_asc,
                selected_hashes,
                focused_idx,
                inspected_hash,
                inspect_data,
                inspect_diag,
                inspect_tab,
            )
        }
    }));

    let inspector_drawer = k::dyn_v(Box::new(move || {
        inspected_hash
            .get()
            .map(|hash| {
                transfer_inspector_drawer(
                    app,
                    hash,
                    inspected_hash,
                    inspect_data,
                    inspect_diag,
                    inspect_tab,
                )
            })
            .unwrap_or_else(sk::empty)
    }));

    k::div(
        "page-wrap",
        vec![
            render_bt_health_strip(app, bt_telemetry, bt_diagnose, bt_dials, compliance_open),
            toolbar,
            fleet_summary,
            batch_bar,
            render_dials_drawer(app, bt_dials, draft_dials, dials_busy),
            table_section,
            inspector_drawer,
            render_add_transfer_modal(
                app,
                bt_telemetry,
                magnet_in,
                cat_in,
                paused_in,
                torrent_b64,
                torrent_filename,
                torrent_reading,
                drag_over,
            ),
        ],
    )
}

// ── Transfer Inspector Drawer ────────────────────────────────────────────────

fn transfer_inspector_drawer(
    app: AppState,
    hash: String,
    inspected_hash: RwSignal<Option<String>>,
    inspect_data: RwSignal<Value>,
    inspect_diag: RwSignal<Value>,
    inspect_tab: RwSignal<String>,
) -> AnyView {
    let selected_files = RwSignal::new(BTreeSet::<usize>::new());
    let batch_prio = hk::sig_str("1");
    let file_policy_err = RwSignal::new(Option::<String>::None);
    let armed_ban_peer = RwSignal::new(Option::<String>::None);

    let form_inited = hk::sig_bool(false);
    let ratio_in = hk::sig_str("");
    let seed_mins_in = hk::sig_str("");
    let inactive_mins_in = hk::sig_str("");
    let dl_kib_in = hk::sig_str("");
    let ul_kib_in = hk::sig_str("");
    let auto_tmm_in = hk::sig_bool(false);
    let seq_in = hk::sig_bool(false);
    let fl_prio_in = hk::sig_bool(false);
    let super_seed_in = hk::sig_bool(false);
    let loc_in = hk::sig_str("");

    Effect::new(move |_| {
        let d = inspect_data.get();
        if !d.is_null() && !form_inited.get_untracked() {
            form_inited.set(true);
            ratio_in.set(
                d.get("ratio_limit")
                    .and_then(Value::as_f64)
                    .map(|v| format!("{v:.2}"))
                    .unwrap_or_default(),
            );
            seed_mins_in.set(
                d.get("seeding_time_limit_mins")
                    .and_then(Value::as_i64)
                    .map(|v| v.to_string())
                    .unwrap_or_default(),
            );
            inactive_mins_in.set(
                d.get("inactive_seeding_time_limit_mins")
                    .and_then(Value::as_i64)
                    .map(|v| v.to_string())
                    .unwrap_or_default(),
            );
            let dl = i_field(&d, &["download_limit_bps"]).max(0);
            let ul = i_field(&d, &["upload_limit_bps"]).max(0);
            dl_kib_in.set((dl / 1024).to_string());
            ul_kib_in.set((ul / 1024).to_string());
            auto_tmm_in.set(b_field(&d, &["auto_tmm"]));
            seq_in.set(b_field(&d, &["sequential_download"]));
            fl_prio_in.set(b_field(&d, &["first_last_piece_prio"]));
            super_seed_in.set(b_field(&d, &["super_seeding"]));
            let sp = d
                .get("info")
                .map(|inf| s_field(inf, &["save_path"]))
                .unwrap_or("");
            loc_in.set(sp.to_string());
        }
    });

    let ctrl_btn = |cls: &'static str,
                    lbl: &'static str,
                    act: &'static str,
                    ok: &'static str,
                    err: &'static str| {
        let h = hash.clone();
        k::btn(
            cls,
            lbl,
            Box::new(move || {
                spawn_transfer_control(
                    app,
                    h.clone(),
                    act,
                    ok.to_string(),
                    Some(err),
                    None,
                    None,
                    Some((inspected_hash, inspect_data, inspect_diag)),
                );
            }),
        )
    };

    let h_rm = hash.clone();
    let h_b = hash.clone();
    let h_g = hash.clone();
    let h_body = hash.clone();

    let action_row = k::div(
        "flex wrap",
        vec![
            ctrl_btn(
                "btn sm",
                "Pause",
                "pause",
                "Transfer paused",
                "Pause failed",
            ),
            ctrl_btn(
                "btn sm primary",
                "Resume",
                "resume",
                "Transfer resumed",
                "Resume failed",
            ),
            ctrl_btn(
                "btn sm",
                "Recheck",
                "recheck",
                "Recheck started",
                "Recheck failed",
            ),
            k::btn(
                "btn sm danger",
                "Remove",
                Box::new(move || {
                    let d = inspect_data.get_untracked();
                    let inf = d.get("info");
                    let name = inf
                        .map(|i| s_field(i, &["name"]).to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| h_rm.clone());
                    let is_priv = inf.map(|i| b_field(i, &["is_private"])).unwrap_or(false);
                    let tracker = inf
                        .map(|i| s_field(i, &["tracker_domain", "tracker_host"]).to_string())
                        .unwrap_or_default();
                    app.transfer_remove_target.set(Some(TransferRemoveTarget {
                        hashes: vec![h_rm.clone()],
                        label: name,
                        is_private: is_priv,
                        tracker,
                    }));
                }),
            ),
            k::btn(
                "btn sm danger",
                "Blocklist",
                Box::new(move || {
                    app.danger_confirm.set(Some(crate::state::DangerConfirmReq {
                        title: "Blocklist & Remove Transfer".to_string(),
                        subtitle: h_b.clone(),
                        blast_summary:
                            "Marks release blocklisted so it is never re-grabbed and removes transfer."
                                .to_string(),
                        confirm_label: "Blocklist Transfer".to_string(),
                        ack_label: Some(
                            "I understand this will blocklist the release and remove the transfer."
                                .to_string(),
                        ),
                        endpoint: format!("/api/v1/transfers/{}/blocklist", url_encode(&h_b)),
                        method: "POST".to_string(),
                        payload: json!({ "reason": "manual_blocklist" }),
                        on_done_msg: "Transfer blocklisted".to_string(),
                    }));
                }),
            ),
            k::btn(
                "btn sm",
                "Globe",
                Box::new(move || {
                    app.globe_hash_filter.set(Some(h_g.clone()));
                    inspected_hash.set(None);
                    app.navigate(Route::Globe);
                }),
            ),
        ],
    );

    let tab_bar = hk::div_role(
        "segmented",
        "",
        "tablist",
        "Transfer Inspector Sections",
        [
            ("general", "General & Diagnosis"),
            ("files", "Files & Priorities"),
            ("peers", "Peers"),
            ("trackers", "Trackers"),
            ("limits", "Limits & Relocate"),
        ]
        .into_iter()
        .map(|(id, lbl)| {
            pk::btn_tab(
                Box::new(move || {
                    if inspect_tab.get() == id {
                        "seg-btn active"
                    } else {
                        "seg-btn"
                    }
                }),
                lbl,
                Box::new(move || inspect_tab.set(id.to_string())),
            )
        })
        .collect(),
    );

    let tab_body = k::dyn_v(Box::new(move || {
        let d = inspect_data.get();
        if d.is_null() {
            return k::div_text("field-hint", "Loading transfer details...".to_string());
        }
        let inf = d.get("info").unwrap_or(&d);
        let is_private = b_field(inf, &["is_private"]);
        let tab = inspect_tab.get();
        let h_tab = h_body.clone();

        match tab.as_str() {
            "files" => {
                let files = arr_field(inf, &["files"]).to_vec();
                let total_sz: u64 = files
                    .iter()
                    .map(|f| i_field(f, &["size_bytes"]).max(0) as u64)
                    .sum();
                let skipped_sz: u64 = files
                    .iter()
                    .filter(|f| {
                        let p = f.get("priority");
                        p.and_then(Value::as_u64) == Some(0)
                            || p.and_then(Value::as_str) == Some("do_not_download")
                    })
                    .map(|f| i_field(f, &["size_bytes"]).max(0) as u64)
                    .sum();
                let active_pct = if total_sz > 0 {
                    ((total_sz.saturating_sub(skipped_sz)) as f64 / total_sz as f64) * 100.0
                } else {
                    100.0
                };
                let partial_warn = is_private && (10.0..100.0).contains(&active_pct);
                let h_batch = h_tab.clone();
                let file_indices: Vec<usize> = files
                    .iter()
                    .enumerate()
                    .map(|(i, f)| i_field(f, &["index"]).max(i as i64) as usize)
                    .collect();
                let all_ids_chk = file_indices.clone();

                let mut stack = Vec::new();
                if partial_warn {
                    stack.push(hk::div_role(
                        "banner warn",
                        "",
                        "alert",
                        "",
                        vec![k::span(
                            "",
                            format!(
                                "Private tracker partial-pack notice: {active_pct:.1}% selected. Some private trackers (e.g. BTN) prohibit partial season-pack downloads between 10% and <100%."
                            ),
                        )],
                    ));
                }
                stack.push(k::dyn_v(Box::new(move || {
                    file_policy_err
                        .get()
                        .map(|err| {
                            hk::div_role(
                                "banner danger",
                                "",
                                "alert",
                                "",
                                vec![
                                    k::span("", err),
                                    k::btn(
                                        "btn xs",
                                        "Dismiss",
                                        Box::new(move || file_policy_err.set(None)),
                                    ),
                                ],
                            )
                        })
                        .unwrap_or_else(sk::empty)
                })));
                stack.push(k::div(
                    "row",
                    vec![
                        k::span(
                            "field-label",
                            format!("{} file(s) · Total {}", files.len(), fmt_bytes(total_sz)),
                        ),
                        k::div(
                            "flex wrap",
                            vec![
                                hk::select_ex(
                                    "",
                                    "input-sm",
                                    "",
                                    Box::new(move || batch_prio.get()),
                                    Box::new(move |v| batch_prio.set(v)),
                                    Box::new(prio_options),
                                ),
                                k::btn_dis(
                                    "btn sm primary",
                                    "Apply to Selected",
                                    Box::new(move || selected_files.with(|s| s.is_empty())),
                                    "",
                                    Box::new(move || {
                                        let ids: Vec<usize> =
                                            selected_files.get_untracked().into_iter().collect();
                                        let prio: u8 =
                                            batch_prio.get_untracked().parse().unwrap_or(1);
                                        spawn_file_priority(
                                            app,
                                            h_batch.clone(),
                                            ids,
                                            prio,
                                            "Updated file priorities",
                                            Some(selected_files),
                                            file_policy_err,
                                            inspected_hash,
                                            inspect_data,
                                            inspect_diag,
                                        );
                                    }),
                                ),
                            ],
                        ),
                    ],
                ));
                let ths = vec![
                    pk::th_cell(
                        "width:32px;",
                        pk::checkbox(
                            "Select all files",
                            Box::new(move || {
                                !all_ids_chk.is_empty()
                                    && selected_files
                                        .with(|s| all_ids_chk.iter().all(|id| s.contains(id)))
                            }),
                            Box::new(move |chk| {
                                let all_ids = file_indices.clone();
                                selected_files.update(|s| {
                                    if chk {
                                        for id in all_ids {
                                            s.insert(id);
                                        }
                                    } else {
                                        s.clear();
                                    }
                                });
                            }),
                        ),
                    ),
                    pk::th_cell("", sk::text("File Path")),
                    pk::th_cell("", sk::text("Size")),
                    pk::th_cell("", sk::text("Progress")),
                    pk::th_cell("", sk::text("Priority")),
                ];
                let rows: Vec<AnyView> = files
                    .into_iter()
                    .enumerate()
                    .map(|(i, f)| {
                        let fidx = f
                            .get("index")
                            .and_then(Value::as_u64)
                            .map(|x| x as usize)
                            .unwrap_or(i);
                        let path = s_field(&f, &["path"]).to_string();
                        let sz = i_field(&f, &["size_bytes"]).max(0) as u64;
                        let raw_p = f_field(&f, &["progress"]);
                        let pct =
                            (raw_p * if raw_p <= 1.0 { 100.0 } else { 1.0 }).clamp(0.0, 100.0);
                        let prio_num = match f.get("priority") {
                            Some(Value::Number(n)) => n.as_u64().unwrap_or(1),
                            Some(Value::String(s)) => match s.as_str() {
                                "do_not_download" | "skip" | "0" => 0,
                                "high" | "6" => 6,
                                "maximal" | "7" => 7,
                                _ => 1,
                            },
                            _ => 1,
                        };
                        let h_one = h_tab.clone();
                        sk::tr_cells(vec![
                            sk::td_v(
                                "",
                                pk::checkbox(
                                    "",
                                    Box::new(move || selected_files.with(|s| s.contains(&fidx))),
                                    Box::new(move |chk| {
                                        selected_files.update(|s| {
                                            if chk {
                                                s.insert(fidx);
                                            } else {
                                                s.remove(&fidx);
                                            }
                                        });
                                    }),
                                ),
                            ),
                            hk::td_t_ex(
                                "sensitive-text",
                                "word-break:break-all;",
                                String::new(),
                                path,
                            ),
                            sk::td_t("mono nowrap", fmt_bytes(sz)),
                            sk::td_t("mono nowrap", format!("{pct:.1}%")),
                            sk::td_v(
                                "",
                                pk::select_aria(
                                    "input-sm",
                                    "",
                                    Box::new(move || prio_num.to_string()),
                                    Box::new(move |val| {
                                        let p: u8 = val.parse().unwrap_or(1);
                                        spawn_file_priority(
                                            app,
                                            h_one.clone(),
                                            vec![fidx],
                                            p,
                                            "Priority updated",
                                            None,
                                            file_policy_err,
                                            inspected_hash,
                                            inspect_data,
                                            inspect_diag,
                                        );
                                    }),
                                    Box::new(prio_options),
                                ),
                            ),
                        ])
                    })
                    .collect();
                stack.push(pk::table_custom_cls(ths, "fill-scroll", "", rows));
                k::div("stack fill-pane", stack)
            }
            "peers" => {
                let peers = arr_field(&d, &["peers"]).to_vec();
                if peers.is_empty() {
                    return sk::empty_state("No connected peers", "");
                }
                let count_lbl = format!("{} connected peer(s)", peers.len());
                let rows: Vec<AnyView> = peers
                    .into_iter()
                    .map(|p| {
                        let ip = s_field(&p, &["ip"]).to_string();
                        let port = i_field(&p, &["port"]);
                        let addr = if port > 0 {
                            format!("{ip}:{port}")
                        } else {
                            ip
                        };
                        let client = s_field(&p, &["client"]).to_string();
                        let flags = s_field(&p, &["flags"]).to_string();
                        let conn = s_field(&p, &["connection"]).to_string();
                        let is_utp = conn.to_ascii_lowercase().contains("utp");
                        let is_mse = flags.contains('E')
                            || flags.contains('e')
                            || conn.to_ascii_lowercase().contains("mse")
                            || conn.to_ascii_lowercase().contains("enc");
                        let dl = i_field(&p, &["download_rate_bps"]).max(0) as u64;
                        let ul = i_field(&p, &["upload_rate_bps"]).max(0) as u64;
                        let rtt = p
                            .get("rtt_ms")
                            .and_then(Value::as_u64)
                            .map(|r| format!("{r} ms"))
                            .unwrap_or_else(|| "—".to_string());
                        let mut flag_kids = Vec::new();
                        if is_utp {
                            flag_kids.push(k::span("badge accent", "uTP".to_string()));
                        }
                        if is_mse {
                            flag_kids.push(k::span("badge violet", "MSE".to_string()));
                        }
                        if !flags.is_empty() {
                            flag_kids.push(k::span("badge mono", flags));
                        }
                        let addr_cmp = addr.clone();
                        let addr_act = addr.clone();
                        let h_peer = h_tab.clone();
                        sk::tr_cells(vec![
                            sk::td_t("mono sensitive-text nowrap", addr),
                            sk::td_t("sensitive-text", client),
                            sk::td_v("", sk::el_s("flex wrap", "gap:4px;", flag_kids)),
                            sk::td_v(
                                "mono nowrap",
                                k::div(
                                    "",
                                    vec![
                                        k::div_text("", format!("↓ {}", fmt_speed(dl))),
                                        k::div_text("field-hint", format!("↑ {}", fmt_speed(ul))),
                                    ],
                                ),
                            ),
                            sk::td_t("mono nowrap", rtt),
                            sk::td_v(
                                "",
                                pk::btn_ex(pk::BtnCfg {
                                    cls: Box::new(|| "btn xs danger"),
                                    disabled: Box::new(|| false),
                                    title: "",
                                    role: "",
                                    stop_prop: false,
                                    on_click: Box::new(move || {
                                        let target = addr_act.clone();
                                        if armed_ban_peer.get_untracked().as_deref()
                                            == Some(target.as_str())
                                        {
                                            armed_ban_peer.set(None);
                                            spawn_inspect_req(
                                                app,
                                                false,
                                                "/api/v1/transfers/ban-peers".to_string(),
                                                json!({ "peers": [target] }),
                                                "Peer banned",
                                                "Ban failed",
                                                false,
                                                h_peer.clone(),
                                                inspected_hash,
                                                inspect_data,
                                                inspect_diag,
                                            );
                                        } else {
                                            armed_ban_peer.set(Some(target.clone()));
                                            let cb = Closure::once(move || {
                                                if armed_ban_peer
                                                    .try_get_untracked()
                                                    .and_then(|o| o)
                                                    .as_deref()
                                                    == Some(target.as_str())
                                                {
                                                    let _ = armed_ban_peer.try_set(None);
                                                }
                                            });
                                            let _ = window()
                                                .set_timeout_with_callback_and_timeout_and_arguments_0(
                                                    cb.as_ref().unchecked_ref(),
                                                    4000,
                                                );
                                            cb.forget();
                                        }
                                    }),
                                    kids: vec![k::dyn_v(Box::new(move || {
                                        sk::text(
                                            if armed_ban_peer.get().as_deref()
                                                == Some(addr_cmp.as_str())
                                            {
                                                "Confirm Ban"
                                            } else {
                                                "Ban"
                                            },
                                        )
                                    }))],
                                }),
                            ),
                        ])
                    })
                    .collect();
                k::div(
                    "stack fill-pane",
                    vec![
                        k::div_text("field-label", count_lbl),
                        pk::table_raw_cls(
                            &["Peer", "Client", "Proto / Flags", "↓ / ↑", "RTT", "Action"],
                            "fill-scroll",
                            "",
                            rows,
                        ),
                    ],
                )
            }
            "trackers" => {
                let trackers = arr_field(&d, &["trackers"]).to_vec();
                let h_re = h_tab;
                let mut left = vec![k::span(
                    "field-label",
                    format!("{} tracker(s)", trackers.len()),
                )];
                if is_private {
                    left.push(hk::badge_icon(
                        "violet",
                        "BEP-27 Private Lock".to_string(),
                        IconKind::Shield,
                    ));
                }
                let mut stack = vec![k::div(
                    "row",
                    vec![
                        k::div("flex wrap", left),
                        k::btn(
                            "btn sm primary",
                            "Reannounce",
                            Box::new(move || {
                                let h = h_re.clone();
                                spawn_local(async move {
                                    let body = format!("hashes={}", url_encode(&h));
                                    match api_post_urlencoded(
                                        "/qbit/api/v2/torrents/reannounce",
                                        &body,
                                    )
                                    .await
                                    {
                                        Ok(_) => {
                                            app.toast("ok", "Tracker reannounce triggered");
                                            refresh_inspector(
                                                h,
                                                inspected_hash,
                                                inspect_data,
                                                inspect_diag,
                                            );
                                        }
                                        Err(e) => {
                                            app.toast("danger", format!("Reannounce failed: {e}"))
                                        }
                                    }
                                });
                            }),
                        ),
                    ],
                )];
                if is_private {
                    stack.push(k::div_text(
                        "field-hint",
                        "BEP-27 lock active: DHT, PEX, LPD, and unauthorized tracker injection are disabled for this private torrent.".to_string(),
                    ));
                }
                let rows: Vec<AnyView> = trackers
                    .into_iter()
                    .map(|tr| {
                        let tier = tr
                            .get("tier")
                            .and_then(Value::as_i64)
                            .map(|x| x.to_string())
                            .unwrap_or_else(|| "—".to_string());
                        let url = s_field(&tr, &["url"]).to_string();
                        let status = s_field(&tr, &["status"]).to_string();
                        let msg = s_field(&tr, &["msg"]).to_string();
                        let s = tr.get("num_seeds").and_then(Value::as_i64).unwrap_or(0);
                        let l = tr.get("num_leeches").and_then(Value::as_i64).unwrap_or(0);
                        let p = tr.get("num_peers").and_then(Value::as_i64).unwrap_or(0);
                        let tone = match status.to_ascii_lowercase().as_str() {
                            st if st.contains("work") || st.contains("ok") => "ok",
                            st if st.contains("err") || st.contains("fail") => "danger",
                            _ => "info",
                        };
                        sk::tr_cells(vec![
                            sk::td_t("mono", tier),
                            hk::td_t_ex(
                                "sensitive-text",
                                "word-break:break-all;",
                                String::new(),
                                url,
                            ),
                            sk::td_v("", sk::status_badge(tone, status)),
                            sk::td_t("mono nowrap", format!("{s} / {l} / {p}")),
                            sk::td_t("sensitive-text field-hint", msg),
                        ])
                    })
                    .collect();
                stack.push(pk::table_raw_cls(
                    &["Tier", "Tracker URL", "Status", "S / L / P", "Message"],
                    "fill-scroll",
                    "",
                    rows,
                ));
                k::div("stack fill-pane", stack)
            }
            "limits" => {
                let h_tune = h_tab.clone();
                let h_loc = h_tab;
                let mut swarm_head =
                    vec![k::span("field-label", "Swarm Piece Policies".to_string())];
                if is_private {
                    swarm_head.push(k::span(
                        "badge warn",
                        "Disabled on Private Trackers".to_string(),
                    ));
                }
                let mut swarm_kids = vec![k::div("row", swarm_head)];
                if is_private {
                    swarm_kids.push(k::div_text(
                        "field-hint",
                        "Sequential download, first/last piece priority, and super-seeding are disabled on private torrents to protect rarest-first swarm health and tracker rules.".to_string(),
                    ));
                }
                for (lbl, sig) in [
                    ("Sequential download", seq_in),
                    ("First & last piece priority", fl_prio_in),
                    ("Super-seeding", super_seed_in),
                ] {
                    swarm_kids.push(hk::check_ex(
                        lbl,
                        Box::new(move || sig.get()),
                        Box::new(move || is_private),
                        Box::new(move |v| sig.set(v)),
                    ));
                }

                k::div(
                    "stack",
                    vec![
                        k::div(
                            "subbox stack",
                            vec![
                                k::div_text(
                                    "field-label",
                                    "Per-Torrent Rate & Share Limits".to_string(),
                                ),
                                k::div(
                                    "two-col",
                                    vec![
                                        hk::num_field(
                                            "Ratio Limit",
                                            "",
                                            "0.1",
                                            "Default",
                                            ratio_in,
                                        ),
                                        hk::num_field(
                                            "Seeding Time Limit (mins)",
                                            "",
                                            "",
                                            "Default",
                                            seed_mins_in,
                                        ),
                                        hk::num_field(
                                            "Inactive Seed Limit (mins)",
                                            "",
                                            "",
                                            "Default",
                                            inactive_mins_in,
                                        ),
                                        hk::num_field(
                                            "Download Cap (KiB/s, 0 = Unlimited)",
                                            "0",
                                            "",
                                            "",
                                            dl_kib_in,
                                        ),
                                        hk::num_field(
                                            "Upload Cap (KiB/s, 0 = Unlimited)",
                                            "0",
                                            "",
                                            "",
                                            ul_kib_in,
                                        ),
                                    ],
                                ),
                                k::check("Auto Torrent Management (auto_tmm)", auto_tmm_in),
                                sk::el_s("subbox stack", "gap:6px;", swarm_kids),
                                k::btn(
                                    "btn sm primary",
                                    "Save Tuning",
                                    Box::new(move || {
                                        let mut patch = serde_json::Map::new();
                                        if let Ok(r) =
                                            ratio_in.get_untracked().trim().parse::<f64>()
                                        {
                                            patch.insert("ratio_limit".into(), json!(r));
                                        }
                                        if let Ok(m) =
                                            seed_mins_in.get_untracked().trim().parse::<i64>()
                                        {
                                            patch
                                                .insert("seeding_time_limit_mins".into(), json!(m));
                                        }
                                        if let Ok(im) =
                                            inactive_mins_in.get_untracked().trim().parse::<i64>()
                                        {
                                            patch.insert(
                                                "inactive_seeding_time_limit_mins".into(),
                                                json!(im),
                                            );
                                        }
                                        if let Ok(dl) =
                                            dl_kib_in.get_untracked().trim().parse::<i64>()
                                        {
                                            patch.insert(
                                                "download_limit_bps".into(),
                                                json!(dl.max(0) * 1024),
                                            );
                                        }
                                        if let Ok(ul) =
                                            ul_kib_in.get_untracked().trim().parse::<i64>()
                                        {
                                            patch.insert(
                                                "upload_limit_bps".into(),
                                                json!(ul.max(0) * 1024),
                                            );
                                        }
                                        patch.insert(
                                            "auto_tmm".into(),
                                            json!(auto_tmm_in.get_untracked()),
                                        );
                                        if !is_private {
                                            patch.insert(
                                                "sequential_download".into(),
                                                json!(seq_in.get_untracked()),
                                            );
                                            patch.insert(
                                                "first_last_piece_prio".into(),
                                                json!(fl_prio_in.get_untracked()),
                                            );
                                            patch.insert(
                                                "super_seeding".into(),
                                                json!(super_seed_in.get_untracked()),
                                            );
                                        }
                                        spawn_inspect_req(
                                            app,
                                            true,
                                            format!(
                                                "/api/v1/transfers/{}/tune",
                                                url_encode(&h_tune)
                                            ),
                                            Value::Object(patch),
                                            "Transfer tuning updated",
                                            "Tune failed",
                                            false,
                                            h_tune.clone(),
                                            inspected_hash,
                                            inspect_data,
                                            inspect_diag,
                                        );
                                    }),
                                ),
                            ],
                        ),
                        k::div(
                            "subbox stack",
                            vec![
                                k::div_text(
                                    "field-label",
                                    "Relocate Save Path (Hardlink-Safe)".to_string(),
                                ),
                                k::div(
                                    "flex",
                                    vec![
                                        sk::input_sig(
                                            "text",
                                            "sensitive-text",
                                            "flex:1;",
                                            "",
                                            loc_in,
                                        ),
                                        k::btn(
                                            "btn sm primary",
                                            "Relocate",
                                            Box::new(move || {
                                                let path =
                                                    loc_in.get_untracked().trim().to_string();
                                                if path.is_empty() {
                                                    app.toast(
                                                        "warn",
                                                        "Enter a target directory path",
                                                    );
                                                    return;
                                                }
                                                spawn_inspect_req(
                                                    app,
                                                    false,
                                                    format!(
                                                        "/api/v1/transfers/{}/location",
                                                        url_encode(&h_loc)
                                                    ),
                                                    json!({ "location": path }),
                                                    "Transfer relocated",
                                                    "Relocate failed",
                                                    true,
                                                    h_loc.clone(),
                                                    inspected_hash,
                                                    inspect_data,
                                                    inspect_diag,
                                                );
                                            }),
                                        ),
                                    ],
                                ),
                            ],
                        ),
                    ],
                )
            }
            _ => {
                // Tab 1: General & Diagnosis
                let diag = inspect_diag.get();
                let cause = s_field(&diag, &["cause", "stall_cause"]).to_string();
                let dsum = s_field(&diag, &["summary"]).to_string();
                let dact = s_field(&diag, &["suggested_action", "recommended_action"]).to_string();
                let (diag_tone, banner_cls) = match cause.as_str() {
                    "healthy" => ("ok", "banner ok"),
                    "paused" | "queued" | "" => ("info", "banner info"),
                    "disk_full_auto_paused" | "vpn_kill_switch_blocked" | "tracker_rejected" => {
                        ("danger", "banner danger")
                    }
                    _ => ("warn", "banner warn"),
                };
                let st = s_field(inf, &["state"]).to_string();
                let cs = s_field(inf, &["client_state"]).to_string();
                let (st_tone, st_icon, st_lbl) = transfer_status_visual(&st, &cs);
                let save_path = s_field(inf, &["save_path"]).to_string();
                let content_path = s_field(&d, &["content_path"]).to_string();
                let tracker_dom = s_field(inf, &["tracker_domain", "tracker_host"]).to_string();
                let tracker_st = s_field(inf, &["tracker_status"]).to_string();
                let backend = s_field(inf, &["backend"]).to_string();
                let v2_hash = s_field(&d, &["info_hash_v2"]).to_string();
                let total = i_field(inf, &["total_bytes"]).max(0) as u64;
                let dl_b = i_field(inf, &["downloaded_bytes"]).max(0) as u64;
                let ul_b = i_field(inf, &["uploaded_bytes"]).max(0) as u64;
                let ratio = f_field(inf, &["ratio"]);
                let seed_s = i_field(inf, &["seed_time_secs", "seeding_time_secs"]);
                let files_cnt = arr_field(inf, &["files"]).len();
                let peers_cnt = arr_field(&d, &["peers"]).len();

                let mut stack = Vec::new();
                if !cause.is_empty() {
                    let mut bkids = vec![k::div(
                        "flex wrap",
                        vec![
                            sk::status_badge(
                                diag_tone,
                                format!("Diagnosis: {}", cause.replace('_', " ")),
                            ),
                            hk::span_ex("sensitive-text", "font-weight:600;", String::new(), dsum),
                        ],
                    )];
                    if !dact.is_empty() {
                        bkids.push(k::div_text("field-hint sensitive-text", dact));
                    }
                    stack.push(hk::div_role(
                        banner_cls,
                        "",
                        "status",
                        "",
                        vec![sk::el_s("stack", "gap:4px;", bkids)],
                    ));
                }
                let kv_items = vec![
                    k::div(
                        "kv-item",
                        vec![
                            k::div_text("kv-key", "State".to_string()),
                            hk::badge_icon(st_tone, st_lbl, st_icon),
                        ],
                    ),
                    k::div(
                        "kv-item",
                        vec![
                            k::div_text("kv-key", "Backend / Privacy".to_string()),
                            k::div_text(
                                "kv-val",
                                format!(
                                    "{backend} · {}",
                                    if is_private {
                                        "Private (BEP-27)"
                                    } else {
                                        "Public"
                                    }
                                ),
                            ),
                        ],
                    ),
                    k::div(
                        "kv-item",
                        vec![
                            k::div_text("kv-key", "Size / Down / Up".to_string()),
                            k::div_text(
                                "kv-val mono",
                                format!(
                                    "{} · ↓{} · ↑{}",
                                    fmt_bytes(total),
                                    fmt_bytes(dl_b),
                                    fmt_bytes(ul_b)
                                ),
                            ),
                        ],
                    ),
                    k::div(
                        "kv-item",
                        vec![
                            k::div_text("kv-key", "Ratio / Seed Time".to_string()),
                            k::div_text(
                                "kv-val mono",
                                format!("{ratio:.2} · {}", fmt_duration(seed_s)),
                            ),
                        ],
                    ),
                    k::div(
                        "kv-item",
                        vec![
                            k::div_text("kv-key", "Tracker".to_string()),
                            k::div_text(
                                "kv-val sensitive-text",
                                if tracker_dom.is_empty() {
                                    "—".to_string()
                                } else {
                                    tracker_dom
                                },
                            ),
                        ],
                    ),
                    k::div(
                        "kv-item",
                        vec![
                            k::div_text("kv-key", "Files / Peers".to_string()),
                            k::div_text(
                                "kv-val mono",
                                format!("{files_cnt} files · {peers_cnt} peers"),
                            ),
                        ],
                    ),
                ];
                stack.push(k::div("kv-grid", kv_items));
                let mut paths = vec![pk::kv_line(
                    "Save Path: ",
                    "mono sensitive-text",
                    "word-break:break-all;",
                    save_path,
                )];
                if !content_path.is_empty() {
                    paths.push(pk::kv_line(
                        "Content Path: ",
                        "mono sensitive-text",
                        "word-break:break-all;",
                        content_path,
                    ));
                }
                if !v2_hash.is_empty() {
                    paths.push(pk::kv_line(
                        "InfoHash v2: ",
                        "mono sensitive-text",
                        "word-break:break-all;",
                        v2_hash,
                    ));
                }
                if !tracker_st.is_empty() {
                    paths.push(pk::kv_line(
                        "Tracker Status: ",
                        "sensitive-text",
                        "",
                        tracker_st,
                    ));
                }
                stack.push(sk::el_s("subbox stack", "gap:6px;", paths));
                k::div("stack", stack)
            }
        }
    }));

    pk::drawer(
        "Transfer Inspector",
        Box::new(move || inspected_hash.set(None)),
        vec![
            pk::h3_cls(
                "sensitive-text trunc",
                Box::new(move || {
                    let n = inspect_data
                        .get()
                        .get("info")
                        .map(|i| s_field(i, &["name"]).to_string())
                        .unwrap_or_default();
                    if n.is_empty() {
                        "Transfer Inspector".to_string()
                    } else {
                        n
                    }
                }),
            ),
            k::div_text("mono field-hint sensitive-text", hash),
        ],
        k::btn(
            "btn sm",
            "Close",
            Box::new(move || inspected_hash.set(None)),
        ),
        vec![action_row, tab_bar, tab_body],
    )
}

// ── Wanted & Subtitles Workspace ─────────────────────────────────────────────

fn is_youtube_wanted(v: &Value) -> bool {
    if b_field(v, &["is_youtube"]) {
        return true;
    }
    let kind = s_field(v, &["kind", "media_kind"]);
    if kind.eq_ignore_ascii_case("channel_feed") || kind.eq_ignore_ascii_case("youtube") {
        return true;
    }
    if s_field(v, &["network"]).eq_ignore_ascii_case("youtube") {
        return true;
    }
    if let Some(meta) = v.get("metadata_json") {
        if b_field(meta, &["is_youtube"])
            || s_field(meta, &["network"]).eq_ignore_ascii_case("youtube")
        {
            return true;
        }
    }
    let rp = s_field(v, &["root_path", "path"]).to_ascii_lowercase();
    rp.contains("/youtube/")
        || rp.contains("\\youtube\\")
        || rp.ends_with("/youtube")
        || rp.ends_with("\\youtube")
}

fn wanted_yt_query(r: &Value) -> String {
    let series = s_field(r, &["series_title"]);
    let title = s_field(r, &["title"]);
    let s = i_field(r, &["season"]);
    let e = i_field(r, &["episode"]);
    if !series.is_empty() && !title.is_empty() && !series.eq_ignore_ascii_case(title) {
        format!("{series} {title}")
    } else if !series.is_empty() && (s > 0 || e > 0) {
        format!("{series} S{s:02}E{e:02}")
    } else if !series.is_empty() {
        series.to_string()
    } else {
        title.to_string()
    }
}

fn parse_ep_code_str(r: &Value) -> String {
    let direct = s_field(r, &["episode_code"]).trim();
    if !direct.is_empty() {
        return direct.to_string();
    }
    let s = i_field(r, &["season"]);
    let e = i_field(r, &["episode"]);
    if s > 0 || e > 0 {
        return format!("S{s:02}E{e:02}");
    }
    let path = s_field(r, &["file_name", "path"]);
    let fname = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let b = fname.as_bytes();
    for i in 0..b.len() {
        if matches!(b[i], b'S' | b's') && i + 4 <= b.len() {
            let mut j = i + 1;
            let mut sn = 0i32;
            let mut sd = 0;
            while j < b.len() && b[j].is_ascii_digit() && sd < 3 {
                sn = sn * 10 + i32::from(b[j] - b'0');
                sd += 1;
                j += 1;
            }
            if sd > 0 && j < b.len() && matches!(b[j], b'E' | b'e') {
                j += 1;
                let mut en = 0i32;
                let mut ed = 0;
                while j < b.len() && b[j].is_ascii_digit() && ed < 4 {
                    en = en * 10 + i32::from(b[j] - b'0');
                    ed += 1;
                    j += 1;
                }
                if ed > 0 {
                    return format!("S{sn:02}E{en:02}");
                }
            }
        }
    }
    String::new()
}

fn format_missing_slot_label(ms: &Value) -> String {
    let ml = s_field(ms, &["lang"]);
    let prefix = if b_field(ms, &["is_upgrade"]) {
        "Upgrade"
    } else {
        "Missing"
    };
    let forced = b_field(ms, &["forced"]);
    let hi_s = s_field(ms, &["hi"]);
    let hi = b_field(ms, &["hearing_impaired"]) || hi_s.eq_ignore_ascii_case("only");
    let mut out = format!("{prefix}:{ml}");
    if forced {
        out.push_str(" (Forced)");
    }
    if hi {
        out.push_str(" (HI)");
    } else if hi_s.eq_ignore_ascii_case("prefer") {
        out.push_str(" (HI pref)");
    }
    out
}

fn dedupe_slot_labels(slots: &[Value]) -> Vec<String> {
    let mut out: Vec<(bool, String)> = Vec::new();
    let mut seen: HashMap<(String, bool, String), usize> = HashMap::new();
    for ms in slots {
        let lang = s_field(ms, &["lang"]).trim().to_ascii_lowercase();
        let forced = b_field(ms, &["forced"]);
        let hi_key = if b_field(ms, &["hearing_impaired"]) {
            "only".to_string()
        } else {
            s_field(ms, &["hi"]).trim().to_ascii_lowercase()
        };
        let is_up = b_field(ms, &["is_upgrade"]);
        let lbl = format_missing_slot_label(ms);
        let key = (lang, forced, hi_key);
        if let Some(&idx) = seen.get(&key) {
            if out[idx].0 && !is_up {
                out[idx] = (is_up, lbl);
            }
        } else {
            seen.insert(key, out.len());
            out.push((is_up, lbl));
        }
    }
    out.into_iter().map(|(_, s)| s).collect()
}

fn run_yt_search(
    app: AppState,
    cid: String,
    nid: Option<String>,
    q: String,
    yt_loading: RwSignal<bool>,
    yt_err: RwSignal<Option<String>>,
    yt_results: RwSignal<Vec<Value>>,
) {
    let trimmed = q.trim().to_string();
    if trimmed.is_empty() {
        yt_err.set(Some("Enter a YouTube search query".to_string()));
        return;
    }
    yt_loading.set(true);
    yt_err.set(None);
    yt_results.set(Vec::new());
    spawn_local(async move {
        let res = api_post(
            "/api/v1/youtube/search-wanted",
            json!({
                "query": trimmed,
                "catalog_item_id": cid,
                "node_id": nid,
                "limit": 8,
            }),
        )
        .await;
        let _ = yt_loading.try_set(false);
        match res {
            Ok(v) => {
                let list = arr_field(&v, &["candidates", "items", "results"]).to_vec();
                let _ = yt_results.try_set(list);
            }
            Err(e) => {
                let _ = yt_err.try_set(Some(e.to_string()));
                app.toast("danger", format!("YouTube search failed: {e}"));
            }
        }
    });
}

fn wanted_workspace(app: AppState) -> AnyView {
    let sub = hk::sig_str("missing");
    let missing_kind = hk::sig_str("all");
    let rows = hk::sig_vals();
    let scan_busy = hk::sig_bool(false);
    let scan_report = RwSignal::new(Option::<(bool, Value)>::None);

    let yt_target = RwSignal::new(Option::<(String, Option<String>, String)>::None);
    let yt_query = hk::sig_str("");
    let yt_loading = hk::sig_bool(false);
    let yt_grabbing_url = RwSignal::new(Option::<String>::None);
    let yt_results = hk::sig_vals();
    let yt_err = RwSignal::new(Option::<String>::None);

    let last_esc = RwSignal::new(app.escape_tick.get_untracked());
    Effect::new(move |_| {
        let cur = app.escape_tick.get();
        if cur != last_esc.get_untracked() {
            last_esc.set(cur);
            yt_target.set(None);
        }
    });

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let cur = sub.get();
        if cur == "subtitles" {
            return;
        }
        spawn_local(async move {
            let ep = match cur.as_str() {
                "cutoff" => "/api/v1/wanted/cutoff",
                "unreleased" => "/api/v1/wanted/unreleased",
                "queue" => "/api/v1/activity/queue",
                _ => "/api/v1/wanted/missing",
            };
            if let Ok(v) = api_get(ep).await {
                let list = if let Some(a) = v.as_array() {
                    a.clone()
                } else {
                    arr_field(&v, &["items", "records", "queue"]).to_vec()
                };
                let _ = rows.try_set(list);
            }
        });
    });

    let run_sub_scan = move |dry_run: bool| {
        scan_busy.set(true);
        spawn_local(async move {
            let res = api_post("/api/v1/subtitles/scan", json!({ "dry_run": dry_run })).await;
            let _ = scan_busy.try_set(false);
            match res {
                Ok(v) => {
                    let sc = i_field(&v, &["scanned_files"]);
                    let ms = i_field(&v, &["missing_count"]);
                    let qd = i_field(&v, &["queued_count"]);
                    let _ = scan_report.try_set(Some((dry_run, v)));
                    let msg = if dry_run {
                        format!("Dry-run: {sc} scanned · {ms} missing")
                    } else {
                        format!("Queued {qd} subtitle fetch job(s) ({ms} missing)")
                    };
                    app.toast("ok", msg);
                    app.trigger_refresh();
                }
                Err(e) => app.toast("danger", e.to_string()),
            }
        });
    };

    let seg_btns: Vec<AnyView> = [
        ("missing", "Missing"),
        ("cutoff", "Cutoff Unmet"),
        ("unreleased", "Unreleased"),
        ("subtitles", "Subtitles"),
        ("queue", "Queue"),
    ]
    .into_iter()
    .map(|(s, lbl)| {
        let is_sub = s == "subtitles";
        k::show_if(
            Box::new(move || !is_sub || app.is_module_compiled("media-subtitles")),
            Box::new(move || hk::seg_btn(sub, s, lbl)),
        )
    })
    .collect();

    let toolbar = k::div(
        "toolbar",
        vec![
            k::div("segmented", seg_btns),
            k::show_if(
                Box::new(move || app.is_module_compiled("media-subtitles")),
                Box::new(move || {
                    k::div(
                        "toolbar-group",
                        vec![
                            hk::btn_busy_dis(
                                "btn sm primary",
                                "Scan & Download Missing",
                                "Scanning...",
                                Box::new(move || scan_busy.get()),
                                Box::new(move || {
                                    scan_busy.get() || !app.is_module_running("media-subtitles")
                                }),
                                Box::new(move || run_sub_scan(false)),
                            ),
                            k::btn_dis(
                                "btn sm",
                                "Dry-Run Scan",
                                Box::new(move || {
                                    scan_busy.get() || !app.is_module_running("media-subtitles")
                                }),
                                "",
                                Box::new(move || run_sub_scan(true)),
                            ),
                        ],
                    )
                }),
            ),
        ],
    );

    let report_banner = k::dyn_v(Box::new(move || {
        scan_report
            .get()
            .map(|(dry, v)| {
                let sc = i_field(&v, &["scanned_files"]);
                let ms = i_field(&v, &["missing_count"]);
                let qd = i_field(&v, &["queued_count"]);
                let dur = i_field(&v, &["duration_ms"]);
                let mode_tag = if dry { " (dry-run)" } else { "" };
                hk::div_role(
                    "banner info",
                    "",
                    "status",
                    "",
                    vec![
                        k::span(
                            "",
                            format!(
                                "Scanned {sc} files · {ms} missing · {qd} queued ({dur} ms){mode_tag}"
                            ),
                        ),
                        k::btn(
                            "btn xs",
                            "Dismiss",
                            Box::new(move || scan_report.set(None)),
                        ),
                    ],
                )
            })
            .unwrap_or_else(sk::empty)
    }));

    let main_body = k::dyn_v(Box::new(move || {
        let cur_sub = sub.get();
        if cur_sub == "subtitles" {
            return render_subtitles_wanted_panel(app);
        }
        let all_list = rows.get();
        let is_missing = cur_sub == "missing";
        let kind_f = missing_kind.get();
        let mut c_tv = 0usize;
        let mut c_mov = 0usize;
        let mut c_yt = 0usize;
        if is_missing {
            for r in &all_list {
                let rk = s_field(r, &["kind"]);
                if rk.eq_ignore_ascii_case("tv") {
                    c_tv += 1;
                } else if rk.eq_ignore_ascii_case("movie") {
                    c_mov += 1;
                }
                if is_youtube_wanted(r) {
                    c_yt += 1;
                }
            }
        }
        let list: Vec<Value> = if is_missing && kind_f != "all" {
            all_list
                .iter()
                .filter(|r| match kind_f.as_str() {
                    "tv" => s_field(r, &["kind"]).eq_ignore_ascii_case("tv"),
                    "movie" => s_field(r, &["kind"]).eq_ignore_ascii_case("movie"),
                    "youtube" => is_youtube_wanted(r),
                    _ => true,
                })
                .cloned()
                .collect()
        } else {
            all_list.clone()
        };

        let mut kids = Vec::new();
        if is_missing {
            let chip_btns: Vec<AnyView> = [
                ("all", "All", all_list.len()),
                ("tv", "TV", c_tv),
                ("movie", "Movies", c_mov),
                ("youtube", "YouTube", c_yt),
            ]
            .into_iter()
            .map(|(id, lbl, cnt)| {
                pk::btn_chip(
                    Box::new(move || missing_kind.get() == id),
                    lbl,
                    cnt,
                    Box::new(move || missing_kind.set(id.to_string())),
                )
            })
            .collect();
            kids.push(k::div("chip-bar", chip_btns));
        }

        let table_view = if list.is_empty() {
            sk::empty_state("Queue is clear", "")
        } else {
            let trows: Vec<AnyView> = list
                .into_iter()
                .map(|r| {
                    let id = s_field(&r, &["catalog_item_id", "catalog_id", "item_id", "id"])
                        .to_string();
                    let node_id = s_field(&r, &["node_id"]).to_string();
                    let title = s_field(&r, &["series_title", "title"]).to_string();
                    let is_yt = is_youtube_wanted(&r);
                    let yt_q = wanted_yt_query(&r);
                    let det_base = schedule_detail_str(&r);
                    let air_d = schedule_date_str(&r);
                    let qual = s_field(
                        &r,
                        &[
                            "current_quality",
                            "quality_profile",
                            "availability_label",
                            "availability_state",
                        ],
                    );
                    let extra = s_field(&r, &["reason", "status", "language"]);
                    let mut det_parts: Vec<String> = Vec::new();
                    if !det_base.is_empty() {
                        det_parts.push(det_base);
                    }
                    if !air_d.is_empty() {
                        det_parts.push(air_d);
                    }
                    if !qual.is_empty() {
                        det_parts.push(qual.to_string());
                    } else if !extra.is_empty() {
                        det_parts.push(extra.to_string());
                    }
                    let detail = det_parts.join(" · ");
                    let nid = if node_id.is_empty() {
                        None
                    } else {
                        Some(node_id)
                    };
                    let mut title_kids = vec![sk::sensitive(title.clone())];
                    if is_yt {
                        title_kids.push(k::span("badge accent", "YouTube".to_string()));
                    }
                    let mut act_kids = Vec::new();
                    if !id.is_empty() {
                        let id_s = id.clone();
                        let t_s = title.clone();
                        let nid_s = nid.clone();
                        act_kids.push(k::btn(
                            if is_yt { "btn xs" } else { "btn xs primary" },
                            "Search",
                            Box::new(move || {
                                app.isearch_target.set(Some(ISearchTarget {
                                    item_id: id_s.clone(),
                                    title: t_s.clone(),
                                    query: t_s.clone(),
                                    node_id: nid_s.clone(),
                                }));
                            }),
                        ));
                    }
                    if is_missing && !id.is_empty() {
                        let id_yt = id;
                        let t_yt = title;
                        let nid_yt = nid;
                        act_kids.push(k::btn(
                            if is_yt { "btn xs primary" } else { "btn xs" },
                            "Search YouTube",
                            Box::new(move || {
                                yt_query.set(yt_q.clone());
                                yt_target.set(Some((id_yt.clone(), nid_yt.clone(), t_yt.clone())));
                                run_yt_search(
                                    app,
                                    id_yt.clone(),
                                    nid_yt.clone(),
                                    yt_q.clone(),
                                    yt_loading,
                                    yt_err,
                                    yt_results,
                                );
                            }),
                        ));
                    }
                    sk::tr_cells(vec![
                        sk::td_v("", sk::el_s("flex wrap", "gap:6px;", title_kids)),
                        sk::td_t("field-hint", detail),
                        sk::td_v("", sk::el_s("flex wrap", "gap:4px;", act_kids)),
                    ])
                })
                .collect();
            hk::table_raw(&["Title", "Detail", "Action"], "", trows)
        };
        kids.push(table_view);
        k::div("stack", kids)
    }));

    let yt_modal = k::dyn_v(Box::new(move || {
        yt_target
            .get()
            .map(|(cid, nid, disp_title)| {
                let cid_go = cid.clone();
                let nid_go = nid.clone();
                let cid_ent = cid.clone();
                let nid_ent = nid.clone();
                let cid_sv = StoredValue::new(cid);
                let nid_sv = StoredValue::new(nid);

                let search_row = sk::el_s(
                    "flex",
                    "gap:8px;",
                    vec![
                        pk::input_aria(
                            "search",
                            "",
                            "flex:1;",
                            "Search YouTube...",
                            "",
                            yt_query,
                            Some(Box::new(move || {
                                run_yt_search(
                                    app,
                                    cid_ent.clone(),
                                    nid_ent.clone(),
                                    yt_query.get_untracked(),
                                    yt_loading,
                                    yt_err,
                                    yt_results,
                                );
                            })),
                        ),
                        hk::btn_busy_lbl(
                            "btn sm primary",
                            "Search",
                            "Searching...",
                            Box::new(move || yt_loading.get()),
                            Box::new(move || {
                                run_yt_search(
                                    app,
                                    cid_go.clone(),
                                    nid_go.clone(),
                                    yt_query.get_untracked(),
                                    yt_loading,
                                    yt_err,
                                    yt_results,
                                );
                            }),
                        ),
                    ],
                );

                let err_view = k::dyn_v(Box::new(move || {
                    yt_err
                        .get()
                        .map(|err| {
                            hk::div_role("banner danger", "", "alert", "", vec![k::span("", err)])
                        })
                        .unwrap_or_else(sk::empty)
                }));

                let loading_skel = k::show_if(
                    Box::new(move || yt_loading.get()),
                    Box::new(|| sk::el_s("skeleton", "height:120px;", vec![])),
                );

                let results_view = k::show_if(
                    Box::new(move || !yt_loading.get()),
                    Box::new(move || {
                        k::dyn_v(Box::new(move || {
                            let cands = yt_results.get();
                            if cands.is_empty() {
                                return sk::empty_state("No YouTube candidates found", "");
                            }
                            let cards: Vec<AnyView> = cands
                                .into_iter()
                                .map(|c| {
                                    let vid = s_field(&c, &["video_id", "id"]).to_string();
                                    let wurl = {
                                        let u = s_field(&c, &["webpage_url", "url"]).to_string();
                                        if u.is_empty() && !vid.is_empty() {
                                            format!("https://www.youtube.com/watch?v={vid}")
                                        } else {
                                            u
                                        }
                                    };
                                    let vtitle = s_field(&c, &["title"]).to_string();
                                    let chan = s_field(&c, &["channel", "uploader"]).to_string();
                                    let dur_s = i_field(&c, &["duration_secs", "duration"]);
                                    let up_date =
                                        s_field(&c, &["upload_date", "published"]).to_string();
                                    let thumb =
                                        s_field(&c, &["thumbnail_url", "thumbnail"]).to_string();
                                    let safe_thumb = thumb.starts_with("https://")
                                        || thumb.starts_with("http://")
                                        || thumb.starts_with('/');
                                    let url_ok = wurl.starts_with("https://")
                                        || wurl.starts_with("http://");
                                    let mut meta_parts = Vec::new();
                                    if !chan.is_empty() {
                                        meta_parts.push(chan);
                                    }
                                    if dur_s > 0 {
                                        meta_parts.push(fmt_duration(dur_s));
                                    }
                                    if !up_date.is_empty() {
                                        meta_parts.push(up_date);
                                    }
                                    let u_dl = wurl.clone();
                                    let cid_dl = cid_sv.get_value();
                                    let nid_dl = nid_sv.get_value();
                                    let mut row_kids = Vec::new();
                                    if safe_thumb {
                                        row_kids.push(pk::img(
                                            thumb,
                                            "width:112px;height:63px;object-fit:cover;border-radius:var(--radius-sm);flex-shrink:0;",
                                        ));
                                    }
                                    row_kids.push(sk::el_s(
                                        "",
                                        "flex:1;min-width:0;",
                                        vec![
                                            sk::div_ts("sensitive-text", "font-weight:600;", vtitle),
                                            k::div_text("field-hint", meta_parts.join(" · ")),
                                        ],
                                    ));
                                    row_kids.push(pk::btn_ex(pk::BtnCfg {
                                        cls: Box::new(|| "btn sm primary"),
                                        disabled: Box::new(move || {
                                            yt_grabbing_url.get().is_some() || !url_ok
                                        }),
                                        title: "",
                                        role: "",
                                        stop_prop: false,
                                        on_click: Box::new(move || {
                                            let url_s = u_dl.clone();
                                            let cid_s = cid_dl.clone();
                                            let nid_s = nid_dl.clone();
                                            yt_grabbing_url.set(Some(url_s.clone()));
                                            yt_err.set(None);
                                            spawn_local(async move {
                                                let res = api_post(
                                                    "/api/v1/youtube/grab-wanted",
                                                    json!({
                                                        "catalog_item_id": cid_s,
                                                        "node_id": nid_s,
                                                        "video_url": url_s,
                                                    }),
                                                )
                                                .await;
                                                let _ = yt_grabbing_url.try_set(None);
                                                match res {
                                                    Ok(_) => {
                                                        let _ = yt_target.try_set(None);
                                                        app.toast(
                                                            "ok",
                                                            "YouTube video downloaded to library",
                                                        );
                                                        app.trigger_refresh();
                                                    }
                                                    Err(e) => {
                                                        let _ = yt_err.try_set(Some(e.to_string()));
                                                        app.toast(
                                                            "danger",
                                                            format!("Download failed: {e}"),
                                                        );
                                                    }
                                                }
                                            });
                                        }),
                                        kids: vec![k::dyn_v(Box::new(move || {
                                            sk::text(
                                                if yt_grabbing_url.get().as_deref()
                                                    == Some(wurl.as_str())
                                                {
                                                    "Downloading..."
                                                } else {
                                                    "Download"
                                                },
                                            )
                                        }))],
                                    }));
                                    sk::el_s(
                                        "subbox row",
                                        "gap:12px;align-items:center;",
                                        row_kids,
                                    )
                                })
                                .collect();
                            k::div("stack", cards)
                        }))
                    }),
                );

                pk::modal(
                    "modal-card",
                    "YouTube Search Picker",
                    Rc::new(move || yt_target.set(None)),
                    k::div(
                        "",
                        vec![
                            pk::h3_cls(
                                "sensitive-text",
                                Box::new(move || format!("YouTube Search — {disp_title}")),
                            ),
                            k::div_text(
                                "card-sub",
                                "Search YouTube & grab matching video directly into library"
                                    .to_string(),
                            ),
                        ],
                    ),
                    vec![search_row, err_view, loading_skel, results_view],
                )
            })
            .unwrap_or_else(sk::empty)
    }));

    k::div(
        "page-wrap",
        vec![toolbar, report_banner, main_body, yt_modal],
    )
}

fn render_subtitles_wanted_panel(app: AppState) -> AnyView {
    let mode = hk::sig_str("wanted");
    let rows = hk::sig_vals();
    let providers = hk::sig_vals();
    let sub_filter = hk::sig_str("");
    let search_target = RwSignal::new(Option::<(String, String, Value)>::None);
    let local_tick = RwSignal::new(0u64);

    Effect::new(move |_| {
        let _t = app.refresh_tick.get();
        let _lt = local_tick.get();
        let m = mode.get();
        if !app.is_module_running("media-subtitles") {
            rows.set(Vec::new());
            return;
        }
        spawn_local(async move {
            let ep = match m.as_str() {
                "history" => "/api/v1/subtitles/history?limit=100",
                "blacklist" => "/api/v1/subtitles/blacklist",
                _ => "/api/v1/subtitles/wanted",
            };
            match api_get(ep).await {
                Ok(v) => {
                    let list = if let Some(a) = v.as_array() {
                        a.clone()
                    } else {
                        arr_field(&v, &["items", "records"]).to_vec()
                    };
                    let _ = rows.try_set(list);
                }
                Err(e) => app.toast("danger", format!("Failed to load subtitles {m}: {e}")),
            }
            if let Ok(pv) = api_get("/api/v1/subtitles/providers").await {
                let _ = providers.try_set(arr_field(&pv, &["providers", "items"]).to_vec());
            }
        });
    });

    let provider_strip = k::dyn_v(Box::new(move || {
        if !app.is_module_running("media-subtitles") {
            return sk::empty();
        }
        let plist = providers.get();
        let active: Vec<String> = plist
            .iter()
            .filter(|p| {
                b_field(p, &["enabled"])
                    && p.get("configured").and_then(Value::as_bool).unwrap_or(true)
            })
            .map(|p| {
                let nm = s_field(p, &["name", "provider"]);
                if nm.is_empty() {
                    "provider".to_string()
                } else {
                    nm.to_string()
                }
            })
            .collect();
        let cfg_btn = k::btn(
            "btn xs",
            "Configure Providers",
            Box::new(move || app.navigate(Route::Settings(SettingsTab::Profiles))),
        );
        if active.is_empty() && !plist.is_empty() {
            k::div(
                "banner warn",
                vec![
                    k::span(
                        "",
                        "No active subtitle providers — automatic sweeps paused".to_string(),
                    ),
                    cfg_btn,
                ],
            )
        } else {
            let lbl = if active.is_empty() {
                "Checking providers...".to_string()
            } else {
                format!("Providers ({}): {}", active.len(), active.join(", "))
            };
            k::div(
                "subbox row",
                vec![
                    k::div(
                        "flex wrap",
                        vec![
                            sk::status_badge(if active.is_empty() { "info" } else { "ok" }, lbl),
                            k::span("field-hint", "Auto-sweep: Every 6h + on import".to_string()),
                        ],
                    ),
                    cfg_btn,
                ],
            )
        }
    }));

    let chips = k::dyn_v(Box::new(move || {
        let cur = mode.get();
        let mut btns: Vec<AnyView> = [
            ("wanted", "Wanted"),
            ("history", "History"),
            ("blacklist", "Blacklist"),
        ]
        .into_iter()
        .map(|(m, lbl)| {
            k::btn(
                if cur == m { "chip active" } else { "chip" },
                lbl,
                Box::new(move || mode.set(m.to_string())),
            )
        })
        .collect();
        if cur == "wanted" {
            btns.push(sk::input_sig(
                "search",
                "input-sm",
                "width:220px;margin-left:auto;",
                "Filter title, SxxEyy, file, lang...",
                sub_filter,
            ));
        }
        k::div("chip-bar", btns)
    }));

    k::div(
        "stack",
        vec![
            provider_strip,
            chips,
            k::show_if(
                Box::new(move || !app.is_module_running("media-subtitles")),
                Box::new(|| {
                    sk::empty_state(
                        "Subtitles module disabled",
                        "Enable media-subtitles in Settings -> Setup to inspect wanted subtitles, history, and blacklist.",
                    )
                }),
            ),
            k::dyn_v(Box::new(move || {
                let Some((stitle, sitem_id, sr)) = search_target.get() else {
                    return sk::empty();
                };
                let heading = format!(
                    "Subtitle Search — {stitle} ({})",
                    arr_field(&sr, &["candidates"]).len()
                );
                k::render_sub_candidates(
                    app,
                    heading,
                    sitem_id,
                    &sr,
                    local_tick,
                    Box::new(move || search_target.set(None)),
                )
            })),
            k::dyn_v(Box::new(move || {
                if !app.is_module_running("media-subtitles") {
                    return sk::empty();
                }
                let m = mode.get();
                let list = rows.get();
                if list.is_empty() {
                    let empty = match m.as_str() {
                        "history" => "No subtitle history recorded yet",
                        "blacklist" => "Subtitle blacklist is empty",
                        _ => "No missing or unsynced subtitles",
                    };
                    return sk::empty_state(empty, "");
                }
                match m.as_str() {
                    "history" => {
                        let trows: Vec<Vec<AnyView>> = list
                            .into_iter()
                            .map(|h| {
                                let act = s_field(&h, &["action"]).to_string();
                                let cls = if act == "blacklisted" || act == "deleted" {
                                    "badge warn"
                                } else {
                                    "badge ok"
                                };
                                let prov = s_field(&h, &["provider"]);
                                let score = i_field(&h, &["score"]);
                                let sync = s_field(&h, &["sync_engine"]);
                                vec![
                                    k::span(cls, act),
                                    k::span("badge", s_field(&h, &["language"]).to_string()),
                                    k::span(
                                        "",
                                        if prov.is_empty() {
                                            "—".to_string()
                                        } else {
                                            prov.to_string()
                                        },
                                    ),
                                    k::span(
                                        "mono",
                                        if score > 0 {
                                            format!("{score}%")
                                        } else {
                                            "—".to_string()
                                        },
                                    ),
                                    k::span(
                                        "mono",
                                        if sync.is_empty() {
                                            "—".to_string()
                                        } else {
                                            sync.to_string()
                                        },
                                    ),
                                    k::span("mono", short_iso_time(s_field(&h, &["created_at"]))),
                                ]
                            })
                            .collect();
                        k::table(
                            &["Action", "Lang", "Provider", "Score", "Sync", "Time"],
                            trows,
                            "",
                        )
                    }
                    "blacklist" => {
                        let trows: Vec<Vec<AnyView>> = list
                            .into_iter()
                            .map(|b| {
                                vec![
                                    k::span("", s_field(&b, &["provider"]).to_string()),
                                    k::span("badge", s_field(&b, &["language"]).to_string()),
                                    k::span(
                                        "mono trunc sensitive-text",
                                        s_field(&b, &["release_name", "provider_sub_id"])
                                            .to_string(),
                                    ),
                                    k::span("field-hint", s_field(&b, &["reason"]).to_string()),
                                    k::span("mono", short_iso_time(s_field(&b, &["created_at"]))),
                                ]
                            })
                            .collect();
                        k::table(
                            &["Provider", "Lang", "Release / Sub ID", "Reason", "Time"],
                            trows,
                            "",
                        )
                    }
                    _ => {
                        let q = sub_filter.get().trim().to_ascii_lowercase();
                        let trows: Vec<Vec<AnyView>> = list
                            .into_iter()
                            .filter_map(|r| {
                                let cid =
                                    s_field(&r, &["catalog_item_id", "item_id", "id"]).to_string();
                                let fid = s_field(&r, &["media_file_id"]).to_string();
                                let title = s_field(&r, &["title", "series_title"]).to_string();
                                let ep_code = parse_ep_code_str(&r);
                                let path = s_field(&r, &["path"]).to_string();
                                let file_name = {
                                    let fn_field = s_field(&r, &["file_name"]);
                                    if !fn_field.is_empty() {
                                        fn_field.to_string()
                                    } else {
                                        path.rsplit(['/', '\\']).next().unwrap_or(&path).to_string()
                                    }
                                };
                                let display_title = if ep_code.is_empty() {
                                    title.clone()
                                } else {
                                    format!("{title} · {ep_code}")
                                };
                                let slots = arr_field(&r, &["missing_slots"]);
                                let unsynced = arr_field(&r, &["unsynced_track_ids"]).len();
                                let first_slot = slots.first();
                                let first_lang = first_slot
                                    .map(|s| s_field(s, &["lang"]))
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or("en")
                                    .to_string();
                                let first_forced =
                                    first_slot.is_some_and(|s| b_field(s, &["forced"]));
                                let first_hi = first_slot.is_some_and(|s| {
                                    b_field(s, &["hearing_impaired"])
                                        || s_field(s, &["hi"]).eq_ignore_ascii_case("only")
                                });
                                let mut parts = dedupe_slot_labels(slots);
                                if unsynced > 0 {
                                    parts.push(format!("{unsynced} unsynced"));
                                }
                                let summary = parts.join(" · ");
                                if !q.is_empty()
                                    && !display_title.to_ascii_lowercase().contains(&q)
                                    && !file_name.to_ascii_lowercase().contains(&q)
                                    && !summary.to_ascii_lowercase().contains(&q)
                                {
                                    return None;
                                }
                                let mut acts: Vec<AnyView> = Vec::new();
                                if !cid.is_empty() {
                                    let id_c = cid.clone();
                                    let f_c = fid.clone();
                                    let title_c = display_title.clone();
                                    acts.push(k::btn(
                                        "btn xs primary",
                                        "Search",
                                        Box::new(move || {
                                            let id_s = id_c.clone();
                                            let f_s = f_c.clone();
                                            let t_s = title_c.clone();
                                            spawn_local(async move {
                                                let body = if f_s.is_empty() {
                                                    json!({})
                                                } else {
                                                    json!({ "file_id": f_s })
                                                };
                                                match api_post(
                                                    &format!(
                                                        "/api/v1/subtitles/items/{}/search",
                                                        url_encode(&id_s)
                                                    ),
                                                    body,
                                                )
                                                .await
                                                {
                                                    Ok(v) => {
                                                        let cnt =
                                                            arr_field(&v, &["candidates"]).len();
                                                        let _ = search_target
                                                            .try_set(Some((t_s, id_s, v)));
                                                        app.toast(
                                                            "ok",
                                                            format!(
                                                                "Found {cnt} subtitle candidate(s)"
                                                            ),
                                                        );
                                                    }
                                                    Err(e) => app.toast("danger", e.to_string()),
                                                }
                                            });
                                        }),
                                    ));
                                }
                                if !fid.is_empty() {
                                    let cid_dl = cid.clone();
                                    let fid_dl = fid;
                                    acts.push(k::btn(
                                        "btn xs",
                                        "Download",
                                        Box::new(move || {
                                            spawn_mutation(
                                                app,
                                                "POST",
                                                format!(
                                                    "/api/v1/subtitles/files/{}/download",
                                                    url_encode(&fid_dl)
                                                ),
                                                Some(json!({
                                                    "catalog_item_id": cid_dl,
                                                    "media_file_id": fid_dl,
                                                    "language": first_lang,
                                                    "forced": first_forced,
                                                    "hearing_impaired": first_hi,
                                                })),
                                                "Subtitle download queued",
                                                Some(local_tick),
                                            );
                                        }),
                                    ));
                                }
                                if !cid.is_empty() {
                                    let cid_det = cid;
                                    acts.push(k::btn(
                                        "btn xs",
                                        "Tracks",
                                        Box::new(move || {
                                            app.detail_target.set(Some(DetailTarget {
                                                item_id: cid_det.clone(),
                                                initial_tab: "subtitles".to_string(),
                                            }));
                                        }),
                                    ));
                                }
                                let title_col = k::div(
                                    "",
                                    vec![
                                        sk::sensitive(display_title),
                                        if !file_name.is_empty() {
                                            k::div_text(
                                                "field-hint mono trunc sensitive-text",
                                                file_name,
                                            )
                                        } else {
                                            sk::empty()
                                        },
                                    ],
                                );
                                Some(vec![
                                    title_col,
                                    k::span("field-hint", summary),
                                    k::div("flex", acts),
                                ])
                            })
                            .collect();
                        if trows.is_empty() {
                            return sk::empty_state("No wanted subtitles match filter", "");
                        }
                        k::table(&["Title & File", "Missing / Status", "Actions"], trows, "")
                    }
                }
            })),
        ],
    )
}

// ── Cross-Seed & History Helpers ─────────────────────────────────────────────

fn format_token_label(raw: &str) -> String {
    let cleaned = raw.trim().replace('_', " ");
    if cleaned.is_empty() {
        return String::new();
    }
    cleaned
        .split_whitespace()
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn time_cell_view(raw: &str) -> AnyView {
    let (rel, local, tip) = format_local_time_parts(raw);
    if (rel.is_empty() || rel == "—") && local.is_empty() {
        return k::span("field-hint", "—".to_string());
    }
    let mut kids = Vec::with_capacity(2);
    if !rel.is_empty() {
        kids.push(k::span("time-rel", rel));
    }
    if !local.is_empty() {
        kids.push(k::span("time-local", local));
    }
    pk::div_title("time-cell", "", tip, kids)
}

fn compact_ts_age(label: &str, raw: &str) -> (String, String) {
    let (rel, _, tip) = format_local_time_parts(raw);
    if raw.trim().is_empty() || rel.is_empty() || rel == "—" {
        (format!("{label}: idle"), String::new())
    } else {
        (format!("{label}: {rel}"), tip)
    }
}

fn history_outcome_badge(outcome: &str, is_blocklist: bool) -> (&'static str, String) {
    let lc = outcome.trim().to_ascii_lowercase();
    if lc.is_empty() && is_blocklist {
        return ("warn", "Blocklisted".to_string());
    }
    match lc.as_str() {
        "snatched" => ("info", "Snatched".to_string()),
        "grabbed" => ("info", "Grabbed".to_string()),
        "imported" => ("ok", "Imported".to_string()),
        "completed" => ("ok", "Completed".to_string()),
        "failed" | "rejected" | "error" => ("danger", format_token_label(&lc)),
        "blocklisted" | "blocked" | "skipped" => ("warn", format_token_label(&lc)),
        "" => ("info", "Recorded".to_string()),
        _ => ("info", format_token_label(outcome)),
    }
}

fn crossseed_outcome_badge(o: &Value) -> (&'static str, String) {
    let injected = b_field(o, &["injected"]);
    let verified = b_field(o, &["piece_verified"]);
    let partial = b_field(o, &["partial_match"]);
    let matched_files = i_field(o, &["matched_files"]).max(0);
    let total_files = i_field(o, &["total_files"]).max(0);
    let reason_lc = s_field(o, &["reason"]).to_ascii_lowercase();
    if injected {
        ("ok", "Injected".to_string())
    } else if verified {
        ("accent", "Verified".to_string())
    } else if matched_files > 0 && partial {
        ("warn", format!("Partial {matched_files}/{total_files}"))
    } else if matched_files > 0 {
        ("info", format!("Matched {matched_files}/{total_files}"))
    } else if reason_lc.contains("error") || reason_lc.contains("fail") {
        ("danger", "Error".to_string())
    } else {
        ("warn", "Skipped".to_string())
    }
}

// ── Cross-Seed Workspace ─────────────────────────────────────────────────────

fn crossseed_workspace(app: AppState) -> AnyView {
    let status = hk::sig_null();
    let diag = hk::sig_null();
    let matches = hk::sig_vals();
    let cs_config = hk::sig_null();
    let search_busy = hk::sig_bool(false);
    let search_report = RwSignal::new(Option::<Value>::None);
    let upload_busy = hk::sig_bool(false);
    let upload_result = RwSignal::new(Option::<Value>::None);
    let explainer_open = hk::sig_bool(true);

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/crossseed/status").await {
                let _ = status.try_set(v);
            }
            if let Ok(v) = api_get("/api/v1/crossseed/link-diagnostics").await {
                let _ = diag.try_set(v);
            }
            if let Ok(v) = api_get("/api/v1/crossseed/matches").await {
                let _ = matches.try_set(arr_field(&v, &["matches", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/crossseed/config").await {
                let _ = cs_config.try_set(v);
            }
        });
    });

    let toolbar = k::div(
        "toolbar",
        vec![
            k::div(
                "toolbar-group",
                vec![
                    hk::btn_busy_lbl(
                        "btn sm",
                        "Run Search (Dry-Run)",
                        "Searching (Dry-Run)...",
                        Box::new(move || search_busy.get()),
                        Box::new(move || {
                            if search_busy.get_untracked() {
                                return;
                            }
                            search_busy.set(true);
                            spawn_local(async move {
                                match api_post(
                                    "/api/v1/crossseed/search",
                                    json!({ "dry_run": true }),
                                )
                                .await
                                {
                                    Ok(v) => {
                                        let searched = i_field(&v, &["targets_searched"]).max(0);
                                        let matched = i_field(&v, &["matched_count"]).max(0);
                                        let _ = search_report.try_set(Some(v));
                                        app.toast(
                                            "ok",
                                            format!(
                                                "Dry-run search complete: {searched} searched, {matched} matched"
                                            ),
                                        );
                                        app.trigger_refresh();
                                    }
                                    Err(e) => app
                                        .toast("danger", format!("Cross-seed dry-run failed: {e}")),
                                }
                                let _ = search_busy.try_set(false);
                            });
                        }),
                    ),
                    k::btn(
                        "btn sm primary",
                        "Run Search (Live)",
                        Box::new(move || {
                            app.danger_confirm.set(Some(crate::state::DangerConfirmReq {
                                title: "Execute Live Cross-Seed Search & Inject".to_string(),
                                subtitle: "Injects matched .torrent entries into target clients"
                                    .to_string(),
                                blast_summary:
                                    "Matches piece/size hashes across configured indexers and injects paused/linked cross-seed torrents."
                                        .to_string(),
                                confirm_label: "Run Live Cross-Seed".to_string(),
                                ack_label: Some(
                                    "I have verified hardlink safety and want to run live cross-seed injection."
                                        .to_string(),
                                ),
                                endpoint: "/api/v1/crossseed/search".to_string(),
                                method: "POST".to_string(),
                                payload: json!({ "dry_run": false }),
                                on_done_msg: "Live cross-seed run completed".to_string(),
                            }));
                        }),
                    ),
                ],
            ),
            k::div(
                "toolbar-group",
                vec![pk::btn_ex(pk::BtnCfg {
                    cls: Box::new(|| "btn sm"),
                    disabled: Box::new(|| false),
                    title: "",
                    role: "",
                    stop_prop: false,
                    on_click: Box::new(move || explainer_open.update(|v| *v = !*v)),
                    kids: vec![k::dyn_v(Box::new(move || {
                        sk::text(if explainer_open.get() {
                            "Hide Guide"
                        } else {
                            "How Cross-Seed Works"
                        })
                    }))],
                })],
            ),
        ],
    );

    let explainer = k::show_if(
        Box::new(move || explainer_open.get()),
        Box::new(|| {
            let steps: Vec<AnyView> = [
                (
                    "1. Piece & Size Match",
                    "Matches candidate .torrent files across other trackers against existing files by exact piece SHA-1 and byte size.",
                ),
                (
                    "2. Hardlink Storage",
                    "Hardlinks matched files into link_dir on the same filesystem so cross-seeded torrents consume zero extra disk space.",
                ),
                (
                    "3. Safe Client Inject",
                    "Verifies pieces before injecting into your target BT client (paused when configured) with full dry-run support.",
                ),
            ]
            .into_iter()
            .map(|(t, h)| {
                k::div(
                    "subbox",
                    vec![
                        k::div_text("field-label", t.to_string()),
                        k::div_text("field-hint", h.to_string()),
                    ],
                )
            })
            .collect();
            k::div(
                "explainer-banner",
                vec![sk::el_s(
                    "explainer-banner-body",
                    "gap:8px;",
                    vec![
                        k::div(
                            "row",
                            vec![
                                k::span("explainer-banner-title", "How Cross-Seed Works".to_string()),
                                k::span(
                                    "explainer-banner-text",
                                    "Zero extra disk usage via piece-verified same-filesystem hardlinks".to_string(),
                                ),
                            ],
                        ),
                        sk::el_s("three-col", "gap:8px;", steps),
                    ],
                )],
            )
        }),
    );

    let kpi_section = k::dyn_v(Box::new(move || {
        let st = status.get();
        let d = diag.get();
        let counts = st.get("counts");
        let total_matched = counts
            .map(|c| i_field(c, &["total_matched"]))
            .unwrap_or(0)
            .max(matches.get().len() as i64)
            .max(0) as u64;
        let injected_count = counts
            .map(|c| i_field(c, &["injected_count"]).max(0) as u64)
            .unwrap_or(0);
        let unique_trackers = counts
            .map(|c| i_field(c, &["unique_trackers"]).max(0) as u64)
            .unwrap_or(0);
        let crossseed_bytes = counts
            .and_then(|c| c.get("crossseed_saved_bytes").and_then(Value::as_u64))
            .unwrap_or_else(|| {
                if total_matched > 0 {
                    counts
                        .map(|c| i_field(c, &["saved_bytes"]).max(0) as u64)
                        .unwrap_or(0)
                } else {
                    0
                }
            });
        let lib_saved = counts
            .and_then(|c| {
                c.get("library_hardlink_saved_bytes")
                    .and_then(Value::as_u64)
            })
            .unwrap_or_else(|| {
                counts
                    .map(|c| i_field(c, &["saved_bytes"]).max(0) as u64)
                    .unwrap_or(0)
            });

        let safe = b_field(&d, &["all_hardlink_safe", "ok", "safe"]);
        let link_type = s_field(&d, &["link_type"]);
        let link_lbl = if link_type.is_empty() {
            "Device check".to_string()
        } else {
            format_token_label(link_type)
        };

        let cursor = st.get("search_cursor");
        let pending = cursor
            .map(|c| i_field(c, &["pending_targets"]).max(0) as u64)
            .unwrap_or(0);
        let total_targets = cursor
            .map(|c| i_field(c, &["total_targets"]).max(0) as u64)
            .unwrap_or(0);
        let quota_deferred = cursor
            .map(|c| i_field(c, &["quota_deferred_targets"]).max(0) as u64)
            .unwrap_or(0);
        let searched = total_targets.saturating_sub(pending);
        let queue_pct = if total_targets > 0 {
            ((searched as f64 / total_targets as f64) * 100.0).clamp(0.0, 100.0)
        } else {
            0.0
        };
        let last_searched_raw = cursor
            .map(|c| s_field(c, &["last_searched_at"]))
            .unwrap_or("");
        let (last_q_rel, _, last_q_tip) = format_local_time_parts(last_searched_raw);

        let rt = st.get("runtime");
        let announces = rt
            .map(|r| i_field(r, &["announces_evaluated"]).max(0) as u64)
            .unwrap_or(0);
        let pre_skipped = rt
            .map(|r| i_field(r, &["announces_pre_fetch_skipped"]).max(0) as u64)
            .unwrap_or(0);
        let rss_sweeps = rt
            .map(|r| i_field(r, &["rss_sweeps"]).max(0) as u64)
            .unwrap_or(0);
        let search_cycles = rt
            .map(|r| i_field(r, &["search_cycles"]).max(0) as u64)
            .unwrap_or(0);
        let (ann_age, ann_tip) = compact_ts_age(
            "IRC",
            rt.map(|r| s_field(r, &["last_announce_at"])).unwrap_or(""),
        );
        let (rss_age, rss_tip) = compact_ts_age(
            "RSS",
            rt.map(|r| s_field(r, &["last_rss_sweep_at"])).unwrap_or(""),
        );
        let (sch_age, sch_tip) = compact_ts_age(
            "Search",
            rt.map(|r| s_field(r, &["last_search_at"])).unwrap_or(""),
        );

        let enabled = app.is_module_running("cross-seed")
            || app.is_module_running("crossseed")
            || b_field(&st, &["enabled"]);

        let matches_det = format!(
            "{injected_count} injected · {unique_trackers} trackers · {} saved",
            fmt_bytes(crossseed_bytes)
        );
        let safe_det = format!(
            "{link_lbl} · Library hardlinks: {} deduped",
            fmt_bytes(lib_saved)
        );
        let mut queue_lbl = vec![k::span("", "Search Queue".to_string())];
        if !last_searched_raw.trim().is_empty() && !last_q_rel.is_empty() && last_q_rel != "—" {
            queue_lbl.push(hk::span_ex("mono", "", last_q_tip.clone(), last_q_rel));
        }

        k::div(
            "kpi-grid",
            vec![
                sk::kpi_card("Cross-Seed Matches", total_matched.to_string(), matches_det),
                sk::kpi_card(
                    "Hardlink Safety",
                    if d.is_null() {
                        "Checking..."
                    } else if safe {
                        "Verified"
                    } else {
                        "Check"
                    }
                    .to_string(),
                    safe_det,
                ),
                k::div(
                    "kpi-card",
                    vec![
                        k::div("kpi-label", queue_lbl),
                        k::div_text("kpi-value", format!("{searched}/{total_targets}")),
                        pk::progress_track("progress-fill ok", queue_pct),
                        hk::div_t_ex(
                            "kpi-detail",
                            "",
                            last_q_tip,
                            format!("{pending} pending · {quota_deferred} quota-deferred"),
                        ),
                    ],
                ),
                k::div(
                    "kpi-card",
                    vec![
                        k::div(
                            "kpi-label",
                            vec![
                                k::span("", "Intake Pipelines".to_string()),
                                sk::status_badge(
                                    if enabled { "ok" } else { "warn" },
                                    if enabled { "Active" } else { "Disabled" }.to_string(),
                                ),
                            ],
                        ),
                        sk::div_ts(
                            "kpi-value",
                            "font-size:15px;",
                            format!("{announces} IRC · {rss_sweeps} RSS · {search_cycles} search"),
                        ),
                        k::div_text("kpi-detail", format!("{pre_skipped} IRC pre-skipped")),
                        sk::el_s(
                            "kpi-detail flex wrap",
                            "gap:6px;",
                            vec![
                                hk::span_ex("", "", ann_tip, ann_age),
                                k::span("", "·".to_string()),
                                hk::span_ex("", "", rss_tip, rss_age),
                                k::span("", "·".to_string()),
                                hk::span_ex("", "", sch_tip, sch_age),
                            ],
                        ),
                    ],
                ),
            ],
        )
    }));

    let report_card = k::show_if(
        Box::new(move || search_report.get().is_some()),
        Box::new(move || {
            k::dyn_v(Box::new(move || {
                let rep = search_report.get().unwrap_or(Value::Null);
                let discovered = i_field(&rep, &["targets_discovered"]).max(0);
                let searched = i_field(&rep, &["targets_searched"]).max(0);
                let evals = i_field(&rep, &["candidates_evaluated"]).max(0);
                let skipped = i_field(&rep, &["pre_fetch_skipped"]).max(0);
                let matched = i_field(&rep, &["matched_count"]).max(0);
                let deferred = i_field(&rep, &["quota_deferred"]).max(0);
                let errs: Vec<String> = arr_field(&rep, &["errors"])
                    .iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect();
                let err_cnt = errs.len();
                let mut kids = vec![
                    pk::card_head_sub(
                        "Dry-Run Search Report",
                        "Immediate summary from manual dry-run scan".to_string(),
                        k::div(
                            "flex",
                            vec![
                                sk::status_badge("info", "Dry-Run".to_string()),
                                k::btn(
                                    "btn xs",
                                    "Dismiss",
                                    Box::new(move || search_report.set(None)),
                                ),
                            ],
                        ),
                    ),
                    k::div(
                        "chip-bar",
                        vec![
                            k::span("badge", format!("Targets Discovered: {discovered}")),
                            k::span("badge info", format!("Searched: {searched}")),
                            k::span("badge", format!("Candidates Evaluated: {evals}")),
                            k::span("badge", format!("Pre-Fetch Skipped: {skipped}")),
                            k::span(
                                if matched > 0 { "badge ok" } else { "badge" },
                                format!("Matched: {matched}"),
                            ),
                            k::span(
                                if deferred > 0 { "badge warn" } else { "badge" },
                                format!("Quota Deferred: {deferred}"),
                            ),
                            k::span(
                                if err_cnt > 0 {
                                    "badge danger"
                                } else {
                                    "badge ok"
                                },
                                format!("Errors: {err_cnt}"),
                            ),
                        ],
                    ),
                ];
                if !errs.is_empty() {
                    kids.push(sk::el_s(
                        "subbox stack",
                        "gap:4px;",
                        errs.into_iter()
                            .take(6)
                            .map(|err| k::div_text("field-hint mono", err))
                            .collect(),
                    ));
                }
                k::div("card", kids)
            }))
        }),
    );

    let policy_card = k::dyn_v(Box::new(move || {
        let cfg = cs_config.get();
        let cfg_dry = if cfg.is_null() {
            true
        } else {
            b_field(&cfg, &["dry_run"])
        };
        let match_mode = s_field(&cfg, &["match_mode"]);
        let link_type = s_field(&cfg, &["link_type"]);
        let link_dir = s_field(&cfg, &["link_dir"]).to_string();
        let verify = b_field(&cfg, &["verify_pieces_before_inject"]);
        let paused = b_field(&cfg, &["inject_paused"]);
        let rss_on = b_field(&cfg, &["rss_enabled"]);
        let search_on = b_field(&cfg, &["search_enabled"]);
        let ann_on = b_field(&cfg, &["enabled_on_announce"]);
        let comp_on = b_field(&cfg, &["enabled_on_complete"]);
        let mut triggers = Vec::new();
        if comp_on {
            triggers.push("Complete");
        }
        if ann_on {
            triggers.push("IRC");
        }
        if rss_on {
            triggers.push("RSS");
        }
        if search_on {
            triggers.push("Search");
        }
        let trig_lbl = if triggers.is_empty() {
            "Manual only".to_string()
        } else {
            triggers.join(" · ")
        };

        let mut policy_chips = Vec::new();
        if !match_mode.is_empty() {
            policy_chips.push(k::span(
                "badge",
                format!("Mode: {}", format_token_label(match_mode)),
            ));
        }
        if !link_type.is_empty() {
            policy_chips.push(k::span(
                "badge",
                format!("Link: {}", format_token_label(link_type)),
            ));
        }
        policy_chips.push(k::span(
            "badge",
            format!("Verify Pieces: {}", if verify { "On" } else { "Off" }),
        ));
        policy_chips.push(k::span(
            "badge",
            format!("Inject Paused: {}", if paused { "Yes" } else { "No" }),
        ));
        policy_chips.push(k::span("badge", format!("Triggers: {trig_lbl}")));
        if !link_dir.is_empty() {
            policy_chips.push(k::span(
                "badge mono sensitive-text",
                format!("Dir: {link_dir}"),
            ));
        }

        let upload_res_view = k::show_if(
            Box::new(move || upload_result.get().is_some()),
            Box::new(move || {
                k::dyn_v(Box::new(move || {
                    let res = upload_result.get().unwrap_or(Value::Null);
                    let cname = s_field(&res, &["candidate_name", "name"]).to_string();
                    let tracker = s_field(&res, &["tracker_domain", "tracker"]).to_string();
                    let mf = i_field(&res, &["matched_files"]).max(0);
                    let tf = i_field(&res, &["total_files"]).max(0);
                    let mbytes = i_field(&res, &["matched_bytes"]).max(0) as u64;
                    let verified = b_field(&res, &["piece_verified"]);
                    let reason = s_field(&res, &["reason"]).to_string();
                    let tone = if verified {
                        "ok"
                    } else if mf > 0 {
                        "info"
                    } else {
                        "warn"
                    };
                    let lbl = if verified {
                        "Piece Verified (Dry-Run)".to_string()
                    } else {
                        format!("{mf}/{tf} Files Matched")
                    };
                    let mut left = vec![sk::status_badge(tone, lbl)];
                    if !cname.is_empty() {
                        left.push(sk::sensitive(cname));
                    }
                    if !tracker.is_empty() {
                        left.push(k::span("badge sensitive-text", tracker));
                    }
                    if mbytes > 0 {
                        left.push(k::span("badge mono", fmt_bytes(mbytes)));
                    }
                    let mut box_kids = vec![k::div(
                        "row",
                        vec![
                            k::div("flex wrap", left),
                            k::btn("btn xs", "Clear", Box::new(move || upload_result.set(None))),
                        ],
                    )];
                    if !reason.is_empty() {
                        box_kids.push(k::div_text("field-hint", reason));
                    }
                    sk::el_s("subbox stack", "gap:6px;", box_kids)
                }))
            }),
        );

        k::div(
            "card",
            vec![
                sk::card_head(
                    "Active Cross-Seed Policy & .torrent Test",
                    "Configured engine policy and dry-run single-torrent verification",
                    vec![
                        sk::status_badge(
                            if cfg_dry { "info" } else { "ok" },
                            if cfg_dry {
                                "Dry-Run Policy"
                            } else {
                                "Live Policy"
                            }
                            .to_string(),
                        ),
                        k::btn(
                            "btn xs",
                            "Settings",
                            Box::new(move || app.navigate(Route::Settings(SettingsTab::System))),
                        ),
                    ],
                ),
                k::div("chip-bar", policy_chips),
                k::div(
                    "file-drop-row",
                    vec![
                        sk::el_s(
                            "stack",
                            "gap:4px;flex:1;min-width:220px;",
                            vec![
                                hk::label_for("", "Test .torrent File (Dry-Run)".to_string()),
                                k::div_text(
                                    "field-hint",
                                    "Uploads a .torrent (≤ 2 MiB) to /api/v1/crossseed/upload?dry_run=true without injecting.".to_string(),
                                ),
                            ],
                        ),
                        k::div(
                            "flex wrap",
                            vec![
                                pk::file_input(
                                    ".torrent,application/x-bittorrent",
                                    Box::new(move || upload_busy.get()),
                                    Box::new(move |input, file| {
                                        let size = file.size();
                                        if !size.is_finite()
                                            || size <= 0.0
                                            || size > MAX_CROSSSEED_UPLOAD_BYTES
                                        {
                                            input.set_value("");
                                            app.toast(
                                                "warn",
                                                "Test .torrent file must be between 1 B and 2 MiB",
                                            );
                                            return;
                                        }
                                        let Ok(form) = web_sys::FormData::new() else {
                                            app.toast("danger", "Failed to prepare upload form");
                                            return;
                                        };
                                        let fname = file.name();
                                        let _ = form.append_with_blob_and_filename(
                                            "torrent", &file, &fname,
                                        );
                                        input.set_value("");
                                        upload_busy.set(true);
                                        spawn_local(async move {
                                            match api_post_form(
                                                "/api/v1/crossseed/upload?dry_run=true",
                                                &form,
                                            )
                                            .await
                                            {
                                                Ok(v) => {
                                                    let mf = i_field(&v, &["matched_files"]).max(0);
                                                    let tf = i_field(&v, &["total_files"]).max(0);
                                                    let _ = upload_result.try_set(Some(v));
                                                    app.toast(
                                                        "ok",
                                                        format!(
                                                            "Tested {fname}: {mf}/{tf} files matched (dry-run)"
                                                        ),
                                                    );
                                                    app.trigger_refresh();
                                                }
                                                Err(e) => app.toast(
                                                    "danger",
                                                    format!("Test upload failed: {e}"),
                                                ),
                                            }
                                            let _ = upload_busy.try_set(false);
                                        });
                                    }),
                                ),
                                k::show_if(
                                    Box::new(move || upload_busy.get()),
                                    Box::new(|| k::span("badge info", "Testing...".to_string())),
                                ),
                            ],
                        ),
                    ],
                ),
                upload_res_view,
            ],
        )
    }));

    let recent_card = k::div(
        "card",
        vec![
            pk::card_head_sub(
                "Recent Engine Decisions",
                "Per-candidate evaluation outcomes across IRC, RSS, search, and manual tests"
                    .to_string(),
                k::dyn_v(Box::new(move || {
                    let cnt = status
                        .get()
                        .get("runtime")
                        .map(|r| arr_field(r, &["recent_outcomes"]).len())
                        .unwrap_or(0);
                    k::span("badge mono", format!("{cnt} recent"))
                })),
            ),
            k::dyn_v(Box::new(move || {
                let st = status.get();
                let outcomes = st
                    .get("runtime")
                    .map(|r| arr_field(r, &["recent_outcomes"]).to_vec())
                    .unwrap_or_default();
                if outcomes.is_empty() {
                    return sk::empty_state(
                        "No recent engine decisions yet",
                        "Run a Dry-Run Search or test a .torrent file above to inspect candidate match and skip reasons.",
                    );
                }
                let rows: Vec<AnyView> = outcomes
                    .into_iter()
                    .map(|o| {
                        let name =
                            s_field(&o, &["name", "candidate_name", "release_title"]).to_string();
                        let tracker = s_field(&o, &["tracker_domain", "tracker"]).to_string();
                        let trig = s_field(&o, &["trigger_source"]).to_string();
                        let (tone, lbl) = crossseed_outcome_badge(&o);
                        let reason = s_field(&o, &["reason"]).to_string();
                        let time_view = time_cell_view(s_field(&o, &["at", "created_at"]));
                        let mut cand_kids = vec![sk::sensitive(if name.is_empty() {
                            "—".to_string()
                        } else {
                            name
                        })];
                        if !trig.is_empty() {
                            cand_kids.push(k::div(
                                "",
                                vec![k::span("badge", format_token_label(&trig))],
                            ));
                        }
                        sk::tr_cells(vec![
                            sk::td_v("", sk::el_s("stack", "gap:3px;", cand_kids)),
                            sk::td_t(
                                "sensitive-text",
                                if tracker.is_empty() {
                                    "—".to_string()
                                } else {
                                    tracker
                                },
                            ),
                            sk::td_v("", sk::status_badge(tone, lbl)),
                            sk::td_t(
                                "field-hint",
                                if reason.is_empty() {
                                    "—".to_string()
                                } else {
                                    reason
                                },
                            ),
                            sk::td_v("", time_view),
                        ])
                    })
                    .collect();
                hk::table_raw(
                    &["Candidate", "Tracker", "Outcome", "Reason", "Time"],
                    "",
                    rows,
                )
            })),
        ],
    );

    let matches_card = k::div(
        "card",
        vec![
            pk::card_head_sub(
                "Cross-Seed Matches",
                "Verified and injected cross-seed records".to_string(),
                k::dyn_v(Box::new(move || {
                    k::span("badge mono", format!("{} logged", matches.get().len()))
                })),
            ),
            k::dyn_v(Box::new(move || {
                let list = matches.get();
                if list.is_empty() {
                    return sk::empty_state(
                        "No cross-seed matches logged yet",
                        "Verified matches and injected cross-seed torrents are recorded here.",
                    );
                }
                let rows: Vec<AnyView> = list
                    .into_iter()
                    .map(|m| {
                        let title =
                            s_field(&m, &["candidate_name", "release_title", "title", "name"])
                                .to_string();
                        let tracker =
                            s_field(&m, &["tracker_domain", "tracker", "indexer"]).to_string();
                        let mode = s_field(&m, &["match_mode", "mode"]).to_string();
                        let link_t = s_field(&m, &["link_type"]).to_string();
                        let matched_bytes = i_field(&m, &["matched_bytes"]).max(0) as u64;
                        let mf = i_field(&m, &["matched_files"]).max(0);
                        let tf = i_field(&m, &["total_files"]).max(0);
                        let reason = s_field(&m, &["reason"]).to_string();
                        let explicit_st = s_field(&m, &["status"]);
                        let (st_tone, st_label) = if !explicit_st.is_empty() {
                            let lc = explicit_st.to_ascii_lowercase();
                            let t = if lc.contains("inj") || lc == "ok" {
                                "ok"
                            } else if lc.contains("ver") {
                                "accent"
                            } else if lc.contains("part") {
                                "warn"
                            } else {
                                "info"
                            };
                            (t, format_token_label(explicit_st))
                        } else if b_field(&m, &["injected"]) {
                            ("ok", "Injected".to_string())
                        } else if b_field(&m, &["verified"]) {
                            ("accent", "Verified".to_string())
                        } else if b_field(&m, &["partial_match"]) {
                            ("warn", "Partial".to_string())
                        } else {
                            ("info", "Matched".to_string())
                        };
                        let time_view =
                            time_cell_view(s_field(&m, &["created_at", "at", "matched_at"]));
                        let mut rel_kids = vec![sk::sensitive(if title.is_empty() {
                            "—".to_string()
                        } else {
                            title
                        })];
                        if tf > 0 || !reason.is_empty() {
                            let sub_txt = if tf > 0 && !reason.is_empty() {
                                format!("{mf}/{tf} files · {reason}")
                            } else if tf > 0 {
                                format!("{mf}/{tf} files")
                            } else {
                                reason
                            };
                            rel_kids.push(k::div_text("field-hint", sub_txt));
                        }
                        let mut mode_kids = Vec::new();
                        if !mode.is_empty() {
                            mode_kids.push(k::span("badge", format_token_label(&mode)));
                        }
                        if !link_t.is_empty() {
                            mode_kids.push(k::span("badge info", format_token_label(&link_t)));
                        }
                        if matched_bytes > 0 {
                            mode_kids.push(k::span("badge mono", fmt_bytes(matched_bytes)));
                        }
                        sk::tr_cells(vec![
                            sk::td_v("", sk::el_s("stack", "gap:2px;", rel_kids)),
                            sk::td_t(
                                "sensitive-text",
                                if tracker.is_empty() {
                                    "—".to_string()
                                } else {
                                    tracker
                                },
                            ),
                            sk::td_v("", sk::el_s("flex wrap", "gap:4px;", mode_kids)),
                            sk::td_v("", sk::status_badge(st_tone, st_label)),
                            sk::td_v("", time_view),
                        ])
                    })
                    .collect();
                hk::table_raw(
                    &["Release", "Tracker", "Mode & Link", "Status", "Time"],
                    "",
                    rows,
                )
            })),
        ],
    );

    k::div(
        "page-wrap",
        vec![
            toolbar,
            explainer,
            kpi_section,
            report_card,
            policy_card,
            recent_card,
            matches_card,
        ],
    )
}

// ── History & Blocklist Workspace ────────────────────────────────────────────

fn history_workspace(app: AppState) -> AnyView {
    let history = hk::sig_vals();
    let blocklist = hk::sig_vals();
    let mode = hk::sig_str("history");
    let search_q = hk::sig_str("");
    let indexer_filter = hk::sig_str("all");
    let removing_ids = RwSignal::new(BTreeSet::<String>::new());

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/activity/history").await {
                let _ = history.try_set(arr_field(&v, &["records", "items", "history"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/activity/blocklist").await {
                let _ =
                    blocklist.try_set(arr_field(&v, &["records", "items", "blocklist"]).to_vec());
            }
        });
    });

    let active_list = Memo::new(move |_| {
        if mode.get() == "blocklist" {
            blocklist.get()
        } else {
            history.get()
        }
    });

    let indexer_options = Memo::new(move |_| {
        let mut set = BTreeSet::<String>::new();
        for it in active_list.get() {
            let (idx_name, _) = format_indexer_badge(
                s_field(&it, &["indexer_id", "indexer"]),
                s_field(&it, &["indexer_name"]),
                s_field(&it, &["indexer_channel"]),
            );
            if !idx_name.is_empty() {
                set.insert(idx_name);
            }
        }
        set.into_iter().collect::<Vec<_>>()
    });

    let mode_btn = |val: &'static str, lbl: &'static str| {
        pk::btn_cls(
            Box::new(move || {
                if mode.get() == val {
                    "seg-btn active"
                } else {
                    "seg-btn"
                }
            }),
            lbl,
            Box::new(move || {
                mode.set(val.to_string());
                indexer_filter.set("all".to_string());
            }),
        )
    };

    let toolbar = k::div(
        "toolbar",
        vec![
            k::div(
                "segmented",
                vec![
                    mode_btn("history", "Grab & Import History"),
                    mode_btn("blocklist", "Blocklist"),
                ],
            ),
            k::div(
                "toolbar-group",
                vec![
                    pk::input_aria(
                        "search",
                        "input-sm",
                        "width:230px;",
                        "Filter release, indexer, event, reason...",
                        "Filter history or blocklist entries",
                        search_q,
                        None,
                    ),
                    pk::select_aria(
                        "input-sm",
                        "Filter by indexer",
                        Box::new(move || indexer_filter.get()),
                        Box::new(move |v| indexer_filter.set(v)),
                        Box::new(move || {
                            std::iter::once(("all".to_string(), "All Indexers".to_string()))
                                .chain(indexer_options.get().into_iter().map(|n| (n.clone(), n)))
                                .collect()
                        }),
                    ),
                    k::show_if(
                        Box::new(move || {
                            !search_q.get().is_empty() || indexer_filter.get() != "all"
                        }),
                        Box::new(move || {
                            k::btn(
                                "btn xs",
                                "Clear",
                                Box::new(move || {
                                    search_q.set(String::new());
                                    indexer_filter.set("all".to_string());
                                }),
                            )
                        }),
                    ),
                    k::dyn_v(Box::new(move || {
                        k::span("badge mono", format!("{} total", active_list.get().len()))
                    })),
                ],
            ),
        ],
    );

    let card_body = k::dyn_v(Box::new(move || {
        let is_blocklist = mode.get() == "blocklist";
        let raw = active_list.get();
        if raw.is_empty() {
            return sk::empty_state("No entries recorded", "");
        }
        let q = search_q.get().trim().to_ascii_lowercase();
        let idx_sel = indexer_filter.get();
        let filtered: Vec<Value> = raw
            .into_iter()
            .filter(|it| {
                let title = s_field(it, &["release_title", "source_title", "title"]);
                let raw_id = s_field(it, &["indexer_id", "indexer"]);
                let raw_name = s_field(it, &["indexer_name"]);
                let raw_chan = s_field(it, &["indexer_channel"]);
                let (idx_name, idx_chan) = format_indexer_badge(raw_id, raw_name, raw_chan);
                if idx_sel != "all" && idx_name != idx_sel {
                    return false;
                }
                if q.is_empty() {
                    return true;
                }
                let outcome = s_field(it, &["outcome", "event_type", "status"]);
                let reason = s_field(it, &["reason", "message"]);
                title.to_ascii_lowercase().contains(&q)
                    || idx_name.to_ascii_lowercase().contains(&q)
                    || idx_chan.to_ascii_lowercase().contains(&q)
                    || raw_id.to_ascii_lowercase().contains(&q)
                    || outcome.to_ascii_lowercase().contains(&q)
                    || reason.to_ascii_lowercase().contains(&q)
            })
            .collect();

        if filtered.is_empty() {
            return sk::empty_state(
                "No entries match current filters",
                "Try clearing the search query or indexer filter.",
            );
        }

        let headers: &'static [&'static str] = if is_blocklist {
            &["Release", "Indexer", "Event / Reason", "Time", "Actions"]
        } else {
            &["Release", "Indexer", "Event / Reason", "Time"]
        };
        let rows: Vec<AnyView> = filtered
            .into_iter()
            .map(|it| {
                let title = s_field(&it, &["release_title", "source_title", "title"]).to_string();
                let (idx_name, idx_chan) = format_indexer_badge(
                    s_field(&it, &["indexer_id", "indexer"]),
                    s_field(&it, &["indexer_name"]),
                    s_field(&it, &["indexer_channel"]),
                );
                let outcome = s_field(&it, &["outcome", "event_type", "status"]);
                let reason = s_field(&it, &["reason", "message"]).to_string();
                let (ev_tone, ev_label) = history_outcome_badge(outcome, is_blocklist);
                let time_view = time_cell_view(s_field(&it, &["created_at", "grabbed_at", "date"]));
                let row_id = s_field(&it, &["id"]).to_string();

                let mut idx_kids = vec![sk::sensitive(idx_name)];
                if !idx_chan.is_empty() {
                    idx_kids.push(k::span("badge", idx_chan));
                }
                let mut ev_kids = vec![k::div("", vec![sk::status_badge(ev_tone, ev_label)])];
                if !reason.is_empty() {
                    ev_kids.push(k::div_text("field-hint", reason));
                }
                let mut cells = vec![
                    sk::td_v(
                        "",
                        sk::sensitive(if title.is_empty() {
                            "—".to_string()
                        } else {
                            title
                        }),
                    ),
                    sk::td_v("", sk::el_s("flex wrap", "gap:6px;", idx_kids)),
                    sk::td_v("", sk::el_s("stack", "gap:3px;", ev_kids)),
                    sk::td_v("", time_view),
                ];
                if is_blocklist {
                    let id_dis = row_id.clone();
                    let id_lbl = row_id.clone();
                    let id_clk = row_id;
                    cells.push(sk::td_v(
                        "",
                        hk::btn_busy_dis(
                            "btn xs danger",
                            "Remove",
                            "Removing...",
                            Box::new(move || removing_ids.with(|s| s.contains(&id_lbl))),
                            Box::new(move || {
                                id_dis.is_empty() || removing_ids.with(|s| s.contains(&id_dis))
                            }),
                            Box::new(move || {
                                let id = id_clk.clone();
                                if id.is_empty() {
                                    return;
                                }
                                removing_ids.update(|s| {
                                    s.insert(id.clone());
                                });
                                spawn_local(async move {
                                    let path =
                                        format!("/api/v1/activity/blocklist/{}", url_encode(&id));
                                    match api_req("DELETE", &path, None).await {
                                        Ok(_) => {
                                            app.toast("ok", "Removed entry from blocklist");
                                            app.trigger_refresh();
                                        }
                                        Err(e) => {
                                            app.toast(
                                                "danger",
                                                format!("Failed to remove blocklist entry: {e}"),
                                            );
                                        }
                                    }
                                    let _ = removing_ids.try_update(|s| {
                                        s.remove(&id);
                                    });
                                });
                            }),
                        ),
                    ));
                }
                sk::tr_cells(cells)
            })
            .collect();
        hk::table_raw(headers, "", rows)
    }));

    k::div("page-wrap", vec![toolbar, k::div("card", vec![card_body])])
}
