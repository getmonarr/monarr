use crate::api::{
    api_download_file, api_post_form, arr_field, b_field, cap_first_ascii, document_is_visible,
    f_field, fetch_qbit_instances, fmt_bytes, fmt_duration, fmt_fixed1, fmt_fixed2, fmt_speed,
    format_indexer_badge, format_local_time_parts, i_field, qbit_freshness_visual, qbit_vpn_visual,
    s_field, schedule_date_str, schedule_detail_str, short_iso_time, spawn_mutation, spawn_req_cb,
    spawn_req_res, url_encode, window,
};
use crate::components::dom as d;
use crate::components::icons::IconKind;
use crate::components::modals::ui_kit as k;
use crate::components::primitives::{calc_virtual_window, on_virtual_scroll};
use crate::components::verification;
use crate::json_lite::{json, Value};
use crate::shell::spawn_qbit_session_toggle;
use crate::state::{
    AppState, DetailTarget, ISearchTarget, ModuleStatus, PipelineTab, Route, SettingsTab,
    TransferFocus, TransferRemoveTarget,
};
use crate::views::qbit_drawers::{
    id_name_opts, render_create_torrent_modal, render_qbit_cats_drawer, render_qbit_fleet_drawer,
    render_whitelist_badges,
};
use crate::views::schedule::kit as sk;
use crate::views::settings_setup::set_kit as hk;
use leptos::prelude::*;
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;
use std::sync::Arc;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::{spawn_local, JsFuture};

mod boards;
mod columns;
mod connection;
mod filters;
mod grid;
mod metrics;
use metrics::{TransferRow, Verification};

mod crossseed;
pub(crate) mod inspection;
mod usenet_retry;
pub(crate) mod wall;

// The JSON route allows 12 MiB including base64 expansion and metadata.
const MAX_TORRENT_FILE_BYTES: usize = 9 * 1024 * 1024 - 64 * 1024;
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

    #[inline(never)]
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

    #[inline(never)]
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

    #[inline(never)]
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

    #[inline(never)]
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
                    class="drawer-panel wide transfer-inspector"
                    role="dialog"
                    aria-modal="true"
                    aria-label=aria_label
                    on:click=move |ev| ev.stop_propagation()
                >
                    <div class="drawer-head">
                        <div class="mw-0">{head_left}</div>
                        {head_right}
                    </div>
                    <div class="drawer-body">{body}</div>
                </aside>
            </div>
        }
        .into_any()
    }

    #[inline(never)]
    pub fn modal(
        card_cls: &'static str,
        aria_label: &'static str,
        on_close: Rc<dyn Fn()>,
        head_left: AnyView,
        body: Vec<AnyView>,
    ) -> AnyView {
        let close_button = on_close.clone();
        k::modal_shell(
            "backdrop",
            card_cls,
            aria_label.to_string(),
            Box::new(move || on_close()),
            vec![
                head_left,
                k::btn("btn sm", "Close", Box::new(move || close_button())),
            ],
            body,
            None,
        )
    }

    #[inline(never)]
    pub fn drop_zone(
        drag_over: RwSignal<bool>,
        on_drop_file: Box<dyn Fn(web_sys::File)>,
        kids: Vec<AnyView>,
    ) -> AnyView {
        view! {
            <div
                class="subbox stack g-8"
                style:border=move || {
                    if drag_over.get() {
                        "1px dashed var(--accent)"
                    } else {
                        "1px dashed var(--border)"
                    }
                }
                style:background=move || {
                    if drag_over.get() {
                        "var(--bg-elevated)"
                    } else {
                        ""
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

    #[inline(never)]
    pub fn card_head_sub(title: &'static str, sub: String, right: AnyView) -> AnyView {
        crate::components::dom::el2(
            "card-head",
            crate::components::dom::el2(
                "",
                k::div_text("card-title", title.to_string()),
                k::div_text("card-sub", sub),
            ),
            right,
        )
    }

    #[inline(never)]
    pub fn kv_line(
        key: &'static str,
        val_cls: &'static str,
        val_style: &'static str,
        val: String,
    ) -> AnyView {
        crate::components::dom::el2(
            "",
            k::span("kv-key", key.to_string()),
            hk::span_ex(val_cls, val_style, String::new(), val),
        )
    }
}

#[inline(never)]
fn norm_pct(raw: f64) -> f64 {
    (raw * if raw <= 1.0 { 100.0 } else { 1.0 }).clamp(0.0, 100.0)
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
        "attention" => needs_attention(t),
        "active" => t.dl > 0 || t.ul > 0,
        "downloading" => matches!(b, TransferBucket::Downloading | TransferBucket::StalledDl),
        "seeding" => b == TransferBucket::Seeding,
        "completed" => t.pct >= 100.,
        "idle_seed" => b == TransferBucket::Seeding && t.ul == 0,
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

// Match Home exactly. An idle seed (stalledUP) does not need attention.
fn needs_attention(t: &TransferRow) -> bool {
    t.state.eq_ignore_ascii_case("error") || t.client_state.eq_ignore_ascii_case("stalledDL")
}

fn transfer_status_visual(state: &str, client_state: &str) -> (&'static str, IconKind, String) {
    let st = state.to_ascii_lowercase();
    let cs = client_state.to_ascii_lowercase();
    match transfer_bucket(state, client_state) {
        TransferBucket::Error => {
            let lbl = if !client_state.is_empty() {
                client_state.to_string()
            } else {
                "error".to_string()
            };
            ("danger", IconKind::Alert, lbl)
        }
        TransferBucket::Checking => {
            if st.contains("meta") || cs.contains("metadl") {
                ("accent", IconKind::Search, "fetching metadata".to_string())
            } else {
                ("violet", IconKind::Refresh, "checking".to_string())
            }
        }
        TransferBucket::Queued => ("info", IconKind::Clock, "queued".to_string()),
        TransferBucket::StalledDl => ("warn", IconKind::Warn, "stalled".to_string()),
        TransferBucket::Seeding => {
            let idle = cs == "stalledup" || (st.contains("seed") && cs.contains("stall"));
            (
                "ok",
                IconKind::Check,
                if idle { "seeding (idle)" } else { "seeding" }.to_string(),
            )
        }
        TransferBucket::Downloading => ("accent", IconKind::Play, "downloading".to_string()),
        TransferBucket::Paused => {
            let is_paused = st.contains("pause")
                || st.contains("stop")
                || st.contains("complet")
                || cs.contains("paused")
                || cs.contains("stopped");
            (
                "info",
                if is_paused {
                    IconKind::Pause
                } else {
                    IconKind::Info
                },
                if is_paused {
                    "paused".to_string()
                } else {
                    state.to_string()
                },
            )
        }
    }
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
        ("all", "All"),
        ("attention", "Needs attention"),
        ("active", "Active"),
        ("downloading", "Downloading"),
        ("seeding", "Seeding"),
        ("idle_seed", "Idle seeding"),
        ("completed", "Completed"),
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

// ── Shared helpers (non-generic to avoid monomorphization/inlining bloat) ──

#[inline(never)]
fn str_or_dash(s: String) -> String {
    if s.is_empty() {
        "—".to_string()
    } else {
        s
    }
}

#[inline(never)]
fn split_csv(s: &str) -> Vec<String> {
    s.split(',')
        .map(|part| part.trim().to_string())
        .filter(|part| !part.is_empty())
        .collect()
}

#[inline(never)]
pub(super) fn transfer_ep(hash: &str, suffix: &str) -> String {
    crate::api::fmt_wrap("/api/v1/transfers/", &(url_encode(hash)), suffix)
}

#[inline(never)]
fn speed_pair_cell(dl: u64, ul: u64) -> AnyView {
    crate::components::dom::el2(
        "",
        k::div_text("", crate::api::fmt_pre("↓ ", &(fmt_speed(dl)))),
        k::div_text("field-hint", crate::api::fmt_pre("↑ ", &(fmt_speed(ul)))),
    )
}

#[inline(never)]
fn kv_item(key: &'static str, val_cls: &'static str, val: String) -> AnyView {
    crate::components::dom::el2(
        "kv-item",
        k::div_text("kv-key", key.to_string()),
        k::div_text(val_cls, val),
    )
}

#[inline(never)]
fn parse_sig_i64(sig: RwSignal<String>) -> Option<i64> {
    sig.get_untracked().trim().parse().ok()
}

#[inline(never)]
fn parse_sig_f64(sig: RwSignal<String>) -> Option<f64> {
    sig.get_untracked().trim().parse().ok()
}

#[inline(never)]
fn insert_opt_str(map: &mut crate::json_lite::Map, key: &str, sig: RwSignal<String>) {
    let val = sig.get_untracked().trim().to_string();
    if !val.is_empty() {
        map.insert(key.into(), json!(val));
    }
}

#[inline(never)]
fn insert_flag(map: &mut crate::json_lite::Map, key: &str, sig: RwSignal<bool>) {
    if sig.get_untracked() {
        map.insert(key.into(), json!(true));
    }
}

#[inline(never)]
fn fetch_arr_into(ep: String, keys: &'static [&'static str], target: RwSignal<Vec<Value>>) {
    spawn_req_res(
        "GET",
        ep,
        None,
        Box::new(move |res| {
            if let Ok(v) = res {
                let _ = target.try_set(arr_field(&v, keys).to_vec());
            }
        }),
    );
}

#[inline(never)]
fn all_set_opts(all_label: &'static str, items: Vec<String>) -> Vec<(String, String)> {
    std::iter::once(("all".to_string(), all_label.to_string()))
        .chain(items.into_iter().map(|s| (s.clone(), s)))
        .collect()
}

#[inline(never)]
fn cat_opts_from_values(blank_label: &'static str, cats: &[Value]) -> Vec<(String, String)> {
    let mut opts = vec![(String::new(), blank_label.to_string())];
    for c in cats {
        let nm = s_field(c, &["name"]).to_string();
        if !nm.is_empty() {
            opts.push((nm.clone(), nm));
        }
    }
    opts
}

#[inline(never)]
fn filter_select(
    aria: &'static str,
    sig: RwSignal<String>,
    scroll_top: RwSignal<f64>,
    opts: Box<dyn Fn() -> Vec<(String, String)> + Send + Sync>,
) -> AnyView {
    d::select_ex(
        "",
        "input-sm",
        aria,
        Box::new(move || sig.get()),
        Box::new(move |v| {
            sig.set(v);
            scroll_top.set(0.0);
        }),
        opts,
    )
}

#[inline(never)]
fn chip_filter_bar(
    items: Vec<(&'static str, &'static str, usize)>,
    sig: RwSignal<String>,
    scroll_top: Option<RwSignal<f64>>,
) -> AnyView {
    let btns = items
        .into_iter()
        .map(|(id, lbl, cnt)| {
            pk::btn_chip(
                Box::new(move || sig.get() == id),
                lbl,
                cnt,
                Box::new(move || {
                    sig.set(id.to_string());
                    if let Some(st) = scroll_top {
                        st.set(0.0);
                    }
                }),
            )
        })
        .collect();
    k::div("chip-bar", btns)
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn inline_action_bar(
    box_cls: &'static str,
    label: Option<&'static str>,
    placeholder: &'static str,
    input_cls: &'static str,
    sig: RwSignal<String>,
    btn_cls: &'static str,
    btn_lbl: &'static str,
    on_click: Box<dyn Fn()>,
) -> AnyView {
    let mut kids = Vec::new();
    if let Some(lbl) = label {
        kids.push(d::span_t("field-label", lbl.to_string()));
    }
    kids.push(d::input_aria(
        "text",
        input_cls,
        placeholder,
        label.unwrap_or(placeholder),
        sig,
        None,
    ));
    kids.push(k::btn(btn_cls, btn_lbl, on_click));
    d::el(box_cls, kids)
}

#[inline(never)]
fn row_edit_rm_btns(on_edit: Box<dyn Fn()>, on_rm: Box<dyn Fn()>) -> AnyView {
    crate::components::dom::el2(
        "flex g-4 shrink-0",
        k::btn("btn xs", "Edit", on_edit),
        k::btn("btn xs danger", "Remove", on_rm),
    )
}

#[inline(never)]
fn push_kv_if(
    paths: &mut Vec<AnyView>,
    key: &'static str,
    val_cls: &'static str,
    val_style: &'static str,
    val: String,
) {
    if !val.is_empty() {
        paths.push(pk::kv_line(key, val_cls, val_style, val));
    }
}

// ── Shared async action helpers (collapse duplicated Future state machines) ───

#[derive(Clone, Copy, PartialEq, Eq)]
enum QueueRead {
    Pending,
    Ready,
    Failed,
    Denied,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BadgeScope {
    Owned,
    Library,
}

impl BadgeScope {
    fn matches(self, key: &str) -> bool {
        !key.is_empty() && key.starts_with("lib-") == (self == Self::Library)
    }
}

#[derive(Clone, Copy, Default)]
struct BadgeRequests {
    pending: [Option<u32>; 2],
    library_after: f64,
}

#[derive(Clone, Copy)]
struct TransferFeed {
    rows: RwSignal<Vec<Arc<TransferRow>>>,
    read: RwSignal<QueueRead>,
    request: RwSignal<(u32, bool)>,
    badges: RwSignal<BadgeRequests>,
    active: Memo<(bool, bool, bool)>,
}

#[inline(never)]
fn fetch_transfers(app: AppState, feed: TransferFeed, force: bool) {
    let Some((seq, busy)) = feed.request.try_get_untracked() else {
        return;
    };
    if (busy && !force) || feed.active.get_untracked() == (false, false, false) {
        return;
    }
    let seq = seq.wrapping_add(1);
    feed.request.set((seq, true));
    if force && feed.read.get_untracked() != QueueRead::Ready {
        feed.read.set(QueueRead::Pending);
    }
    spawn_req_res(
        "GET",
        "/api/v1/transfers".to_string(),
        None,
        Box::new(move |res| {
            if feed.request.try_get_untracked() != Some((seq, true)) {
                return;
            }
            feed.request.set((seq, false));
            let v = match res {
                Ok(v)
                    if v.is_array()
                        || v.get("transfers").is_some_and(Value::is_array)
                        || v.get("items").is_some_and(Value::is_array) =>
                {
                    v
                }
                Err(e) if matches!(e.status, 401 | 403) => {
                    feed.badges.set(BadgeRequests::default());
                    feed.rows.set(Vec::new());
                    feed.read.set(QueueRead::Denied);
                    return;
                }
                _ => {
                    feed.read.set(QueueRead::Failed);
                    return;
                }
            };
            let mut items: Vec<Arc<TransferRow>> = arr_field(&v, &["transfers", "items"])
                .iter()
                .map(|row| Arc::new(TransferRow::from_value(row)))
                .collect();
            let mut dl = 0u64;
            let mut ul = 0u64;
            for t in &items {
                dl = dl.saturating_add(t.dl);
                ul = ul.saturating_add(t.ul);
            }
            let _ = app.dl_rate_bps.try_set(dl);
            let _ = app.ul_rate_bps.try_set(ul);
            // A speed-only refresh must not flash or discard a current badge.
            // The server changes the key when identity or eligibility changes.
            feed.rows.with_untracked(|old| {
                let proofs: HashMap<_, _> = old
                    .iter()
                    .filter(|r| !r.badge_key.is_empty())
                    .map(|r| (r.badge_key.as_str(), r.verification))
                    .collect();
                for row in &mut items {
                    if let Some(mark) = proofs.get(row.badge_key.as_str()) {
                        if row.verification != *mark {
                            Arc::make_mut(row).verification = *mark;
                        }
                    }
                }
            });
            feed.rows.set(items);
            feed.read.set(QueueRead::Ready);
            fetch_badges(feed, BadgeScope::Owned, force);
            fetch_badges(feed, BadgeScope::Library, force);
        }),
    );
}

// Keep the slow library scan independent of live import status. A request
// can outlive several polls, so merge only the keys it started with.
#[inline(never)]
fn fetch_badges(feed: TransferFeed, scope: BadgeScope, force: bool) {
    let mut requests = feed.badges.get_untracked();
    let index = scope as usize;
    if requests.pending[index].is_some()
        || (scope == BadgeScope::Library && !force && js_sys::Date::now() < requests.library_after)
    {
        return;
    }
    let mut marks: HashMap<_, _> = feed.rows.with_untracked(|rows| {
        rows.iter()
            .filter(|r| scope.matches(&r.badge_key))
            .map(|r| {
                let fallback = if r.tags.iter().any(|t| verification::is_tag(t)) {
                    Verification::TagOnly
                } else {
                    Verification::Unverified
                };
                (r.badge_key.clone(), fallback)
            })
            .collect()
    });
    if marks.is_empty() {
        return;
    }
    let path = match scope {
        BadgeScope::Owned => "/api/v1/transfers/badges?scope=owned",
        BadgeScope::Library => {
            requests.library_after = js_sys::Date::now() + 60_000.0;
            "/api/v1/transfers/badges?scope=library"
        }
    };
    let seq = feed.request.get_untracked().0;
    requests.pending[index] = Some(seq);
    feed.badges.set(requests);
    spawn_req_res(
        "GET",
        path.into(),
        None,
        Box::new(move |res| {
            if feed
                .badges
                .try_get_untracked()
                .and_then(|s| s.pending[index])
                != Some(seq)
            {
                return;
            }
            if matches!(&res, Err(e) if matches!(e.status, 401 | 403)) {
                feed.badges.set(BadgeRequests::default());
                feed.request.update(|r| *r = (r.0.wrapping_add(1), false));
                feed.rows.set(Vec::new());
                feed.read.set(QueueRead::Denied);
                return;
            }
            feed.badges.update(|s| s.pending[index] = None);
            let payload = res.unwrap_or(Value::Null);
            for badge in arr_field(&payload, &["badges"]) {
                if let Some(mark) = marks.get_mut(s_field(badge, &["badge_key"])) {
                    let result = Verification::from_value(badge);
                    if result != Verification::Unavailable {
                        *mark = result;
                    }
                }
            }
            feed.rows.update(|rows| {
                for row in rows {
                    if let Some(mark) = marks.get(row.badge_key.as_str()) {
                        if row.verification != *mark {
                            Arc::make_mut(row).verification = *mark;
                        }
                    }
                }
            });
        }),
    );
}

static INSPECT_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Replies the newest inspection still waits for.
static INSPECT_LEFT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// The two-second checks wait for the last one. A newer read drops the replies
/// of an older one, so a slow client would never show anything new.
fn inspecting() -> bool {
    INSPECT_LEFT.load(std::sync::atomic::Ordering::Relaxed) > 0
}

/// Count one reply. False when a newer inspection has replaced this one.
fn inspect_reply(seq: u64) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    let current = INSPECT_SEQ.load(Relaxed) == seq;
    if current {
        INSPECT_LEFT.fetch_sub(1, Relaxed);
    }
    current
}

#[inline(never)]
fn refresh_inspector(
    hash: String,
    inspected_hash: RwSignal<Option<String>>,
    inspect_data: RwSignal<Value>,
    inspect_diag: RwSignal<Value>,
) {
    let my_seq = INSPECT_SEQ
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        .wrapping_add(1);
    INSPECT_LEFT.store(2, std::sync::atomic::Ordering::Relaxed);
    let enc = url_encode(&hash);
    let h1 = hash.clone();
    spawn_req_res(
        "GET",
        crate::api::fmt_pre("/api/v1/transfers/", &(enc)),
        None,
        Box::new(move |res| {
            if inspect_reply(my_seq)
                && inspected_hash.try_get_untracked().flatten().as_deref() == Some(h1.as_str())
            {
                let value = inspection::checked_transfer(res, &h1, None);
                if inspect_data.with_untracked(|previous| *previous != value) {
                    inspect_data.set(value);
                }
            }
        }),
    );
    spawn_req_res(
        "GET",
        crate::api::fmt_wrap("/api/v1/transfers/", &(enc), "/diagnose"),
        None,
        Box::new(move |res| {
            if inspect_reply(my_seq)
                && inspected_hash.try_get_untracked().flatten().as_deref() == Some(hash.as_str())
            {
                let value = res.unwrap_or_else(|_| json!({"cause":"unavailable"}));
                if inspect_diag.with_untracked(|previous| *previous != value) {
                    inspect_diag.set(value);
                }
            }
        }),
    );
}

fn read_transfer_file(
    app: AppState,
    file: web_sys::File,
    torrent_b64: RwSignal<Option<String>>,
    torrent_filename: RwSignal<String>,
    torrent_reading: RwSignal<bool>,
) {
    let fname = file.name();
    if torrent_reading.get_untracked() {
        return;
    }
    torrent_b64.set(None);
    torrent_filename.set(String::new());
    let lower = fname.to_ascii_lowercase();
    if !lower.ends_with(".nzb") && !lower.ends_with(".torrent") {
        app.toast("warn", "Select a .torrent or .nzb file");
        return;
    }
    if lower.ends_with(".nzb") && file.size() > (8 * 1024 * 1024) as f64 {
        app.toast("warn", "NZB file exceeds the 8 MiB upload limit");
        return;
    }
    if (file.size() as usize) > MAX_TORRENT_FILE_BYTES {
        app.toast("warn", "Torrent file exceeds the upload limit");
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
                    app.toast("warn", "Selected file is empty");
                } else {
                    let _ = torrent_b64.try_set(Some(encode_base64(&bytes)));
                    let _ = torrent_filename.try_set(fname);
                }
            }
            Err(e) => {
                let _ = torrent_b64.try_set(None);
                let _ = torrent_filename.try_set(String::new());
                app.toast(
                    "danger",
                    crate::api::cat2("Failed to read file: ", &crate::api::js_err_msg(&e)),
                );
            }
        }
        let _ = torrent_reading.try_set(false);
    });
}

#[inline(never)]
fn run_batch_action(
    app: AppState,
    selected_hashes: Memo<Vec<String>>,
    batch_busy: RwSignal<bool>,
    instance_filter: RwSignal<String>,
    action: Value,
    ok_label: &'static str,
) {
    let hashes = selected_hashes.get_untracked();
    if hashes.is_empty() {
        return;
    }
    let inst = instance_filter.get_untracked();
    let mut body = json!({
        "hashes": hashes,
        "action": action,
        "dry_run": false
    });
    if inst != "all" && !inst.is_empty() {
        body["instance_id"] = json!(inst);
    }
    let cnt = hashes.len();
    spawn_req_cb(
        app,
        "POST",
        "/api/v1/transfers/batch".to_string(),
        Some(body),
        Some(batch_busy),
        "Batch action failed",
        Box::new(move |_| {
            app.toast(
                "ok",
                crate::api::sbuf!(
                    ok_label,
                    " (",
                    cnt,
                    if cnt == 1 {
                        " transfer)"
                    } else {
                        " transfers)"
                    }
                ),
            );
            app.trigger_refresh();
        }),
    );
}

fn fetch_qbit_categories(cats_sig: RwSignal<Vec<Value>>, inst: &str) {
    let q = if inst.is_empty() || inst == "all" {
        String::new()
    } else {
        crate::api::fmt_pre("?instance_id=", &(url_encode(inst)))
    };
    fetch_arr_into(
        crate::api::fmt_pre("/api/v1/transfers/categories", &(q)),
        &["categories"],
        cats_sig,
    );
}

#[inline(never)]
fn render_piece_states_bar(states: &[u8]) -> AnyView {
    if states.is_empty() {
        return d::empty();
    }
    let total = states.len();
    let have_cnt = states.iter().filter(|&&s| s == 2).count();
    let dl_cnt = states.iter().filter(|&&s| s == 1).count();
    let pct = (have_cnt as f64 / total as f64) * 100.0;
    let bins = total.min(64);
    let mut segs = Vec::with_capacity(bins);
    for b in 0..bins {
        let lo = (b * total) / bins;
        let hi = (((b + 1) * total) / bins).max(lo + 1).min(total);
        let slice = &states[lo..hi];
        let any_dl = slice.contains(&1);
        let all_have = slice.iter().all(|&s| s == 2);
        let any_have = slice.contains(&2);
        let cls = if any_dl {
            "piece-seg dl"
        } else if all_have {
            "piece-seg have"
        } else if any_have {
            "piece-seg part"
        } else {
            "piece-seg miss"
        };
        segs.push(d::el(cls, Vec::new()));
    }
    crate::components::dom::el2(
        "subbox stack g-6",
        crate::components::dom::el2(
            "row",
            crate::components::dom::span_s("field-label", "Piece Availability Map"),
            d::span_t(
                "mono field-hint",
                crate::api::sbuf!(
                    have_cnt,
                    "/",
                    total,
                    " (",
                    fmt_fixed1(pct),
                    "%) · ",
                    dl_cnt,
                    " active"
                ),
            ),
        ),
        d::el("piece-bar", segs),
    )
}

#[inline(never)]
fn render_qbit_fleet_strip(
    app: AppState,
    instance_filter: RwSignal<String>,
    scroll_top: RwSignal<f64>,
) -> AnyView {
    let sess_busy = d::sig_bool(false);
    d::dyn_v_boxed(Box::new(move || {
        let insts = app.qbit_instances.get();
        if insts.is_empty() {
            return d::empty();
        }
        let sel = instance_filter.get();
        let mut kids = Vec::new();
        if insts.len() > 1 {
            let total_t: usize = insts
                .iter()
                .map(|i| i_field(i, &["torrent_count"]).max(0) as usize)
                .sum();
            let mut chips = vec![pk::btn_chip(
                Box::new(move || instance_filter.get() == "all"),
                "All Instances",
                total_t,
                Box::new(move || {
                    instance_filter.set("all".to_string());
                    scroll_top.set(0.0);
                }),
            )];
            for i in &insts {
                let id = s_field(i, &["instance_id"]).to_string();
                let dn = s_field(i, &["display_name"]).to_string();
                let cnt = i_field(i, &["torrent_count"]).max(0) as usize;
                let lbl = if dn.is_empty() {
                    crate::api::sbuf!(id, " (", cnt, ")")
                } else {
                    crate::api::sbuf!(dn, " (", cnt, ")")
                };
                let id_c = id.clone();
                let id_clk = id;
                chips.push(d::btn_dyn(
                    move || {
                        if instance_filter.get() == id_c {
                            "chip active"
                        } else {
                            "chip"
                        }
                    },
                    || false,
                    move || lbl.clone(),
                    move || {
                        instance_filter.set(id_clk.clone());
                        app.qbit_active_instance.set(id_clk.clone());
                        scroll_top.set(0.0);
                    },
                ));
            }
            kids.push(d::el("chip-bar", chips));
        }

        let target = if sel != "all" {
            insts.iter().find(|i| s_field(i, &["instance_id"]) == sel)
        } else {
            insts.first()
        };
        if let Some(inst) = target {
            let id = s_field(inst, &["instance_id"]).to_string();
            let reach = b_field(inst, &["reachable"]);
            if insts.len() > 1 {
                kids.push(d::strong_cls(
                    "sensitive-text",
                    s_field(inst, &["display_name", "instance_id"]).to_string(),
                ));
            }
            let fresh = inst.get("freshness").unwrap_or(&Value::Null);
            let ss = inst.get("server_state").unwrap_or(&Value::Null);
            let vpn = inst.get("vpn").unwrap_or(&Value::Null);
            let (f_tone, f_lbl) = qbit_freshness_visual(fresh, reach);
            let (v_tone, v_lbl) = qbit_vpn_visual(vpn);
            let free_b: u64 = if sel == "all" && insts.len() > 1 {
                insts
                    .iter()
                    .map(|x| {
                        x.get("server_state")
                            .map(|s| i_field(s, &["free_space_on_disk"]).max(0) as u64)
                            .unwrap_or(0)
                    })
                    .min()
                    .unwrap_or(0)
            } else {
                i_field(ss, &["free_space_on_disk"]).max(0) as u64
            };
            let disk_tone = if free_b == 0 {
                "info"
            } else if free_b < 10 * 1024 * 1024 * 1024 {
                "danger"
            } else if free_b < 50 * 1024 * 1024 * 1024 {
                "warn"
            } else {
                "ok"
            };
            let sess_dl = i_field(ss, &["dl_info_data"]).max(0) as u64;
            let sess_ul = i_field(ss, &["up_info_data"]).max(0) as u64;
            let g_ratio = s_field(ss, &["global_ratio"]);
            let inst_paused = crate::api::parse_session_paused(ss).unwrap_or_default();
            let id_open1 = id.clone();
            let id_open2 = id.clone();
            let id_speed = id.clone();
            let id_sess = id;

            kids.push(d::btn_kids(
                "qbit-fleet-btn",
                "Live qBittorrent sync/maindata freshness — click for Fleet Console".to_string(),
                "Sync Freshness".to_string(),
                Box::new(move || {
                    app.qbit_active_instance.set(id_open1.clone());
                    app.qbit_drawer_open.set(true);
                }),
                vec![d::badge_icon(
                    f_tone,
                    f_lbl,
                    if f_tone == "ok" {
                        IconKind::Check
                    } else if f_tone == "danger" {
                        IconKind::Alert
                    } else {
                        IconKind::Clock
                    },
                )],
            ));
            kids.push(d::btn_kids(
                "qbit-fleet-btn",
                "qBittorrent VPN interface & connectability — click to configure".to_string(),
                "VPN Status".to_string(),
                Box::new(move || {
                    app.qbit_active_instance.set(id_open2.clone());
                    app.qbit_drawer_open.set(true);
                }),
                vec![d::badge_icon(v_tone, v_lbl, IconKind::Shield)],
            ));
            if free_b > 0 {
                kids.push(d::status_badge(
                    disk_tone,
                    crate::api::fmt_pre("Free ", &(fmt_bytes(free_b))),
                ));
            }
            if sess_dl > 0 || sess_ul > 0 {
                let ratio_sfx = if g_ratio.is_empty() {
                    String::new()
                } else {
                    crate::api::fmt_pre(" · Ratio ", &(g_ratio))
                };
                kids.push(d::span_t(
                    "badge mono",
                    crate::api::sbuf!(
                        "Session ↓",
                        fmt_bytes(sess_dl),
                        " ↑",
                        fmt_bytes(sess_ul),
                        ratio_sfx
                    ),
                ));
            }
            if let Some(caps) = inst.get("capabilities") {
                let av = s_field(caps, &["app_version"]);
                if !av.is_empty() {
                    kids.push(d::span_t("badge mono", crate::api::fmt_pre("qBit ", &av)));
                    kids.extend(render_whitelist_badges(caps));
                }
            }
            if inst_paused {
                kids.push(d::badge_icon(
                    "warn",
                    "Session Paused".to_string(),
                    IconKind::Warn,
                ));
            }
            if inst
                .get("capabilities")
                .is_some_and(|caps| b_field(caps, &["supports_pause_session"]))
            {
                kids.push(d::btn_dis(
                    if inst_paused {
                        "btn xs primary"
                    } else {
                        "btn xs warning"
                    },
                    if inst_paused {
                        "Resume Session"
                    } else {
                        "Pause Session"
                    }
                    .to_string(),
                    sess_busy.get()
                        || !reach
                        || b_field(inst, &["read_only"])
                        || app
                            .status
                            .with(crate::views::settings_setup::runtime_locked),
                    move || {
                        spawn_qbit_session_toggle(app, id_sess.clone(), inst_paused, sess_busy);
                    },
                ));
            }
            kids.push(d::btn("btn xs", "Speed limits", move || {
                app.qbit_active_instance.set(id_speed.clone());
                app.modules_popover_open.set(false);
                app.display_popover_open.set(false);
                app.speed_popover_open.set(true);
            }));
        }
        d::el_role(
            "qbit-fleet-strip",
            "region",
            "qBittorrent Fleet Health and Telemetry".to_string(),
            false,
            kids,
        )
    }))
}

type InspectSignals = (RwSignal<Option<String>>, RwSignal<Value>, RwSignal<Value>);

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn spawn_transfer_control(
    app: AppState,
    hash: String,
    action: &'static str,
    ok_msg: String,
    err_prefix: Option<&'static str>,
    busy: Option<RwSignal<bool>>,
    refresh_list: Option<TransferFeed>,
    inspect_sigs: Option<InspectSignals>,
) {
    if let Some(b) = busy {
        b.set(true);
    }
    let path = crate::api::fmt_wrap("/api/v1/transfers/", &(url_encode(&hash)), "/control");
    spawn_req_res(
        "POST",
        path,
        Some(json!({ "action": action })),
        Box::new(move |res| {
            if let Some(b) = busy {
                let _ = b.try_set(false);
            }
            match res {
                Ok(_) => {
                    app.toast("ok", ok_msg);
                    if let Some(tr) = refresh_list {
                        fetch_transfers(app, tr, true);
                    } else {
                        app.trigger_refresh();
                    }
                    if let Some((ih, id, idiag)) = inspect_sigs {
                        refresh_inspector(hash, ih, id, idiag);
                    }
                }
                Err(e) => {
                    if let Some(pref) = err_prefix {
                        app.toast("danger", crate::api::sbuf!(pref, ": ", e));
                    } else {
                        app.toast("danger", e.to_string());
                    }
                }
            }
        }),
    );
}

#[inline(never)]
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
    let path = crate::api::fmt_wrap("/api/v1/transfers/", &(url_encode(&hash)), "/file-priority");
    spawn_req_res(
        "POST",
        path,
        Some(json!({ "file_ids": file_ids, "priority": prio })),
        Box::new(move |res| match res {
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
        }),
    );
}

#[inline(never)]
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
    spawn_req_cb(
        app,
        if use_patch { "PATCH" } else { "POST" },
        url,
        Some(body),
        None,
        err_prefix,
        Box::new(move |_| {
            app.toast("ok", ok_msg);
            refresh_inspector(hash, inspected_hash, inspect_data, inspect_diag);
            if trigger_global {
                app.trigger_refresh();
            }
        }),
    );
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn spawn_inspect_ep_cb(
    app: AppState,
    use_patch: bool,
    suffix: &'static str,
    body: Value,
    ok_msg: &'static str,
    err_prefix: &'static str,
    trigger_global: bool,
    hash: String,
    inspected_hash: RwSignal<Option<String>>,
    inspect_data: RwSignal<Value>,
    inspect_diag: RwSignal<Value>,
    on_ok: Option<Box<dyn FnOnce()>>,
) {
    let url = transfer_ep(&hash, suffix);
    spawn_req_cb(
        app,
        if use_patch { "PATCH" } else { "POST" },
        url,
        Some(body),
        None,
        err_prefix,
        Box::new(move |_| {
            if let Some(cb) = on_ok {
                cb();
            }
            app.toast("ok", ok_msg);
            refresh_inspector(hash, inspected_hash, inspect_data, inspect_diag);
            if trigger_global {
                app.trigger_refresh();
            }
        }),
    );
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn spawn_inspect_ep(
    app: AppState,
    use_patch: bool,
    suffix: &'static str,
    body: Value,
    ok_msg: &'static str,
    err_prefix: &'static str,
    trigger_global: bool,
    hash: String,
    inspected_hash: RwSignal<Option<String>>,
    inspect_data: RwSignal<Value>,
    inspect_diag: RwSignal<Value>,
) {
    spawn_inspect_ep_cb(
        app,
        use_patch,
        suffix,
        body,
        ok_msg,
        err_prefix,
        trigger_global,
        hash,
        inspected_hash,
        inspect_data,
        inspect_diag,
        None,
    );
}

#[derive(Clone, Copy)]
struct BatchTagCtx {
    app: AppState,
    batch_tag_in: RwSignal<String>,
    selected_hashes: Memo<Vec<String>>,
    batch_busy: RwSignal<bool>,
    instance_filter: RwSignal<String>,
}

#[inline(never)]
fn batch_tag_btn(
    ctx: BatchTagCtx,
    label: &'static str,
    action: &'static str,
    ok_msg: &'static str,
) -> AnyView {
    k::btn_dis(
        "btn xs",
        label,
        Box::new(move || ctx.batch_busy.get()),
        "",
        Box::new(move || {
            let tgs = split_csv(&ctx.batch_tag_in.get_untracked());
            if tgs.is_empty() {
                ctx.app.toast("warn", "Enter tag(s)");
                return;
            }
            run_batch_action(
                ctx.app,
                ctx.selected_hashes,
                ctx.batch_busy,
                ctx.instance_filter,
                json!({ "action": action, "tags": tgs }),
                ok_msg,
            );
        }),
    )
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn rename_path_btn(
    app: AppState,
    cls: &'static str,
    label: &'static str,
    empty_msg: &'static str,
    suffix: &'static str,
    ok_msg: &'static str,
    _err_prefix: &'static str,
    hash: String,
    rename_old_in: RwSignal<String>,
    rename_new_in: RwSignal<String>,
    _inspected_hash: RwSignal<Option<String>>,
    _inspect_data: RwSignal<Value>,
    _inspect_diag: RwSignal<Value>,
) -> AnyView {
    k::btn(
        cls,
        label,
        Box::new(move || {
            let old_p = rename_old_in.get_untracked().trim().to_string();
            let new_p = rename_new_in.get_untracked().trim().to_string();
            if old_p.is_empty() || new_p.is_empty() {
                app.toast("warn", empty_msg);
                return;
            }
            if old_p.contains("..")
                || new_p.contains("..")
                || old_p.contains('\0')
                || new_p.contains('\0')
            {
                app.toast("danger", "Paths cannot contain '..' or NUL bytes.");
                return;
            }
            app.danger_confirm.set(Some(crate::state::DangerConfirmReq {
                title: crate::api::fmt_suf(label, "?"),
                subtitle: crate::api::sbuf!(old_p, " → ", new_p),
                blast_summary: format!(
                    "Renames path inside live transfer {hash}. Verify downstream hardlinks and media paths before confirming."
                ),
                confirm_label: label.to_string(),
                ack_label: None,
                endpoint: transfer_ep(&hash, suffix),
                method: "POST".to_string(),
                payload: json!({ "old_path": old_p, "new_path": new_p }),
                on_done_msg: ok_msg.to_string(),
            }));
        }),
    )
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

pub(super) fn activity_nav(app: AppState) -> AnyView {
    use crate::state::RequestsTab;
    k::div(
        "subnav-bar",
        vec![k::dyn_v(Box::new(move || {
            let mut items = vec![
                (Route::Pipeline(PipelineTab::Transfers), "Transfers"),
                (Route::Requests(RequestsTab::Requests), "Requests"),
                (Route::Requests(RequestsTab::Issues), "Issues"),
                (Route::Pipeline(PipelineTab::Wanted), "Wanted & Subtitles"),
                (Route::Pipeline(PipelineTab::CrossSeed), "Cross-Seed"),
                (Route::Pipeline(PipelineTab::History), "History & Blocklist"),
                (Route::Globe, "Swarm globe"),
            ];
            if app.auth.get().is_admin
                && (app.module_active("swarm")
                    || app.route.get() == Route::Pipeline(PipelineTab::Swarm))
            {
                items.push((Route::Pipeline(PipelineTab::Swarm), "Mycelium"));
            }
            let picker = crate::shell::nav::section_picker(app, "Activity", &items);
            let buttons = items
                .into_iter()
                .map(|(target, label)| {
                    let current = target.clone();
                    d::subnav_tab(
                        Box::new(move || app.route.get() == current),
                        label,
                        Box::new(move || app.navigate(target.clone())),
                    )
                })
                .collect();
            d::el2(
                "section-options",
                picker,
                d::el_role(
                    "subnav-tabs",
                    "navigation",
                    "Activity sections".into(),
                    false,
                    buttons,
                ),
            )
        }))],
    )
}

fn unmount_swarm_host() {
    if let Ok(unmount) = js_sys::Reflect::get(&window(), &JsValue::from_str("monarrUnmountSwarm"))
        .and_then(|v| v.dyn_into::<js_sys::Function>())
    {
        let _ = unmount.call0(&JsValue::UNDEFINED);
    }
}

fn swarm_host(app: AppState) -> AnyView {
    let err = RwSignal::new(Option::<String>::None);
    let attempt = RwSignal::new(0u32);
    Effect::new(move |_| {
        let _ = attempt.get();
        if app.incognito.get() || !app.auth.get().is_admin || !app.module_active("swarm") {
            unmount_swarm_host();
            return;
        }
        err.set(None);
        spawn_local(async move {
            let call = js_sys::Reflect::get(&window(), &JsValue::from_str("monarrLoadSwarm"))
                .ok()
                .and_then(|v| v.dyn_into::<js_sys::Function>().ok());
            let Some(load) = call else {
                let _ = err.try_set(Some(
                    "Mycelium loader unavailable. Refresh the page.".to_string(),
                ));
                return;
            };
            let res = match load.call1(
                &JsValue::UNDEFINED,
                &JsValue::from_str("#monarr-swarm-root"),
            ) {
                Ok(p) => JsFuture::from(js_sys::Promise::resolve(&p)).await,
                Err(e) => Err(e),
            };
            if let Err(e) = res {
                let msg = e
                    .as_string()
                    .unwrap_or_else(|| "Failed to load Mycelium UI.".to_string());
                let _ = err.try_set(Some(msg));
            }
        });
    });
    on_cleanup(unmount_swarm_host);
    k::div(
        "page-wrap swarm-page",
        vec![k::dyn_v(Box::new(move || {
            if app.incognito.get() {
                return d::p_s("card field-hint","Mycelium names and file paths are hidden. Turn off Private mode to review or change private transfers.");
            }
            if !app.auth.get().is_admin {
                return d::p_s("card field-hint","Only an administrator can review private transfers, repair files or change sharing rules.");
            }
            let loading = app.modules.with(|m| m.is_empty());
            if loading {
                return d::p_s("field-hint", "Checking private transfers…");
            }
            if !app.module_active("swarm") {
                if !app.is_module_compiled("swarm") {
                    return sk::empty_state("Mycelium is unavailable",
                        "This installation does not include Mycelium, the optional private transfer client.");
                }
                return d::empty_state_actions("Mycelium is off",
                    "Mycelium shares files with people you invite. To turn it on, change the server configuration and restart Monarr. Setup shows the steps.",
                    vec![d::btn("btn primary", "Open Mycelium setup", move || app.open_modules("swarm"))]);
            }
            let host = leptos::html::div()
                .id("monarr-swarm-root")
                .attr("class", "swarm-host")
                .attr("role", "region")
                .attr("aria-label", "Monarr Mycelium")
                .child(d::p_s("field-hint", "Loading Monarr Mycelium…"))
                .into_any();
            let err_view = k::dyn_v(Box::new(move || {
                err.get().map_or_else(d::empty, |msg| {
                    d::el_role(
                        "banner danger",
                        "alert",
                        String::new(),
                        false,
                        vec![
                            d::span_t("f-1", msg),
                            d::btn("btn sm", "Retry", move || attempt.update(|n| *n += 1)),
                        ],
                    )
                })
            }));
            d::el2("", host, err_view)
        }))],
    )
}

#[component]
pub fn PipelineView(tab: Signal<PipelineTab>) -> impl IntoView {
    let app = expect_context::<AppState>();
    let cross_seed = Memo::new(move |_| {
        (!app.modules.with(Vec::is_empty)).then(|| {
            (
                app.is_module_compiled("cross-seed"),
                app.module_active("cross-seed"),
            )
        })
    });
    crate::components::dom::el2(
        "",
        activity_nav(app),
        k::dyn_v(Box::new(move || {
            match tab.get() {
            PipelineTab::Transfers => transfers_workspace(app),
            PipelineTab::Wanted => wanted_workspace(app),
            PipelineTab::CrossSeed => match cross_seed.get() {
                Some((_, true)) => crossseed_workspace(app),
                Some((true, false)) => d::el1("page-wrap", d::empty_state_actions(
                    "Cross-Seed is off",
                    "Cross-Seed checks whether you can share files you already have on another tracker. Review the requirements in Setup.",
                    vec![d::btn("btn primary", "Open Cross-Seed setup", move || app.open_modules("cross-seed"))])),
                Some((false, false)) => d::el1("page-wrap", sk::empty_state("Cross-Seed is unavailable", "This installation does not include Cross-Seed.")),
                None => d::p_s("page-wrap field-hint", "Checking Cross-Seed…"),
            },
            PipelineTab::History => history_workspace(app),
            PipelineTab::Swarm => swarm_host(app),
        }
        })),
    )
}

// ── Transfers Workspace ──────────────────────────────────────────────────────

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct TransferClients {
    qbit: bool,
    torrent: bool,
    external_torrent: bool,
    qbit_writable: bool,
    mycelium: bool,
    mycelium_live: bool,
    nzb: bool,
    online: bool,
    offline: bool,
    uncertain: bool,
}

impl TransferClients {
    fn mycelium_only(self) -> bool {
        self.torrent && !self.external_torrent
    }
}

// An empty transfer response can also mean that a client failed to list its
// queue. Check registration and client health separately from transfer counts.
fn transfer_clients(
    routing: &Value,
    fleet: &[Value],
    active: (bool, bool, bool),
    locked: bool,
    fleet_error: bool,
) -> TransferClients {
    let mut result = TransferClients::default();
    let Some(backends) = routing.get("registered_backends").and_then(Value::as_array) else {
        result.uncertain = true;
        return result;
    };
    for kind in backends.iter().filter_map(Value::as_str) {
        if !matches!(
            kind,
            "qbittorrent" | "transmission" | "usenet" | "monarr_swarm"
        ) {
            result.uncertain = true;
            continue;
        }
        let nzb = kind == "usenet";
        let swarm = kind == "monarr_swarm";
        if (nzb && !active.1) || (swarm && !active.2) || (!nzb && !swarm && !active.0) {
            continue;
        }
        let qbit = kind == "qbittorrent";
        result.qbit |= qbit;
        if qbit && fleet_error {
            result.uncertain = true;
        }
        let live = qbit && !fleet.is_empty() && !fleet_error;
        let clients = if live {
            fleet
        } else {
            arr_field(routing, &["clients"])
        };
        let mut seen = false;
        let mut writable = false;
        for c in clients {
            if !live && s_field(c, &["backend"]) != kind {
                continue;
            }
            seen = true;
            let online = b_field(c, &["reachable"])
                && c.pointer("/freshness/state").and_then(Value::as_str) != Some("offline");
            // A swarm-v1 response reports peer reachability. A probe timeout has no API version.
            let available = online || (swarm && s_field(c, &["api_version"]) == "swarm-v1");
            result.mycelium_live |= swarm && online;
            result.offline |= !available;
            result.online |= available;
            writable |= available && !b_field(c, &["read_only"]);
        }
        // Native Usenet and Mycelium can be registered without a client_version entry.
        if !seen && !nzb && !swarm {
            result.uncertain = true;
            continue;
        }
        result.online |= !seen;
        if !locked && (!seen || writable) {
            result.nzb |= nzb;
            result.torrent |= !nzb;
            result.external_torrent |= !nzb && !swarm;
            result.qbit_writable |= qbit;
            result.mycelium |= swarm;
        }
    }
    result
}

#[inline(never)]
fn pipeline_heading(title: &'static str, text: &'static str, actions: AnyView) -> AnyView {
    crate::components::dom::el2(
        "workspace-heading",
        crate::components::dom::el2(
            "",
            d::h2_cls("workspace-title", vec![d::text(title)]),
            d::p_t("workspace-description", text.to_string()),
        ),
        actions,
    )
}

#[inline(never)]
fn queue_notice(
    icon: IconKind,
    title: &'static str,
    detail: &'static str,
    actions: Vec<AnyView>,
) -> AnyView {
    crate::components::dom::el3(
        "card queue-notice",
        crate::components::dom::el1("queue-symbol", sk::icon(icon, 24)),
        d::el_role(
            "queue-copy",
            "status",
            String::new(),
            false,
            vec![
                d::h3_t("", title.to_string()),
                d::p_t("", detail.to_string()),
            ],
        ),
        d::el("queue-actions", actions),
    )
}

#[inline(never)]
fn render_transfer_name_cell(r: &TransferRow, multi_inst: bool) -> AnyView {
    let show_err_hint = !r.tracker_status.is_empty()
        && (r.client_state.to_ascii_lowercase().contains("stall")
            || r.state.to_ascii_lowercase().contains("err")
            || r.tracker_status.to_ascii_lowercase().contains("err")
            || r.tracker_status
                .to_ascii_lowercase()
                .contains("unregistered"));
    let tracker_line = if show_err_hint && !r.tracker.is_empty() {
        crate::api::sbuf!(r.tracker, " · ", r.tracker_status)
    } else if show_err_hint {
        r.tracker_status.clone()
    } else {
        r.tracker.clone()
    };
    let mut top = vec![hk::span_ex(
        "sensitive-text trunc",
        "font-weight:600;",
        String::new(),
        r.name.clone(),
    )];
    if r.is_private {
        top.push(d::span_kids_title(
            "badge violet",
            "Private tracker (BEP-27 locked)".to_string(),
            vec![
                sk::icon(IconKind::Shield, 11),
                crate::components::dom::span_s("", "Priv"),
            ],
        ));
    }
    let mut bot = Vec::new();
    bot.extend(r.verification.badge());
    bot.push(k::span(
        "badge info sensitive-text",
        metrics::cell_text(r, "category"),
    ));
    for tg in r
        .visible_tags()
        .filter(|tag| !tag.eq_ignore_ascii_case(&r.category))
        .take(2)
    {
        bot.push(k::span("badge sensitive-text", tg.into()));
    }
    if !r.instance_id.is_empty() && multi_inst {
        bot.push(k::span("badge mono sensitive-text", r.instance_id.clone()));
    }
    if !tracker_line.is_empty() {
        bot.push(k::span("field-hint sensitive-text trunc", tracker_line));
    }
    crate::components::dom::el2(
        "",
        sk::el_s("flex", "gap:6px;min-width:0;", top),
        k::div("flex wrap transfer-meta", bot),
    )
}

#[inline(never)]
fn render_transfer_state_cell(r: &TransferRow) -> AnyView {
    let app = expect_context::<AppState>();
    let (tone, icon, lbl) = transfer_status_visual(&r.state, &r.client_state);
    let tip = if app.incognito.get() {
        String::new()
    } else if r.tracker_status.is_empty() {
        crate::api::sbuf!("state=", r.state, " client_state=", r.client_state)
    } else {
        crate::api::sbuf!(r.client_state, " · ", r.tracker_status)
    };
    d::span_kids_title("", tip, vec![hk::badge_icon(tone, lbl, icon)])
}

#[inline(never)]
fn render_transfer_progress_cell(r: &TransferRow) -> AnyView {
    let eta = r
        .eta()
        .map(|secs| crate::api::sbuf!(" · ETA ", fmt_duration(secs)))
        .unwrap_or_default();
    let fill_cls = match transfer_bucket(&r.state, &r.client_state) {
        TransferBucket::Error => "progress-fill danger",
        TransferBucket::StalledDl => "progress-fill warn",
        TransferBucket::Seeding => "progress-fill ok",
        _ if r.pct >= 100.0 => "progress-fill ok",
        _ => "progress-fill",
    };
    crate::components::dom::el2(
        "",
        sk::div_ts(
            "mono",
            "font-size:12px;",
            crate::api::sbuf!(fmt_fixed1(r.pct), "%", eta),
        ),
        d::progress_track(fill_cls, r.pct),
    )
}

fn looks_like_magnet(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.len() > 8
        && trimmed
            .get(..8)
            .is_some_and(|s| s.eq_ignore_ascii_case("magnet:?"))
}

#[allow(clippy::too_many_arguments)]
fn render_add_transfer_modal(
    app: AppState,
    clients: Memo<TransferClients>,
    qbit_categories: RwSignal<Vec<Value>>,
    magnet_in: RwSignal<String>,
    cat_in: RwSignal<String>,
    paused_in: RwSignal<bool>,
    torrent_b64: RwSignal<Option<String>>,
    torrent_filename: RwSignal<String>,
    torrent_reading: RwSignal<bool>,
    drag_over: RwSignal<bool>,
) -> AnyView {
    let inst_in = d::sig_str("");
    let nzb_instance = d::sig_str("");
    let tags_in = d::sig_str("");
    let save_path_in = d::sig_str("");
    let auto_tmm_in = d::sig_bool(false);
    let skip_hash_in = d::sig_bool(false);
    let top_queue_in = d::sig_bool(false);
    let layout_in = d::sig_str("");
    let stop_cond_in = d::sig_str("");
    let use_dl_path_in = d::sig_bool(false);
    let dl_path_in = d::sig_str("");
    let rename_in = d::sig_str("");
    let dl_lim_in = d::sig_str("");
    let ul_lim_in = d::sig_str("");
    let ratio_in = d::sig_str("");
    let seed_mins_in = d::sig_str("");
    let inactive_mins_in = d::sig_str("");
    let share_mode_in = d::sig_str("");
    let share_act_in = d::sig_str("");
    let forced_in = d::sig_bool(false);
    let submitting = d::sig_bool(false);
    // Keep nested fields mounted during fleet polls. The clients memo tracks
    // write access separately from the names and IDs shown in this picker.
    let client_options = Memo::new(move |_| {
        app.qbit_instances.with(|fleet| {
            if fleet.len() <= 1 {
                return Vec::new();
            }
            id_name_opts(
                fleet,
                "Choose automatically",
                "instance_id",
                "display_name",
                true,
            )
        })
    });
    // A change in client health must never silently reroute a selected file.
    let destination = d::sig_str("");
    Effect::new(move |_| {
        if app.transfer_add_open.get() && destination.with_untracked(String::is_empty) {
            destination.set(
                if clients.get_untracked().mycelium_only() {
                    "mycelium"
                } else {
                    "auto"
                }
                .into(),
            );
        }
    });

    k::show_if(
        Box::new(move || app.transfer_add_open.get()),
        Box::new(move || {
            k::dyn_v(Box::new(move || {
                let client = clients.get();
                let (accept, hint) = match (client.torrent, client.nzb) {
                    (true, true) if client.mycelium_only() => (
                        ".torrent,.nzb,application/x-bittorrent,application/x-nzb",
                        "Choose a private Mycelium .torrent (up to 9,152 KiB) or an .nzb (up to 8 MiB).",
                    ),
                    (true, false) if client.mycelium_only() => (
                        ".torrent,application/x-bittorrent",
                        "Choose a private hybrid .torrent made for Mycelium (up to 9,152 KiB).",
                    ),
                    (true, true) => (
                        ".torrent,.nzb,application/x-bittorrent,application/x-nzb",
                        "Choose or drop a .torrent or .nzb file. NZB limit is 8 MiB.",
                    ),
                    (true, false) => (
                        ".torrent,application/x-bittorrent",
                        "Choose or drop a .torrent file.",
                    ),
                    (false, true) => (
                        ".nzb,application/x-nzb",
                        "Choose or drop an .nzb file up to 8 MiB.",
                    ),
                    _ => {
                        return pk::modal(
                            "modal-card",
                            "Add transfer",
                            Rc::new(move || app.transfer_add_open.set(false)),
                            crate::components::dom::h3_s("", "Adding transfers is unavailable"),
                            vec![
                                d::p_s("", "Check your download clients and write permissions in Setup."),
                                d::btn("btn primary", "Open setup", move || {
                                    app.transfer_add_open.set(false);
                                    app.navigate(Route::Settings(SettingsTab::Setup));
                                }),
                            ],
                        )
                    }
                };
                let filename = torrent_filename.get();
                let mut body = Vec::new();
                body.push(pk::drop_zone(
                    drag_over,
                    Box::new(move |file| {
                        if submitting.get_untracked() {
                            return;
                        }
                        read_transfer_file(
                            app,
                            file,
                            torrent_b64,
                            torrent_filename,
                            torrent_reading,
                        );
                    }),
                    vec![
                        if filename.is_empty() {
                            d::file_input(
                                "Transfer file",
                                accept,
                                Box::new(move || torrent_reading.get() || submitting.get()),
                                Box::new(move |input, file| {
                                    input.set_value("");
                                    read_transfer_file(
                                        app,
                                        file,
                                        torrent_b64,
                                        torrent_filename,
                                        torrent_reading,
                                    );
                                }),
                            )
                        } else {
                            d::span_s("field-label", "Selected file")
                        },
                        crate::components::dom::el1(
                            "field-hint",
                            k::dyn_v(Box::new(move || {
                                let msg = if torrent_reading.get() {
                                    "Reading file…".to_string()
                                } else if !torrent_filename.get().is_empty() {
                                    torrent_filename.get()
                                } else {
                                    hint.to_string()
                                };
                                let cls = if !torrent_filename.get().is_empty()
                                    && !torrent_reading.get()
                                {
                                    "sensitive-text brk-word"
                                } else {
                                    ""
                                };
                                k::span(cls, msg)
                            })),
                        ),
                        k::show_if(
                            Box::new(move || torrent_b64.with(Option::is_some)),
                            Box::new(move || {
                                k::btn_dis(
                                    "btn xs",
                                    "Clear file",
                                    Box::new(move || submitting.get()),
                                    "",
                                    Box::new(move || {
                                        torrent_b64.set(None);
                                        torrent_filename.set(String::new());
                                    }),
                                )
                            }),
                        ),
                    ],
                ));
                let nzb = (filename.is_empty() && !client.torrent)
                    || filename.to_ascii_lowercase().ends_with(".nzb");
                let selected = destination.get();
                let mycelium = !nzb && selected == "mycelium";
                let supported = if nzb {
                    client.nzb
                } else if mycelium {
                    client.mycelium
                } else {
                    selected == "auto" && client.external_torrent
                };
                let stage_only = mycelium && !client.mycelium_live;
                if !nzb && ((client.mycelium && client.external_torrent) || !supported) {
                    body.push(d::field_select(
                        "Torrent destination",
                        destination,
                        &[
                            ("auto", "Use tracker routing rules"),
                            ("mycelium", "Private Mycelium torrent"),
                        ],
                    ));
                }
                if !supported {
                    body.push(d::p_s("banner warn", if nzb {
                        "No Usenet client can accept this NZB. Clear the file or check Setup."
                    } else {
                        "This destination can’t accept the torrent. Change destination or clear the file."
                    }));
                } else if nzb {
                    body.push(d::details_box(
                        "subbox",
                        "",
                        d::text("Usenet client, category and tags"),
                        vec![d::el(
                            "stack g-8 mt-10",
                            vec![
                                d::field_input("Usenet client ID", "Default client", nzb_instance),
                                d::field_input("Category", "Optional, e.g. tv", cat_in),
                                d::field_input("Tags (comma-separated)", "Optional", tags_in),
                            ],
                        )],
                    ));
                    body.push(k::check("Start paused", paused_in));
                } else if mycelium {
                    body.push(d::p_s("field-hint", "Mycelium saves each private hybrid .torrent in a separate folder in its seed storage."));
                    if stage_only {
                        body.push(d::p_s(
                            "banner warn",
                            "Peer connection unavailable. Save paused, then resume when connected.",
                        ));
                    } else {
                        body.push(k::check("Start paused", paused_in));
                    }
                } else {
                    if filename.is_empty() {
                        body.push(d::field_input(
                            "Or paste a magnet link",
                            "magnet:?xt=urn:btih:...",
                            magnet_in,
                        ));
                        body.push(d::show_if(
                            move || {
                                magnet_in.with(|s| !s.trim().is_empty() && !looks_like_magnet(s))
                            },
                            || d::p_s("field-hint", "Paste the full link, starting with magnet:?"),
                        ));
                    }

                    let mut options = Vec::new();
                    let choose_client =
                        client.qbit_writable && client_options.with(|opts| !opts.is_empty());
                    if choose_client {
                        options.push(d::label_field(
                            "",
                            "qBittorrent client",
                            d::select_sig("", client_options.get(), inst_in),
                        ));
                    }

                    let live_cats = qbit_categories.get();
                    if client.qbit_writable && !live_cats.is_empty() {
                        let c_opts =
                            cat_opts_from_values("No category or enter one below", &live_cats);
                        options.push(d::label_field(
                            "",
                            "Existing category",
                            d::select_ex(
                                "",
                                "",
                                "Category",
                                Box::new(move || cat_in.get()),
                                Box::new(move |v| cat_in.set(v)),
                                Box::new(move || c_opts.clone()),
                            ),
                        ));
                    }
                    options.push(crate::components::dom::el2(
                        "two-col",
                        d::field_input(
                            if live_cats.is_empty() {
                                "Category"
                            } else {
                                "Category name"
                            },
                            "Optional, e.g. tv",
                            cat_in,
                        ),
                        d::field_input(
                            "Tags (comma-separated)",
                            "Optional, e.g. family, weekend",
                            tags_in,
                        ),
                    ));
                    options.push(d::field_input(
                        "Save folder",
                        "Client’s default folder",
                        save_path_in,
                    ));
                    body.push(d::details_box_open(
                        "subbox",
                        "",
                        [inst_in, cat_in, tags_in, save_path_in]
                            .iter()
                            .any(|s| s.with_untracked(|v| !v.trim().is_empty())),
                        d::text(if choose_client {
                            "Client, folder, category and tags"
                        } else {
                            "Folder, category and tags"
                        }),
                        vec![d::el("stack g-8 mt-10", options)],
                    ));
                    body.push(k::check("Start paused", paused_in));
                    if client.qbit_writable {
                        body.push(d::details_box(
                            "subbox",
                            "",
                            d::text("Advanced qBittorrent options"),
                            vec![d::el(
                                "stack g-8 mt-10",
                                vec![
                                    k::check("Force start", forced_in),
                                    k::check("Manage folders automatically", auto_tmm_in),
                                    k::check(
                                        "Skip file verification (trusted existing files only)",
                                        skip_hash_in,
                                    ),
                                    k::check("Add to top of queue", top_queue_in),
                                    crate::components::dom::el2(
                                        "two-col",
                                        d::field_select(
                                            "Content Layout",
                                            layout_in,
                                            &[
                                                ("", "Client Default"),
                                                ("Original", "Original"),
                                                ("Subfolder", "Create Subfolder"),
                                                ("NoSubfolder", "Don't Create Subfolder"),
                                            ],
                                        ),
                                        d::field_select(
                                            "Stop Condition",
                                            stop_cond_in,
                                            &[
                                                ("", "None"),
                                                ("MetadataReceived", "Metadata Received"),
                                                ("FilesChecked", "Files Checked"),
                                            ],
                                        ),
                                    ),
                                    d::field_input("Rename Torrent (optional)", "", rename_in),
                                    k::check("Use Incomplete / Download Path", use_dl_path_in),
                                    d::show_if_boxed(
                                        Box::new(move || use_dl_path_in.get()),
                                        Box::new(move || {
                                            d::field_input(
                                                "Download Path",
                                                "/downloads/incomplete",
                                                dl_path_in,
                                            )
                                        }),
                                    ),
                                    d::el(
                                        "two-col",
                                        vec![
                                            d::num_field(
                                                "DL Limit (KiB/s)",
                                                "0",
                                                "",
                                                "Unlimited",
                                                dl_lim_in,
                                            ),
                                            d::num_field(
                                                "UL Limit (KiB/s)",
                                                "0",
                                                "",
                                                "Unlimited",
                                                ul_lim_in,
                                            ),
                                            d::num_field(
                                                "Ratio Limit",
                                                "",
                                                "0.1",
                                                "Default",
                                                ratio_in,
                                            ),
                                            d::num_field(
                                                "Seed Time (mins)",
                                                "",
                                                "",
                                                "Default",
                                                seed_mins_in,
                                            ),
                                            d::num_field(
                                                "Inactive Limit (mins)",
                                                "",
                                                "",
                                                "Default",
                                                inactive_mins_in,
                                            ),
                                            d::field_select(
                                                "Share Limits Mode (qBit 5.3+)",
                                                share_mode_in,
                                                &[
                                                    ("", "Client Default"),
                                                    ("Default", "Default"),
                                                    ("MatchAny", "Match Any"),
                                                    ("MatchAll", "Match All"),
                                                ],
                                            ),
                                            d::field_select(
                                                "Share Limit Action (qBit 5+)",
                                                share_act_in,
                                                &[
                                                    ("", "Client Default"),
                                                    ("Default", "Default"),
                                                    ("Stop", "Stop / Pause"),
                                                    ("EnableSuperSeeding", "Enable Super-Seeding"),
                                                ],
                                            ),
                                        ],
                                    ),
                                ],
                            )],
                        ));
                    }
                }
                let qbit = !mycelium && !nzb && client.qbit_writable;
                let conflict = move || qbit && forced_in.get() && paused_in.get();
                if supported && !stage_only {
                    body.push(k::dyn_v(Box::new(move || {
                        if conflict() {
                            return d::p_s(
                                "banner warn",
                                "Turn off Force start or clear Start paused before adding.",
                            );
                        }
                        let dest = if nzb {
                            "Usenet download folder"
                        } else if mycelium {
                            "Mycelium seed storage"
                        } else if qbit && auto_tmm_in.get() {
                            "Client-managed folder"
                        } else if save_path_in.with(|p| p.trim().is_empty()) {
                            "Client’s default download folder"
                        } else {
                            "Custom save folder"
                        };
                        let when = if paused_in.get() {
                            "Waits for you to resume"
                        } else {
                            "Starts when the client is ready"
                        };
                        d::p_t("field-hint", format!("{dest} · {when}"))
                    })));
                }
                body.push(d::btn_dyn(
                    || "btn primary",
                    move || {
                        !supported
                            || submitting.get() || conflict()
                            || torrent_reading.get()
                            || (torrent_b64.with(Option::is_none)
                                && (nzb || mycelium || !magnet_in.with(|s| looks_like_magnet(s))))
                    },
                    move || {
                        if submitting.get() {
                            "Adding…"
                        } else if stage_only {
                            "Save for later"
                        } else if mycelium {
                            "Add to Mycelium"
                        } else if nzb {
                            "Add NZB"
                        } else {
                            "Add transfer"
                        }.into()
                    },
                    move || {
                        if !supported || submitting.get_untracked() || untrack(conflict)
                            || clients.get_untracked() != client || destination.get_untracked() != selected
                            || torrent_reading.get_untracked() {
                            return;
                        }
                        let b64 = torrent_b64.get_untracked();
                        let m = magnet_in.get_untracked();
                        let m_trim = m.trim();
                        let mut req_body = crate::json_lite::Map::new();
                        if let Some(encoded) = b64.filter(|s| !s.is_empty()) {
                            let field = if nzb { "nzb_base64" } else { "torrent_base64" };
                            req_body.insert(field.to_string(), Value::String(encoded));
                        } else if !mycelium && !nzb && looks_like_magnet(m_trim) {
                            req_body
                                .insert("magnet".to_string(), Value::String(m_trim.to_string()));
                        } else {
                            return;
                        }
                        if mycelium {
                            // Never send hidden options from another route or a previous selection.
                            req_body.insert("instance_id".into(), json!("monarr_swarm"));
                            req_body.insert(
                                "paused".into(),
                                json!(stage_only || paused_in.get_untracked()),
                            );
                        } else {
                            insert_opt_str(&mut req_body, "category", cat_in);
                            let tgs = split_csv(&tags_in.get_untracked());
                            if !tgs.is_empty() {
                                req_body.insert("tags".into(), json!(tgs));
                            }
                            if nzb || qbit {
                                insert_opt_str(&mut req_body, "instance_id", if nzb { nzb_instance } else { inst_in });
                            }
                            insert_flag(&mut req_body, "paused", paused_in);
                        }
                        if !nzb && !mycelium {
                            insert_opt_str(&mut req_body, "save_path", save_path_in);
                        }
                        if qbit {
                            insert_flag(&mut req_body, "forced", forced_in);
                            insert_flag(&mut req_body, "auto_tmm", auto_tmm_in);
                            insert_flag(&mut req_body, "skip_hash_check", skip_hash_in);
                            insert_flag(&mut req_body, "add_to_top_of_queue", top_queue_in);
                            insert_opt_str(&mut req_body, "content_layout", layout_in);
                            insert_opt_str(&mut req_body, "stop_condition", stop_cond_in);
                            if use_dl_path_in.get_untracked() {
                                req_body.insert("use_download_path".into(), json!(true));
                                insert_opt_str(&mut req_body, "download_path", dl_path_in);
                            }
                            insert_opt_str(&mut req_body, "rename", rename_in);
                            if let Some(v) = parse_sig_i64(dl_lim_in).filter(|&v| v > 0) {
                                req_body
                                    .insert("dl_limit_bps".into(), json!(v.saturating_mul(1024)));
                            }
                            if let Some(v) = parse_sig_i64(ul_lim_in).filter(|&v| v > 0) {
                                req_body
                                    .insert("up_limit_bps".into(), json!(v.saturating_mul(1024)));
                            }
                            if let Some(v) = parse_sig_f64(ratio_in) {
                                req_body.insert("ratio_limit".into(), json!(v));
                            }
                            if let Some(v) = parse_sig_i64(seed_mins_in) {
                                req_body.insert("seeding_time_limit_mins".into(), json!(v));
                            }
                            if let Some(v) = parse_sig_i64(inactive_mins_in) {
                                req_body
                                    .insert("inactive_seeding_time_limit_mins".into(), json!(v));
                            }
                            insert_opt_str(&mut req_body, "share_limits_mode", share_mode_in);
                            insert_opt_str(&mut req_body, "share_limit_action", share_act_in);
                        }
                        submitting.set(true);
                        spawn_req_res(
                            "POST",
                            "/api/v1/transfers".to_string(),
                            Some(Value::Object(req_body)),
                            Box::new(move |res| {
                                let _ = submitting.try_set(false);
                                match res {
                                Ok(_) => {
                                    app.transfer_add_open.set(false);
                                    // A new transfer must never inherit a different transfer's
                                    // destination, labels, limits or verification overrides.
                                    for field in [
                                        destination, magnet_in, inst_in, nzb_instance, cat_in, tags_in,
                                        save_path_in, layout_in, stop_cond_in, dl_path_in, rename_in,
                                        dl_lim_in, ul_lim_in, ratio_in, seed_mins_in, inactive_mins_in,
                                        share_mode_in, share_act_in,
                                    ] {
                                        let _ = field.try_set(String::new());
                                    }
                                    for flag in [paused_in, forced_in, auto_tmm_in, skip_hash_in,
                                        top_queue_in, use_dl_path_in, drag_over] {
                                        let _ = flag.try_set(false);
                                    }
                                    let _ = torrent_b64.try_set(None);
                                    let _ = torrent_filename.try_set(String::new());
                                    app.toast(
                                        "ok",
                                        if stage_only {
                                            "Saved locally. Transfer paused."
                                        } else {
                                            "Transfer added"
                                        },
                                    );
                                    app.trigger_refresh();
                                }
                                Err(e) => app.toast("danger", format!("Couldn’t confirm the transfer. Check the queue before retrying. {e}")),
                            }}),
                        );
                    },
                ));

                pk::modal(
                    "modal-card",
                    "Add transfer",
                    Rc::new(move || app.transfer_add_open.set(false)),
                    crate::components::dom::h3_s("", "Add transfer"),
                    body,
                )
            }))
        }),
    )
}

fn focused_position(rows: &[Arc<TransferRow>], key: &str) -> Option<usize> {
    rows.iter().position(|row| row.key == key)
}

// A filtered-out transfer must never be silently included in a batch.
fn visible_targets(rows: &[Arc<TransferRow>], selection: &BTreeSet<String>) -> Vec<String> {
    rows.iter()
        .filter(|row| selection.contains(&row.key))
        .map(|row| row.hash.clone())
        .collect()
}

fn transfers_workspace(app: AppState) -> AnyView {
    let transfers = RwSignal::new(Vec::<Arc<TransferRow>>::new());
    let active = Memo::new(move |_| {
        (
            app.module_active("bt-external"),
            app.module_active("usenet"),
            app.module_active("swarm"),
        )
    });
    let feed = TransferFeed {
        rows: transfers,
        read: RwSignal::new(QueueRead::Pending),
        request: RwSignal::new((0, false)),
        badges: RwSignal::new(BadgeRequests::default()),
        active,
    };
    let routing = hk::sig_null();
    let route_seq = RwSignal::new(0u32);
    let load_clients = move || {
        let seq = route_seq.get_untracked().wrapping_add(1);
        route_seq.set(seq);
        spawn_req_res(
            "GET",
            "/api/v1/transfers/routing".into(),
            None,
            Box::new(move |result| {
                if route_seq.try_get_untracked() == Some(seq) {
                    routing.set(result.unwrap_or(Value::Bool(false)));
                }
            }),
        );
    };
    let clients = Memo::new(move |_| {
        let locked = app.status.with(|st| {
            [
                "runtime_mutations_locked",
                "mutations_locked",
                "shadow_read_only",
                "read_only",
            ]
            .iter()
            .any(|key| st.get(*key).and_then(Value::as_bool) == Some(true))
        });
        routing.with(|routes| {
            app.qbit_instances.with(|fleet| {
                transfer_clients(
                    routes,
                    fleet,
                    active.get(),
                    locked,
                    app.qbit_fleet_error.with(Option::is_some),
                )
            })
        })
    });
    let search_raw = hk::sig_str("");
    let search_debounced = hk::sig_str("");
    let search_seq = crate::components::dom::sig_u64(0);
    let filters = filters::Filters::new();
    let instance_filter = hk::sig_str("all");
    let backend_filter = hk::sig_str("all");
    let remembered =
        if app.transfer_focus.with_untracked(Option::is_none) && !app.incognito.get_untracked() {
            app.transfer_view.get_untracked()
        } else {
            None
        };
    let controls = [
        search_raw,
        filters.state,
        filters.category,
        filters.tag,
        filters.tracker,
        backend_filter,
        instance_filter,
    ];
    if let Some(saved) = &remembered {
        for (field, value) in controls.iter().zip(&saved.filters) {
            field.set(value.clone());
        }
        search_debounced.set(search_raw.get_untracked());
    }
    let qbit_categories = hk::sig_vals();
    let batch_cat_in = hk::sig_str("");
    let batch_tag_in = hk::sig_str("");
    let batch_lim_open = hk::sig_bool(false);
    let batch_dl_kib = hk::sig_str("");
    let batch_ul_kib = hk::sig_str("");
    let batch_ratio = hk::sig_str("");
    let batch_seed_mins = hk::sig_str("");
    let batch_share_mode = hk::sig_str("");
    let viewport = || {
        let w = window();
        let width = w
            .inner_width()
            .ok()
            .and_then(|v| v.as_f64())
            .unwrap_or(1024.);
        let height = w
            .inner_height()
            .ok()
            .and_then(|v| v.as_f64())
            .unwrap_or(720.);
        (width <= 900., width, height)
    };
    let (small, width, height) = viewport();
    let cards = RwSignal::new(small);
    let viewport_width = RwSignal::new(width);
    let viewport_height = RwSignal::new(height);
    let resize = window_event_listener(leptos::ev::resize, move |_| {
        let (small, width, height) = viewport();
        if small != cards.get_untracked() {
            cards.set(small);
        }
        viewport_width.set(width);
        viewport_height.set(height);
    });
    on_cleanup(move || resize.remove());
    let layout = columns::Layout::new(cards, app.density.get_untracked() == "compact");
    let scroll_top = RwSignal::new(remembered.map_or(0.0, |v| v.top));
    on_cleanup(move || {
        if app.current_session() && !app.incognito.get_untracked() {
            app.transfer_view.set(Some(crate::state::TransferView {
                filters: controls.map(|signal| signal.get_untracked()),
                top: scroll_top.get_untracked(),
            }));
        }
    });
    let selection = crate::components::dom::sig_set_str();
    let focused_key = crate::components::dom::sig_opt_str();
    let batch_busy = hk::sig_bool(false);

    let inspector = inspection::Inspector::new(inspection::PeerRequests::new(app, None));
    let arrange = boards::arrangement();
    let boards = boards::Boards {
        app,
        arrange,
        rows: transfers,
        inspector,
    };
    let inspected_hash = inspector.hash;
    let inspect_data = inspector.data;
    let inspect_diag = inspector.diag;

    // Add Transfer modal signals
    let magnet_in = hk::sig_str("");
    let cat_in = hk::sig_str("");
    let paused_in = hk::sig_bool(false);
    let torrent_b64 = crate::components::dom::sig_opt_str();
    let torrent_filename = hk::sig_str("");
    let torrent_reading = hk::sig_bool(false);
    let drag_over = hk::sig_bool(false);

    // A module change invalidates old responses and pending selections.
    let previous = RwSignal::new((false, false, false));
    k::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        let enabled = active.get();
        if enabled != previous.get_untracked() {
            let first = previous.get_untracked() == (false, false, false);
            previous.set(enabled);
            route_seq.update(|n| *n = n.wrapping_add(1));
            feed.request.update(|r| *r = (r.0.wrapping_add(1), false));
            feed.badges.set(BadgeRequests::default());
            routing.set(Value::Null);
            feed.read.set(QueueRead::Pending);
            transfers.set(Vec::new());
            selection.set(BTreeSet::new());
            inspected_hash.set(None);
            focused_key.set(None);
            if !first {
                instance_filter.set("all".into());
            }
            qbit_categories.set(Vec::new());
        }
        if enabled == (false, false, false) {
            return;
        }
        load_clients();
        fetch_transfers(app, feed, true);
        // The shell refreshes qBittorrent instances on the same trigger.
        if enabled.0 && app.qbit_instances.with_untracked(|fleet| !fleet.is_empty()) {
            fetch_qbit_categories(qbit_categories, &instance_filter.get_untracked());
        }
        if let Some(h) = inspected_hash.get_untracked() {
            refresh_inspector(h, inspected_hash, inspect_data, inspect_diag);
        }
    }));

    // Apply live /ws/events TransferDelta in-place for smooth zero-poll updates
    let last_delta_tick = RwSignal::new(app.transfer_delta_tick.get_untracked());
    k::effect(Box::new(move || {
        let tick = app.transfer_delta_tick.get();
        if tick == last_delta_tick.get_untracked() {
            return;
        }
        last_delta_tick.set(tick);
        if active.get_untracked() == (false, false, false)
            || feed.read.get_untracked() == QueueRead::Denied
        {
            return;
        }
        let ev = app.last_transfer_delta.get_untracked();
        if ev.is_null() {
            return;
        }
        let mut updated: HashMap<_, _> = arr_field(&ev, &["updated"])
            .iter()
            .map(TransferRow::from_value)
            .filter(|r| !r.hash.is_empty())
            .map(|r| (r.key.clone(), Arc::new(r)))
            .collect();
        let removed: BTreeSet<String> = arr_field(&ev, &["removed"])
            .iter()
            .filter_map(Value::as_str)
            .map(ToString::to_string)
            .collect();
        if updated.is_empty() && removed.is_empty() {
            return;
        }
        let client = s_field(&ev, &["instance_id"]);
        transfers.update(|list| {
            if !removed.is_empty() {
                list.retain(|r| r.instance_id != client || !removed.contains(&r.hash));
            }
            for slot in list.iter_mut() {
                if updated.is_empty() {
                    break;
                }
                if let Some(mut u) = updated.remove(&slot.key) {
                    if !u.badge_key.is_empty() && u.badge_key == slot.badge_key {
                        Arc::make_mut(&mut u).verification = slot.verification;
                    }
                    *slot = u;
                }
            }
            list.extend(updated.into_values());
        });
    }));

    // Close local inspector/popovers when global Escape fires
    let last_esc = RwSignal::new(app.escape_tick.get_untracked());
    k::effect(Box::new(move || {
        let cur = app.escape_tick.get();
        if cur != last_esc.get_untracked() {
            last_esc.set(cur);
            inspected_hash.set(None);
        }
    }));

    // 150ms debounced search (replaces prior timer/closure without cb.forget())
    {
        struct SearchDebounce {
            timer: Option<i32>,
            cb: Option<Closure<dyn FnMut()>>,
        }
        impl SearchDebounce {
            fn cancel(&mut self) {
                if let Some(id) = self.timer.take() {
                    window().clear_timeout_with_handle(id);
                }
                // Safe to drop here because this runs outside the closure itself.
                self.cb = None;
            }
        }
        let debounce_slot = StoredValue::new_local(SearchDebounce {
            timer: None,
            cb: None,
        });
        on_cleanup(move || {
            let _ = debounce_slot.try_update_value(SearchDebounce::cancel);
            debounce_slot.dispose();
        });
        k::effect(Box::new(move || {
            let val = search_raw.get();
            let seq = search_seq.get_untracked().wrapping_add(1);
            search_seq.set(seq);
            let _ = debounce_slot.try_update_value(SearchDebounce::cancel);
            // Clear filters already applied the empty search synchronously. Cancel
            // any older timer without clearing a newly focused transfer 150 ms later.
            if search_debounced.with_untracked(|current| current == &val) {
                return;
            }
            let cb = Closure::<dyn FnMut()>::new(move || {
                // Only clear timer id here; never drop the active Closure mid-call.
                let _ = debounce_slot.try_update_value(|d| {
                    d.timer = None;
                });
                if search_seq.try_get_untracked() == Some(seq) {
                    let _ = search_debounced.try_set(val.clone());
                    let _ = scroll_top.try_set(0.0);
                    let _ = focused_key.try_set(None);
                }
            });
            if let Ok(id) = window().set_timeout_with_callback_and_timeout_and_arguments_0(
                cb.as_ref().unchecked_ref(),
                150,
            ) {
                let stored = debounce_slot.try_update_value(|d| {
                    d.timer = Some(id);
                    d.cb = Some(cb);
                });
                if stored.is_none() {
                    window().clear_timeout_with_handle(id);
                }
            }
        }));
    }

    // Visibility-gated polling: 2s fallback when WS disconnected, gentle 12s reconcile when WS live
    {
        let poll_n = crate::components::dom::sig_u64(0);
        let poll_cb = Closure::<dyn FnMut()>::new(move || {
            if !document_is_visible() {
                return;
            }
            let Some(inspected) = inspected_hash.try_get_untracked() else {
                return;
            };
            let enabled = active.get_untracked();
            if enabled == (false, false, false) || feed.read.get_untracked() == QueueRead::Denied {
                return;
            }
            let n = poll_n.try_get_untracked().unwrap_or(0).wrapping_add(1);
            let _ = poll_n.try_set(n);
            let ws_live = app.ws_state.get_untracked().is_live();
            if !ws_live || n.is_multiple_of(6) {
                fetch_transfers(app, feed, false);
            } else if transfers.with_untracked(|rows| {
                rows.iter().any(|r| {
                    r.verification == Verification::Loading
                        && BadgeScope::Owned.matches(&r.badge_key)
                })
            }) {
                // Coalesce newly completed live transfers on the visible poll.
                fetch_badges(feed, BadgeScope::Owned, false);
            }
            if enabled.0 && n.is_multiple_of(3) && clients.get_untracked().qbit {
                fetch_qbit_instances(app);
            }
            if n.is_multiple_of(30) {
                load_clients();
            }
            if let Some(h) = inspected.filter(|_| {
                !inspecting() && inspect_data.with_untracked(|v| v.get("inspect_error").is_none())
            }) {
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

    // Filtered & sorted list memo (shares Arc<TransferRow> without deep-cloning rows)
    let filtered_rows = Memo::new(move |_| -> Vec<Arc<TransferRow>> {
        let q = search_debounced.get().trim().to_ascii_lowercase();
        let chosen = filters.selected();
        let inf = instance_filter.get();
        let bf = backend_filter.get();
        let col = layout.sort.get();
        let asc = layout.asc.get();
        let mut out: Vec<Arc<TransferRow>> = transfers.with(|list| {
            list.iter()
                .filter(|t| {
                    if !chosen.matches(t) {
                        return false;
                    }
                    if inf != "all" && !t.instance_id.eq_ignore_ascii_case(&inf) {
                        return false;
                    }
                    if bf != "all" && !t.backend_lower.contains(&bf) {
                        return false;
                    }
                    if !t.matches_search(&q) {
                        return false;
                    }
                    true
                })
                .map(Arc::clone)
                .collect()
        });

        crate::api::sort_slice_by(&mut out, |a, b| {
            let ord = metrics::compare(a, b, &col);
            if asc {
                ord
            } else {
                ord.reverse()
            }
        });
        out
    });

    let row_by_key = Memo::new(move |_| -> HashMap<String, Arc<TransferRow>> {
        transfers.with(|list| {
            list.iter()
                .map(|r| (r.key.clone(), Arc::clone(r)))
                .collect()
        })
    });

    let queue = grid::Queue {
        app,
        feed,
        rows: filtered_rows,
        by_key: row_by_key,
        layout,
        scroll: scroll_top,
        selection,
        focus: focused_key,
        inspector,
    };
    // Consume a Home or Command Palette deep link once.
    k::effect(Box::new(move || {
        let Some(target) = app.transfer_focus.get() else {
            return;
        };
        app.transfer_focus.set(None);
        match target {
            TransferFocus::Inspect { hash, tab } => inspector.open(hash, tab),
            TransferFocus::Client { backend, instance } => {
                filters.clear();
                backend_filter.set(backend);
                instance_filter.set(instance);
                arrange.set(boards::LIST.into());
            }
            TransferFocus::Attention => {
                filters.state.set("attention".into());
                arrange.set(boards::LIST.into());
            }
        }
    }));

    // Set the row height from the same value used to calculate spacer heights.
    let coarse_pointer = window()
        .match_media("(pointer: coarse)")
        .ok()
        .flatten()
        .is_some_and(|mq| mq.matches());
    let row_height = move || {
        if cards.get() {
            174.0
        } else if coarse_pointer {
            44.0
        } else if layout.compact.get() {
            28.0
        } else {
            34.0
        }
    };
    let vwin = Memo::new(move |_| {
        let total = filtered_rows.with(Vec::len);
        let table_vp = (viewport_height.get() - 200.0).max(420.0);
        calc_virtual_window(total, scroll_top.get(), table_vp, row_height(), 6)
    });

    let queue_element = || {
        window().document().and_then(|doc| {
            doc.query_selector(".pipeline-transfers .vscroll-table")
                .ok()
                .flatten()
        })
    };
    let restore = RwSignal::new(scroll_top.get_untracked() > 0.);
    k::effect(Box::new(move || {
        if restore.get() && !filtered_rows.with(Vec::is_empty) {
            restore.set(false);
            request_animation_frame(move || {
                if let Some(top) = scroll_top.try_get_untracked() {
                    if let Some(table) = queue_element() {
                        table.set_scroll_top(top as i32);
                        scroll_top.set(table.scroll_top() as f64);
                    }
                }
            });
        }
    }));
    // Filtering or sorting must rewind the DOM as well as the virtual window.
    k::effect(Box::new(move || {
        if scroll_top.get() == 0.0 {
            if let Some(table) = queue_element() {
                if table.scroll_top() != 0 {
                    table.set_scroll_top(0);
                }
            }
        }
    }));

    // Live speed changes can move a row between two keystrokes.
    let position = Memo::new(move |_| {
        focused_key.with(|key| {
            key.as_ref()
                .and_then(|k| filtered_rows.with(|rows| focused_position(rows, k)))
        })
    });
    k::effect(Box::new(move || {
        let Some(index) = position.get() else {
            if focused_key.with(|key| key.is_some()) {
                focused_key.set(None);
            }
            return;
        };
        let Some(table) = queue_element() else { return };
        let _ = viewport_height.get();
        let height = row_height() as i32;
        let top = (index as i32) * height;
        let header = table
            .query_selector("thead")
            .ok()
            .flatten()
            .map_or(0, |h| h.client_height());
        let min = top + height + header - table.client_height();
        let offset = table.scroll_top().clamp(min.min(top), top);
        if table.scroll_top() != offset {
            table.set_scroll_top(offset);
            scroll_top.set(offset as f64);
        }
    }));

    // Keyboard row navigation (j/k/Space/Enter), cleaned up on unmount
    {
        let on_key =
            Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new(move |ev: web_sys::KeyboardEvent| {
                if app.cmd_open.get_untracked()
                    || feed.read.get_untracked() != QueueRead::Ready
                    || arrange.with_untracked(|view| view != boards::LIST)
                    || app.transfer_add_open.get_untracked()
                    || (!app.incognito.get_untracked()
                        && app.transfer_remove_target.with_untracked(Option::is_some))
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
                    if matches!(
                        tag.as_str(),
                        "INPUT" | "TEXTAREA" | "SELECT" | "BUTTON" | "SUMMARY" | "A"
                    ) {
                        return;
                    }
                }
                filtered_rows.with_untracked(|list| {
                    if list.is_empty() {
                        return;
                    }
                    match ev.key().as_str() {
                        "j" | "ArrowDown" => {
                            ev.prevent_default();
                            let next = match position.get_untracked() {
                                Some(i) => (i + 1).min(list.len() - 1),
                                None => 0,
                            };
                            focused_key.set(Some(list[next].key.clone()));
                        }
                        "k" | "ArrowUp" => {
                            ev.prevent_default();
                            let next = match position.get_untracked() {
                                Some(i) => i.saturating_sub(1),
                                None => 0,
                            };
                            focused_key.set(Some(list[next].key.clone()));
                        }
                        " " => {
                            if let Some(idx) = position.get_untracked() {
                                if let Some(row) = list.get(idx) {
                                    ev.prevent_default();
                                    let h = row.key.clone();
                                    selection.update(|set| {
                                        if !set.remove(&h) {
                                            set.insert(h);
                                        }
                                    });
                                }
                            }
                        }
                        "Enter" => {
                            if let Some(idx) = position.get_untracked() {
                                if let Some(row) = list.get(idx) {
                                    ev.prevent_default();
                                    inspector.open(row.hash.clone(), "general");
                                }
                            }
                        }
                        _ => {}
                    }
                });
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

    let populated = Memo::new(move |_| {
        active.get() != (false, false, false)
            && feed.read.get() == QueueRead::Ready
            && transfers.with(|rows| !rows.is_empty())
    });
    // Keep the horizontal overflow scroll cue aligned with table width & layout changes.
    k::effect(Box::new(move || {
        let _w = viewport_width.get();
        let _cards = cards.get();
        let _sb = layout.sidebar.get();
        let _cols = layout.visible.get();
        let _tw = layout.table_width();
        let _pop = populated.get();
        let cb = Closure::once(move || {
            if let Some(table) = queue_element() {
                grid::sync_scroll_cue(&table);
            }
        });
        let _ = window()
            .set_timeout_with_callback_and_timeout_and_arguments_0(cb.as_ref().unchecked_ref(), 0);
        cb.forget();
    }));
    let clear_filters = move || {
        search_raw.set(String::new());
        search_debounced.set(String::new());
        filters.clear();
        instance_filter.set("all".into());
        backend_filter.set("all".into());
        scroll_top.set(0.0);
        focused_key.set(None);
    };
    let add_transfer = move || {
        sk::btn_icon(
            "btn primary",
            IconKind::Plus,
            16,
            "Add transfer",
            move || {
                if clients.get_untracked().qbit {
                    fetch_qbit_categories(qbit_categories, &instance_filter.get_untracked());
                }
                app.transfer_add_open.set(true);
            },
        )
    };
    let setup = move |cls: &'static str| {
        d::btn(cls, "Open setup", move || {
            app.navigate(Route::Settings(SettingsTab::Setup))
        })
    };
    let retry = move || {
        sk::btn_icon(
            "btn primary",
            IconKind::Refresh,
            16,
            "Try again",
            move || app.trigger_refresh(),
        )
    };
    let toolbar = d::show_if(
        move || populated.get(),
        move || {
            d::el_role(
                "queue-filters",
                "search",
                "Filter transfers".into(),
                false,
                vec![
                    view! {
                        <button type="button" class="btn queue-filter-toggle"
                            aria-expanded=move || layout.filters().get().to_string()
                            class:filtered=move || filters.active()
                            on:click=move |_| layout.filters().update(|v| *v = !*v)>
                            {sk::icon(IconKind::Menu, 16)} "Filters"
                        </button>
                    }
                    .into_any(),
                    d::input_aria(
                        "search",
                        "queue-search",
                        "Search name, hash, tracker or tag",
                        "Search transfers",
                        search_raw,
                        None,
                    ),
                    filter_select(
                        "Filter by client",
                        backend_filter,
                        scroll_top,
                        Box::new(move || {
                            let mut opts = vec![("all".into(), "All clients".into())];
                            if active.get().0 {
                                opts.push(("qbittorrent".into(), "qBittorrent".into()));
                                opts.push(("transmission".into(), "Transmission".into()));
                            }
                            if active.get().2 {
                                opts.push(("monarr_swarm".into(), "Mycelium".into()));
                            }
                            if active.get().1 {
                                opts.push(("usenet".into(), "Usenet".into()));
                            }
                            opts
                        }),
                    ),
                    d::show_if(
                        move || !cards.get(),
                        move || layout.sort_controls(scroll_top),
                    ),
                    d::show_if(
                        move || {
                            !filtered_rows.with(Vec::is_empty)
                                && (search_raw.with(|s| !s.trim().is_empty())
                                    || instance_filter.with(|v| v != "all")
                                    || backend_filter.with(|v| v != "all")
                                    || filters.active())
                        },
                        move || d::btn("btn sm", "Clear filters", clear_filters),
                    ),
                    d::show_if(move || !cards.get(), move || layout.chooser(scroll_top)),
                ],
            )
        },
    );

    let tools = d::show_if(
        move || {
            active.get().1
                || (active.get().0
                    && (clients.get().qbit || clients.get().torrent || populated.get()))
        },
        move || {
            d::details_box(
                "queue-tools",
                "",
                d::text("Client tools"),
                vec![
                    d::show_if(
                        move || active.get().1,
                        move || {
                            crate::shell::tools::button("usenet", "Usenet limits and schedules")
                        },
                    ),
                    d::show_if(
                        move || active.get().0,
                        move || {
                            crate::components::dom::el4(
                                "queue-actions",
                                d::show_if(
                                    move || clients.get().qbit,
                                    move || {
                                        crate::components::dom::el2(
                                            "queue-actions",
                                            sk::btn_icon(
                                                "btn sm",
                                                IconKind::Sliders,
                                                15,
                                                "qBittorrent settings",
                                                move || app.qbit_drawer_open.set(true),
                                            ),
                                            d::btn("btn sm", "Categories and tags", move || {
                                                app.qbit_cats_open.set(true)
                                            }),
                                        )
                                    },
                                ),
                                d::btn("btn sm", "Create .torrent", move || {
                                    app.torrent_create_open.set(true)
                                }),
                                sk::btn_icon(
                                    "btn sm",
                                    IconKind::Globe,
                                    15,
                                    "Swarm globe",
                                    move || app.navigate(Route::Globe),
                                ),
                                setup("btn sm"),
                            )
                        },
                    ),
                    d::show_if(
                        move || active.get().0,
                        move || render_qbit_fleet_strip(app, instance_filter, scroll_top),
                    ),
                ],
            )
        },
    );

    let freed = RwSignal::new(None);
    let heading = crate::components::dom::el2(
        "workspace-heading",
        d::dyn_v(move || {
            if populated.get() {
                boards.headline(freed)
            } else {
                d::h2_cls("workspace-title headline", vec![d::text("Transfers")])
            }
        }),
        crate::components::dom::el3(
            "queue-actions",
            d::show_if(move || populated.get(), move || boards::picker(arrange)),
            d::show_if(
                move || {
                    let c = clients.get();
                    populated.get() && (c.torrent || c.nzb)
                },
                add_transfer,
            ),
            tools,
        ),
    );

    let fleet_summary = d::show_if(
        move || populated.get(),
        move || {
            d::dyn_v(move || {
                let (size, dl, ul) = transfers.with(|rows| {
                    rows.iter().fold((0u64, 0u64, 0u64), |(size, dl, ul), t| {
                        (
                            size.saturating_add(t.total_bytes),
                            dl.saturating_add(t.dl),
                            ul.saturating_add(t.ul),
                        )
                    })
                });
                d::el(
                    "queue-totals",
                    vec![
                        d::span_t(
                            "queue-count",
                            crate::api::sbuf!(
                                filtered_rows.with(Vec::len),
                                " of ",
                                transfers.with(Vec::len),
                                " shown"
                            ),
                        ),
                        d::span_t("", crate::api::sbuf!(fmt_bytes(size), " total")),
                        d::span_t("queue-down", crate::api::sbuf!("↓ ", fmt_speed(dl))),
                        d::span_t("queue-up", crate::api::sbuf!("↑ ", fmt_speed(ul))),
                        crate::components::dom::span_s("queue-scroll-hint", "Scroll ↔"),
                    ],
                )
            })
        },
    );
    let sidebar = d::show_if(
        move || populated.get() && layout.filters().get(),
        move || filters.sidebar(transfers, scroll_top),
    );

    // Discard disappeared targets. Hide batch commands while filters obscure any selection.
    k::effect(Box::new(move || {
        row_by_key.with(|rows| {
            if selection.with_untracked(|keys| keys.iter().any(|key| !rows.contains_key(key))) {
                selection.update(|keys| keys.retain(|key| rows.contains_key(key)));
            }
        });
    }));
    let visible = Memo::new(move |_| {
        selection.with(|keys| {
            if keys.is_empty() {
                return Vec::new();
            }
            filtered_rows.with(|rows| visible_targets(rows, keys))
        })
    });
    let hidden = Memo::new(move |_| {
        selection
            .with(BTreeSet::len)
            .saturating_sub(visible.with(Vec::len))
    });
    let selected_hashes = Memo::new(move |_| {
        if hidden.get() == 0 {
            visible.get()
        } else {
            Vec::new()
        }
    });
    let review_selection = d::show_if(
        move || populated.get() && hidden.get() > 0,
        move || {
            crate::components::dom::el4(
                "batch-bar",
                d::dyn_v(move || {
                    d::span_t(
                        "queue-count",
                        crate::api::sbuf!(
                            selection.with(BTreeSet::len),
                            " selected · ",
                            hidden.get(),
                            " hidden by filters"
                        ),
                    )
                }),
                d::btn("btn", "Show all", clear_filters),
                d::btn("btn", "Deselect hidden", move || {
                    filtered_rows.with_untracked(|rows| {
                        selection.update(|keys| {
                            keys.retain(|key| focused_position(rows, key).is_some());
                        })
                    });
                }),
                d::btn("btn", "Clear selection", move || {
                    selection.set(BTreeSet::new())
                }),
            )
        },
    );
    let batch_bar = k::show_if(
        Box::new(move || populated.get() && !selected_hashes.with(|s| s.is_empty())),
        Box::new(move || {
            let batch_btn = |cls: &'static str, lbl: &'static str, act: Value, ok: &'static str| {
                k::btn_dis(
                    cls,
                    lbl,
                    Box::new(move || batch_busy.get()),
                    "",
                    Box::new(move || {
                        run_batch_action(
                            app,
                            selected_hashes,
                            batch_busy,
                            instance_filter,
                            act.clone(),
                            ok,
                        )
                    }),
                )
            };
            hk::div_role(
                "batch-bar",
                "",
                "toolbar",
                "Batch Transfer Actions",
                vec![crate::components::dom::el3(
                    "stack g-6 w-full",
                    d::el(
                        "flex wrap g-6 ai-c",
                        vec![
                            k::dyn_v(Box::new(move || {
                                k::span(
                                    "badge accent mono",
                                    crate::api::fmt_suf(
                                        &(selected_hashes.with(|s| s.len())),
                                        " selected",
                                    ),
                                )
                            })),
                            batch_btn("btn sm", "Pause", json!({ "action": "pause" }), "Paused"),
                            batch_btn(
                                "btn sm primary",
                                "Resume",
                                json!({ "action": "resume" }),
                                "Resumed",
                            ),
                            batch_btn(
                                "btn sm",
                                "Recheck",
                                json!({ "action": "recheck" }),
                                "Recheck started",
                            ),
                            batch_btn(
                                "btn sm",
                                "Reannounce",
                                json!({ "action": "reannounce" }),
                                "Reannounce sent",
                            ),
                            batch_btn(
                                "btn xs",
                                "Top",
                                json!({ "action": "queue_priority", "op": "top" }),
                                "Moved to top",
                            ),
                            view! {
                                <button
                                    type="button"
                                    class="btn xs"
                                    aria-label="Increase queue priority"
                                    title="Increase queue priority"
                                    disabled=move || batch_busy.get()
                                    on:click=move |_| {
                                        run_batch_action(
                                            app,
                                            selected_hashes,
                                            batch_busy,
                                            instance_filter,
                                            json!({ "action": "queue_priority", "op": "increase" }),
                                            "Priority raised",
                                        );
                                    }
                                >"▲"</button>
                            }
                            .into_any(),
                            view! {
                                <button
                                    type="button"
                                    class="btn xs"
                                    aria-label="Decrease queue priority"
                                    title="Decrease queue priority"
                                    disabled=move || batch_busy.get()
                                    on:click=move |_| {
                                        run_batch_action(
                                            app,
                                            selected_hashes,
                                            batch_busy,
                                            instance_filter,
                                            json!({ "action": "queue_priority", "op": "decrease" }),
                                            "Priority lowered",
                                        );
                                    }
                                >"▼"</button>
                            }
                            .into_any(),
                            batch_btn(
                                "btn xs",
                                "Bot",
                                json!({ "action": "queue_priority", "op": "bottom" }),
                                "Moved to bottom",
                            ),
                            k::btn(
                                "btn sm",
                                "Limits",
                                Box::new(move || batch_lim_open.update(|v| *v = !*v)),
                            ),
                            k::btn_dis(
                                "btn sm danger",
                                "Remove",
                                Box::new(move || batch_busy.get()),
                                "",
                                Box::new(move || {
                                    if !app.can_review_change() {
                                        return;
                                    }
                                    let hashes = selected_hashes.get_untracked();
                                    if hashes.is_empty() {
                                        return;
                                    }
                                    let keys = selection.get_untracked();
                                    let map = row_by_key.get_untracked();
                                    let any_priv = keys
                                        .iter()
                                        .any(|key| map.get(key).is_some_and(|r| r.is_private));
                                    let single = keys.first().and_then(|key| map.get(key));
                                    let label = if hashes.len() == 1 {
                                        single
                                            .map(|r| r.name.clone())
                                            .unwrap_or_else(|| hashes[0].clone())
                                    } else {
                                        crate::api::fmt_suf(&(hashes.len()), " selected transfers")
                                    };
                                    let tracker = if hashes.len() == 1 {
                                        single.map(|r| r.tracker.clone()).unwrap_or_default()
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
                                Box::new(move || selection.set(BTreeSet::new())),
                            ),
                        ],
                    ),
                    d::el(
                        "flex wrap g-6 ai-c",
                        vec![
                            d::select_ex(
                                "",
                                "input-sm",
                                "Batch category",
                                Box::new(move || batch_cat_in.get()),
                                Box::new(move |v| batch_cat_in.set(v)),
                                Box::new(move || {
                                    cat_opts_from_values("Set Category...", &qbit_categories.get())
                                }),
                            ),
                            k::btn_dis(
                                "btn xs",
                                "Apply Cat",
                                Box::new(move || {
                                    batch_busy.get() || batch_cat_in.with(String::is_empty)
                                }),
                                "",
                                Box::new(move || {
                                    let cat = batch_cat_in.get_untracked();
                                    run_batch_action(
                                        app,
                                        selected_hashes,
                                        batch_busy,
                                        instance_filter,
                                        json!({ "action": "set_category", "category": cat }),
                                        "Category updated",
                                    );
                                }),
                            ),
                            d::input_aria(
                                "text",
                                "input-sm sensitive-text",
                                "Tag(s) comma-sep",
                                "Batch tags",
                                batch_tag_in,
                                None,
                            ),
                            batch_tag_btn(
                                BatchTagCtx {
                                    app,
                                    batch_tag_in,
                                    selected_hashes,
                                    batch_busy,
                                    instance_filter,
                                },
                                "+Tag",
                                "add_tags",
                                "Tags added",
                            ),
                            batch_tag_btn(
                                BatchTagCtx {
                                    app,
                                    batch_tag_in,
                                    selected_hashes,
                                    batch_busy,
                                    instance_filter,
                                },
                                "-Tag",
                                "remove_tags",
                                "Tags removed",
                            ),
                        ],
                    ),
                    d::show_if_boxed(
                        Box::new(move || batch_lim_open.get()),
                        Box::new(move || {
                            d::el(
                                "flex wrap g-6 ai-c",
                                vec![
                                    d::input_aria(
                                        "number",
                                        "input-sm mono",
                                        "DL KiB/s",
                                        "Batch download limit KiB/s",
                                        batch_dl_kib,
                                        None,
                                    ),
                                    d::input_aria(
                                        "number",
                                        "input-sm mono",
                                        "UL KiB/s",
                                        "Batch upload limit KiB/s",
                                        batch_ul_kib,
                                        None,
                                    ),
                                    k::btn_dis(
                                        "btn xs primary",
                                        "Apply Speed",
                                        Box::new(move || batch_busy.get()),
                                        "",
                                        Box::new(move || {
                                            let dl = parse_sig_i64(batch_dl_kib)
                                                .map(|v| v.max(0).saturating_mul(1024));
                                            let ul = parse_sig_i64(batch_ul_kib)
                                                .map(|v| v.max(0).saturating_mul(1024));
                                            run_batch_action(
                                                app,
                                                selected_hashes,
                                                batch_busy,
                                                instance_filter,
                                                json!({
                                                    "action": "set_speed_limits",
                                                    "download_limit_bps": dl,
                                                    "upload_limit_bps": ul
                                                }),
                                                "Speed limits set",
                                            );
                                        }),
                                    ),
                                    d::input_aria(
                                        "number",
                                        "input-sm mono",
                                        "Ratio",
                                        "Batch ratio limit",
                                        batch_ratio,
                                        None,
                                    ),
                                    d::input_aria(
                                        "number",
                                        "input-sm mono",
                                        "Seed mins",
                                        "Batch seeding time limit minutes",
                                        batch_seed_mins,
                                        None,
                                    ),
                                    d::select_static(
                                        "input-sm",
                                        "Share limits mode",
                                        batch_share_mode,
                                        &[
                                            ("", "Mode: Default"),
                                            ("Default", "Default"),
                                            ("MatchAny", "MatchAny"),
                                            ("MatchAll", "MatchAll"),
                                        ],
                                    ),
                                    k::btn_dis(
                                        "btn xs primary",
                                        "Apply Share",
                                        Box::new(move || batch_busy.get()),
                                        "",
                                        Box::new(move || {
                                            let r = parse_sig_f64(batch_ratio);
                                            let m = parse_sig_i64(batch_seed_mins);
                                            let mode = batch_share_mode.get_untracked();
                                            run_batch_action(
                                                app,
                                                selected_hashes,
                                                batch_busy,
                                                instance_filter,
                                                json!({
                                                    "action": "set_share_limits",
                                                    "ratio_limit": r,
                                                    "seeding_time_limit_mins": m,
                                                    "share_limits_mode": if mode.is_empty() { None::<String> } else { Some(mode) },
                                                }),
                                                "Share limits set",
                                            );
                                        }),
                                    ),
                                ],
                            )
                        }),
                    ),
                )],
            )
        }),
    );

    let table_is_empty = Memo::new(move |_| filtered_rows.with(Vec::is_empty));
    let read = Memo::new(move |_| feed.read.get());
    k::effect(Box::new(move || {
        if read.get() == QueueRead::Denied {
            inspected_hash.set(None);
            focused_key.set(None);
            selection.set(BTreeSet::new());
        }
    }));
    let route_pending = Memo::new(move |_| routing.with(Value::is_null));
    let unavailable = Memo::new(move |_| {
        let status = [
            app.module_status("bt-external"),
            app.module_status("usenet"),
            app.module_status("swarm"),
        ];
        if app.modules.with(Vec::is_empty) {
            if app.shell_sync_error.with(Option::is_none) {
                QueueRead::Pending
            } else {
                QueueRead::Failed
            }
        } else if status
            .iter()
            .any(|s| matches!(s, ModuleStatus::Starting | ModuleStatus::Stopping))
        {
            QueueRead::Pending
        } else if status.iter().any(|s| {
            matches!(
                s,
                ModuleStatus::Failed | ModuleStatus::Degraded | ModuleStatus::Running
            )
        }) {
            QueueRead::Failed
        } else {
            QueueRead::Ready
        }
    });
    let client_warning = d::show_if(
        move || {
            let c = clients.get();
            populated.get() && (c.offline || c.uncertain)
        },
        move || {
            d::el_role(
                "banner warn",
                "status",
                String::new(),
                false,
                vec![
                    d::text("Some client information is unavailable. The queue may be incomplete."),
                    d::btn("btn sm", "Refresh", move || app.trigger_refresh()),
                ],
            )
        },
    );
    let table_section = k::dyn_v(Box::new(move || {
        if !populated.get() {
            let enabled = active.get() != (false, false, false);
            let status = if enabled {
                read.get()
            } else {
                unavailable.get()
            };
            let loading = || {
                queue_notice(
                    IconKind::Clock,
                    "Checking download clients",
                    "Loading the current queue…",
                    vec![],
                )
            };
            match status {
                QueueRead::Pending => return loading(),
                QueueRead::Failed => {
                    return queue_notice(
                        IconKind::Alert,
                        "Queue unavailable",
                        "Monarr couldn’t load the queue. Check the connection and client settings.",
                        vec![retry(), setup("btn")],
                    )
                }
                QueueRead::Denied => {
                    return queue_notice(
                        IconKind::Lock,
                        "Queue access restricted",
                        "Your session needs permission to view transfers.",
                        vec![retry()],
                    )
                }
                QueueRead::Ready => {}
            }
            if !enabled {
                if !app.is_module_compiled("bt-external")
                    && !app.is_module_compiled("usenet")
                    && !app.is_module_compiled("swarm")
                {
                    return queue_notice(IconKind::Info, "Download clients are unavailable",
                        "This build does not include BitTorrent, Usenet, or Mycelium. Check which modules are installed in Setup.",
                        vec![setup("btn primary")]);
                }
                let hint = if app.is_module_compiled("swarm") {
                    "Check available clients in Setup. Mycelium needs a server configuration change and restart."
                } else {
                    "Choose a client in Setup. Transfers appear here after you connect it."
                };
                return queue_notice(
                    IconKind::Settings,
                    "Download clients are off",
                    hint,
                    vec![setup("btn primary")],
                );
            }
            if route_pending.get() {
                return loading();
            }
            let c = clients.get();
            if !c.online {
                if c.offline || c.uncertain {
                    return queue_notice(IconKind::Alert, "Download clients unavailable",
                        "Monarr couldn’t confirm the connection. Check the client settings and try again.",
                        vec![retry(), setup("btn")]);
                }
                return queue_notice(
                    IconKind::Settings,
                    "Connect a download client",
                    "No clients are registered. Configure a BitTorrent or Usenet client in Setup.",
                    vec![
                        setup("btn primary"),
                        d::btn("btn", "Refresh", move || app.trigger_refresh()),
                    ],
                );
            }
            let mut actions = Vec::new();
            if c.torrent || c.nzb {
                actions.push(add_transfer());
            }
            if c.offline || c.uncertain {
                actions.push(d::btn("btn", "Refresh", move || app.trigger_refresh()));
                return queue_notice(IconKind::Warn, "Some clients are unavailable",
                    "No transfers are visible. The queue may be incomplete until all clients reconnect.", actions);
            }
            let hint = match (c.torrent, c.nzb) {
                (true, true) if c.mycelium_only() => {
                    "Upload a Mycelium .torrent or a Usenet .nzb file."
                }
                (true, false) if c.mycelium_only() && !c.mycelium_live => {
                    "Mycelium is offline. Upload a Mycelium .torrent to save it for later."
                }
                (true, false) if c.mycelium_only() => {
                    "Upload a private hybrid .torrent made for Mycelium."
                }
                (true, true) => {
                    "Paste a magnet link or upload a .torrent or .nzb file to start a download."
                }
                (true, false) => {
                    "Paste a magnet link or upload a .torrent file to start a download."
                }
                (false, true) => "Upload an .nzb file to start a Usenet download.",
                _ => "View only. You can follow transfers here. Ask the server admin to check client access in Setup to allow changes.",
            };
            actions.push(d::btn("btn", "View history", move || {
                app.navigate(Route::Pipeline(PipelineTab::History))
            }));
            queue_notice(IconKind::Pipeline, "Your queue is empty", hint, actions)
        } else if table_is_empty.get() {
            queue_notice(
                IconKind::Search,
                "No matching transfers",
                "Try a different search or clear the filters to see the full queue.",
                vec![d::btn("btn primary", "Clear filters", clear_filters)],
            )
        } else {
            queue.table(vwin)
        }
    }));

    let inspector_drawer = k::dyn_v(Box::new(move || {
        inspected_hash
            .get()
            .map(|hash| transfer_inspector_drawer(app, hash, Some(transfers), inspector))
            .unwrap_or_else(sk::empty)
    }));

    k::div(
        "page-wrap pipeline-transfers",
        vec![
            heading,
            d::dyn_v(move||{
                let id=instance_filter.get();
                if id=="all" {return d::empty();}
                let name=if app.incognito.get(){"One client".into()}else{id};
                let msg=if clients.get().offline {
                    format!("Filtered to {name}. Offline clients may show old or missing transfers.")
                }else{format!("Filtered to {name}")};
                d::el2("banner info",d::div_t("f-1",msg),d::btn("btn sm","Show all clients",move||{
                    backend_filter.set("all".into());
                    instance_filter.set("all".into());
                    scroll_top.set(0.);
                }))
            }),
            client_warning,
            d::show_if(move||{
                let c=clients.get();
                populated.get() && c.online && !c.torrent && !c.nzb && !c.offline && !c.uncertain
            },move||d::el2("banner info",d::text("View only. Server safety settings or client permissions limit changes. An administrator can check access in Setup."),setup("btn sm"))),
            d::show_if(
                move || populated.get() && !boards.listed(),
                move || boards.view(freed),
            ),
            // The list keeps its place, filters and selection while it is away.
            view! {
                <div class="queue-list" hidden=move || populated.get() && !boards.listed()>
                    {toolbar}
                    {review_selection}
                    {batch_bar}
                    {crate::components::dom::el2("queue-workspace", sidebar, crate::components::dom::el3("queue-main", table_section, queue.details(), fleet_summary))}
                </div>
            }
            .into_any(),
            inspector_drawer,
            render_qbit_cats_drawer(app),
            render_qbit_fleet_drawer(app),
            render_create_torrent_modal(app),
            render_add_transfer_modal(
                app,
                clients,
                qbit_categories,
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
    transfers: Option<RwSignal<Vec<Arc<TransferRow>>>>,
    inspector: inspection::Inspector,
) -> AnyView {
    let inspection::Inspector {
        hash: inspected_hash,
        data: inspect_data,
        diag: inspect_diag,
        tab: inspect_tab,
        requests,
    } = inspector;
    refresh_inspector(hash.clone(), inspected_hash, inspect_data, inspect_diag);
    let backend = Memo::new(move |_| {
        inspect_data.with(|v| s_field(&v["info"], &["backend"]).to_ascii_lowercase())
    });
    Effect::new(move |_| {
        let client = backend.get();
        if !client.is_empty() && !inspect_tab.with(|tab| inspection::supports_tab(&client, tab)) {
            inspect_tab.set("general".into());
        }
    });
    let selected_files = RwSignal::new(BTreeSet::<usize>::new());
    let rename_open = d::sig_bool(false);
    let batch_prio = hk::sig_str("1");
    let file_policy_err = crate::components::dom::sig_opt_str();
    let armed_ban_peer = crate::components::dom::sig_opt_str();

    let form_inited = hk::sig_bool(false);
    let last_form_hash = hk::sig_str("");
    let sub_fetch_seq = crate::components::dom::sig_u64(0);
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

    // Deep qBit Inspector signals: pieces, availability, webseeds, rename, tracker/peer/comment CRUD
    let piece_states = RwSignal::new(Vec::<u8>::new());
    let piece_avail = RwSignal::new(Vec::<i64>::new());
    let webseeds = RwSignal::new(Vec::<String>::new());
    let add_webseed_in = hk::sig_str("");
    let edit_webseed_orig = hk::sig_str("");
    let edit_webseed_new = hk::sig_str("");
    let add_peers_in = hk::sig_str("");
    let comment_in = hk::sig_str("");
    let rename_torrent_in = hk::sig_str("");
    let rename_old_in = hk::sig_str("");
    let rename_new_in = hk::sig_str("");
    let add_tracker_in = hk::sig_str("");
    let edit_tracker_orig = hk::sig_str("");
    let edit_tracker_new = hk::sig_str("");
    let edit_tracker_tier = hk::sig_str("");

    {
        let h_fetch = hash.clone();
        k::effect(Box::new(move || {
            if inspect_tab.with(|tab| tab != "general")
                || inspect_data.with(|v| {
                    !s_field(&v["info"], &["backend"]).eq_ignore_ascii_case("qbittorrent")
                })
                || !app.module_active("bt-external")
            {
                return;
            }
            let seq = sub_fetch_seq.get_untracked().wrapping_add(1);
            sub_fetch_seq.set(seq);
            let h_cur = h_fetch.clone();
            spawn_req_res(
                "GET",
                transfer_ep(&h_fetch, "/pieces"),
                None,
                Box::new(move |res| {
                    if sub_fetch_seq.try_get_untracked() != Some(seq)
                        || inspected_hash.try_get_untracked().flatten().as_deref()
                            != Some(h_cur.as_str())
                    {
                        return;
                    }
                    if let Ok(v) = res {
                        let arr = arr_field(&v, &["states", "pieces"]);
                        let parsed: Vec<u8> = arr
                            .iter()
                            .filter_map(|x| x.as_u64().map(|n| n.min(2) as u8))
                            .collect();
                        let _ = piece_states.try_set(parsed);
                    }
                }),
            );
            let h_cur2 = h_fetch.clone();
            spawn_req_res(
                "GET",
                transfer_ep(&h_fetch, "/piece-availability"),
                None,
                Box::new(move |res| {
                    if sub_fetch_seq.try_get_untracked() != Some(seq)
                        || inspected_hash.try_get_untracked().flatten().as_deref()
                            != Some(h_cur2.as_str())
                    {
                        return;
                    }
                    if let Ok(v) = res {
                        let parsed: Vec<i64> = arr_field(&v, &["availability"])
                            .iter()
                            .filter_map(Value::as_i64)
                            .collect();
                        let _ = piece_avail.try_set(parsed);
                    }
                }),
            );
            let h_cur3 = h_fetch.clone();
            spawn_req_res(
                "GET",
                transfer_ep(&h_fetch, "/webseeds"),
                None,
                Box::new(move |res| {
                    if sub_fetch_seq.try_get_untracked() != Some(seq)
                        || inspected_hash.try_get_untracked().flatten().as_deref()
                            != Some(h_cur3.as_str())
                    {
                        return;
                    }
                    if let Ok(v) = res {
                        let list: Vec<String> = arr_field(&v, &["webseeds"])
                            .iter()
                            .filter_map(|x| {
                                x.as_str()
                                    .or_else(|| x.get("url").and_then(Value::as_str))
                                    .map(ToString::to_string)
                            })
                            .collect();
                        let _ = webseeds.try_set(list);
                    }
                }),
            );
        }));
    }

    k::effect(Box::new(move || {
        let cur_h = inspected_hash.get().unwrap_or_default();
        if last_form_hash.get_untracked() != cur_h {
            last_form_hash.set(cur_h);
            form_inited.set(false);
        }
        let d = inspect_data.get();
        if d.get("info").is_some()
            && d.get("inspect_error").is_none()
            && !form_inited.get_untracked()
        {
            form_inited.set(true);
            ratio_in.set(
                d.get("ratio_limit")
                    .and_then(Value::as_f64)
                    .map(fmt_fixed2)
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
            let nm = d
                .get("info")
                .map(|inf| s_field(inf, &["name"]))
                .unwrap_or("");
            rename_torrent_in.set(nm.to_string());
            let cmt = s_field(&d, &["comment"]);
            let cmt_fallback = d
                .get("info")
                .map(|inf| s_field(inf, &["comment"]))
                .unwrap_or("");
            comment_in.set(if !cmt.is_empty() { cmt } else { cmt_fallback }.to_string());
        }
    }));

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
    let globe_hash = hash.clone();
    let show_globe = move || backend.with(|client| inspection::supports_globe(client, &globe_hash));
    let h_g = hash.clone();
    let h_exp = hash.clone();
    let h_body = hash.clone();

    let prio_btn = |lbl: &'static str, op: &'static str| {
        let h = hash.clone();
        k::btn(
            "btn xs",
            lbl,
            Box::new(move || {
                spawn_inspect_ep(
                    app,
                    false,
                    "/priority",
                    json!({ "op": op }),
                    "Queue priority updated",
                    "Queue priority failed",
                    true,
                    h.clone(),
                    inspected_hash,
                    inspect_data,
                    inspect_diag,
                );
            }),
        )
    };

    let last_refresh = RwSignal::new(app.refresh_tick.get_untracked());
    let h_refresh = hash.clone();
    k::effect(Box::new(move || {
        let tick = app.refresh_tick.get();
        if tick != last_refresh.get_untracked() {
            last_refresh.set(tick);
            if inspected_hash.get_untracked().as_deref() == Some(h_refresh.as_str()) {
                refresh_inspector(
                    h_refresh.clone(),
                    inspected_hash,
                    inspect_data,
                    inspect_diag,
                );
            }
        }
    }));

    let diagnosis = connection::diagnosis(app, inspector, hash.clone());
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
                "btn sm",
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
        ],
    );
    let torrent_actions = k::div(
        "flex wrap",
        vec![
            d::btn("btn sm", "Clients and VPN", move || {
                app.qbit_drawer_open.set(true);
                if transfers.is_none() {
                    app.navigate(Route::Pipeline(PipelineTab::Transfers));
                }
            }),
            k::btn(
                "btn sm",
                "Export .torrent",
                Box::new(move || {
                    let h = h_exp.clone();
                    spawn_local(async move {
                        let ep = transfer_ep(&h, "/export");
                        match api_download_file(&ep, &crate::api::fmt_suf(&(h), ".torrent")).await {
                            Ok(()) => app.toast("ok", "Exported .torrent"),
                            Err(e) => {
                                app.toast("danger", crate::api::fmt_pre("Export failed: ", &(e)))
                            }
                        }
                    });
                }),
            ),
            d::show_if(show_globe, move || {
                let target = h_g.clone();
                d::btn("btn sm", "Globe", move || {
                    app.globe_hash_filter.set(Some(target.clone()));
                    inspected_hash.set(None);
                    app.navigate(Route::Globe);
                })
            }),
        ],
    );
    let priority_row = k::div(
        "flex wrap ai-c g-6",
        vec![
            crate::components::dom::span_s("field-label", "Queue position"),
            prio_btn("Top", "top"),
            prio_btn("Move up", "increase"),
            prio_btn("Move down", "decrease"),
            prio_btn("Bottom", "bottom"),
        ],
    );
    let client_actions = view! {
        <div hidden=move || backend.with(|v| v != "qbittorrent")>
            {torrent_actions}
            {priority_row}
        </div>
    }
    .into_any();
    let danger_row = crate::components::dom::el2(
        "flex wrap inspector-danger",
        k::btn(
            "btn sm danger",
            "Remove",
            Box::new(move || {
                if !app.can_review_change() {
                    return;
                }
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
                app.danger_confirm
                    .set(Some(connection::blocklist_confirm(h_b.clone())));
            }),
        ),
    );

    let tab_bar = d::dyn_v(move || {
        let client = backend.get();
        hk::div_role(
            "inspect-tabs",
            "",
            "tablist",
            "Transfer Inspector Sections",
            [
                ("general", "Overview"),
                ("files", "Files"),
                ("peers", "Peers"),
                ("trackers", "Trackers"),
                ("limits", "Limits"),
            ]
            .into_iter()
            .filter(|(id, _)| inspection::supports_tab(&client, id))
            .map(|(id, lbl)| d::tab_btn(inspect_tab, id, lbl))
            .collect(),
        )
    });

    // Keep forms and disclosures mounted across rate updates. Overview
    // reads live metrics separately, and Limits edits local draft signals.
    let panel_data = Memo::new(move |_| {
        let tab = inspect_tab.get();
        if !matches!(tab.as_str(), "general" | "trackers" | "limits") {
            return None;
        }
        inspect_data.with(|data| {
            let info = data.get("info")?;
            let mut snapshot = Value::Null;
            snapshot["info"]["backend"] = info["backend"].clone();
            snapshot["info"]["is_private"] = info["is_private"].clone();
            if tab != "trackers" {
                return Some(snapshot);
            }
            for key in [
                "has_tracker_error",
                "has_tracker_warning",
                "has_other_announce_error",
            ] {
                snapshot["info"][key] = info[key].clone();
            }
            let mut trackers = arr_field(data, &["trackers"]).to_vec();
            for row in &mut trackers {
                if let Some(obj) = row.as_object_mut() {
                    obj.remove("next_announce");
                    obj.remove("min_announce");
                }
            }
            snapshot["trackers"] = Value::Array(trackers);
            Some(snapshot)
        })
    });

    let tab_body = k::dyn_v(Box::new(move || {
        let d = panel_data.get().unwrap_or_else(|| inspect_data.get());
        if d.is_null() {
            return crate::components::dom::div_s("field-hint", "Loading transfer details...");
        }
        if let Some(reason) = d.get("inspect_error").and_then(Value::as_str) {
            let h = h_body.clone();
            return inspection::retry_panel(reason, move || {
                inspect_data.set(Value::Null);
                refresh_inspector(h.clone(), inspected_hash, inspect_data, inspect_diag);
            });
        }
        let inf = d.get("info").unwrap_or(&d);
        let is_private = b_field(inf, &["is_private"]);
        let tab = inspect_tab.get();
        let client = backend.get();
        if !inspection::supports_tab(&client, &tab) {
            return d::empty();
        }
        let qbit = client == "qbittorrent";
        let h_tab = h_body.clone();

        match tab.as_str() {
            "files" => {
                let files = arr_field(inf, &["files"]).to_vec();
                if files.is_empty() {
                    return d::p_s(
                        "field-hint",
                        "No file list is available yet. Check progress in Overview.",
                    );
                }
                if !matches!(client.as_str(), "qbittorrent" | "transmission") {
                    return d::el(
                        "stack",
                        files
                            .iter()
                            .map(|f| {
                                d::el2(
                                    "subbox stack g-6",
                                    d::span_t(
                                        "sensitive-text brk-word",
                                        s_field(f, &["path"]).to_owned(),
                                    ),
                                    d::span_t(
                                        "field-hint",
                                        fmt_bytes(i_field(f, &["size_bytes"]).max(0) as u64),
                                    ),
                                )
                            })
                            .collect(),
                    );
                }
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
                    .map(|(i, f)| f["index"].as_u64().map_or(i, |n| n as usize))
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
                            crate::api::fmt_wrap("You selected ", &(fmt_fixed1(active_pct)), "% of this pack. Check your private tracker’s rules before skipping files."),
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
                stack.push(crate::components::dom::el3(
                    "row",
                    k::span(
                        "field-label",
                        crate::api::sbuf!(
                            files.len(),
                            if files.len() == 1 {
                                " file · "
                            } else {
                                " files · "
                            },
                            fmt_bytes(total_sz)
                        ),
                    ),
                    metrics::Verification::from_value(inf)
                        .badge()
                        .unwrap_or_else(sk::empty),
                    crate::components::dom::el2(
                        "flex wrap",
                        hk::select_ex(
                            "",
                            "input-sm",
                            "Batch file priority",
                            Box::new(move || batch_prio.get()),
                            Box::new(move |v| batch_prio.set(v)),
                            Box::new(prio_options),
                        ),
                        k::btn_dis(
                            "btn sm primary",
                            "Apply priority",
                            Box::new(move || selected_files.with(|s| s.is_empty())),
                            "",
                            Box::new(move || {
                                let ids: Vec<usize> =
                                    selected_files.get_untracked().into_iter().collect();
                                let prio: u8 = batch_prio.get_untracked().parse().unwrap_or(1);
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
                    ),
                ));
                if qbit {
                    let h_rf = h_tab.clone();
                    let h_rdir = h_tab.clone();
                    let rename_form = crate::components::dom::el4(
                        "flex wrap g-6",
                        d::input_aria(
                            "text",
                            "input-sm sensitive-text f-1",
                            "Old relative path",
                            "Old relative path",
                            rename_old_in,
                            None,
                        ),
                        d::input_aria(
                            "text",
                            "input-sm sensitive-text f-1",
                            "New relative path",
                            "New relative path",
                            rename_new_in,
                            None,
                        ),
                        rename_path_btn(
                            app,
                            "btn xs primary",
                            "Rename file",
                            "Enter both old and new paths",
                            "/rename-file",
                            "File renamed",
                            "Rename file failed",
                            h_rf,
                            rename_old_in,
                            rename_new_in,
                            inspected_hash,
                            inspect_data,
                            inspect_diag,
                        ),
                        rename_path_btn(
                            app,
                            "btn xs",
                            "Rename folder",
                            "Enter both old and new folder paths",
                            "/rename-folder",
                            "Folder renamed",
                            "Rename folder failed",
                            h_rdir,
                            rename_old_in,
                            rename_new_in,
                            inspected_hash,
                            inspect_data,
                            inspect_diag,
                        ),
                    );
                    stack.push(view! {
                    <details class="subbox" prop:open=move || rename_open.get()
                        on:toggle=move |ev| {
                            let target = event_target::<web_sys::HtmlElement>(&ev);
                            let _ = rename_open.try_set(target.has_attribute("open"));
                        }>
                        <summary>"Rename a file or folder"</summary>
                        <p class="field-hint">"Use paths relative to the save folder. Choose Rename on a file to fill in its current path."</p>
                        {rename_form}
                    </details>
                }.into_any());
                }
                let mut ths = vec![
                    d::th_cell(
                        "pipeline-pick-file",
                        "",
                        d::checkbox_aria(
                            "Select all files".to_string(),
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
                    d::th_cell("", "", d::text("File Path")),
                    d::th_cell("", "", d::text("Size")),
                    d::th_cell("", "", d::text("Progress")),
                    d::th_cell("", "", d::text("Priority")),
                ];
                if qbit {
                    ths.push(d::th_cell("", "", d::text("Rename")));
                }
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
                        let pct = norm_pct(f_field(&f, &["progress"]));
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
                        let path_pick = path.clone();
                        let mut cells = vec![
                            sk::td_v(
                                "",
                                d::checkbox_aria(
                                    crate::api::fmt_pre("Select file ", &fidx),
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
                            sk::td_v(
                                "",
                                crate::components::dom::el2(
                                    "flex g-4",
                                    verification::file_badge(&f),
                                    d::span_t("sensitive-text brk-all", path),
                                ),
                            ),
                            sk::td_t("mono nowrap", fmt_bytes(sz)),
                            sk::td_t("mono nowrap", crate::api::fmt_suf(&(fmt_fixed1(pct)), "%")),
                            sk::td_v(
                                "",
                                d::select_ex(
                                    "",
                                    "input-sm",
                                    "File priority",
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
                        ];
                        if qbit {
                            cells.push(sk::td_v(
                                "",
                                d::btn("btn xs", "Rename", move || {
                                    rename_old_in.set(path_pick.clone());
                                    rename_new_in.set(path_pick.clone());
                                    rename_open.set(true);
                                }),
                            ));
                        }
                        sk::tr_cells(cells)
                    })
                    .collect();
                stack.push(d::table_custom(ths, "fill-scroll", rows));
                k::div("stack fill-pane", stack)
            }
            "peers" => {
                let peers = arr_field(&d, &["peers"]).to_vec();
                let h_add_p = h_tab.clone();
                let add_peer_bar = inline_action_bar(
                    "flex wrap g-6 ai-c",
                    None,
                    "IP:port or [IPv6]:port, separated by commas",
                    "input-sm mono sensitive-text f-1",
                    add_peers_in,
                    "btn sm",
                    "Add peers",
                    Box::new(move || {
                        let list: Vec<String> = add_peers_in
                            .get_untracked()
                            .split([',', '\n', ' ', '\t'])
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect();
                        if list.is_empty() {
                            app.toast("warn", "Enter one or more ip:port peers");
                            return;
                        }
                        spawn_inspect_ep_cb(
                            app,
                            false,
                            "/peers",
                            json!({ "peers": list }),
                            "Peers added",
                            "Add peers failed",
                            false,
                            h_add_p.clone(),
                            inspected_hash,
                            inspect_data,
                            inspect_diag,
                            Some(Box::new(move || {
                                let _ = add_peers_in.try_set(String::new());
                            })),
                        );
                    }),
                );
                let add_peer_bar = if requests.writable.get() {
                    d::details_box("", "", d::text("Add peers manually"), vec![add_peer_bar])
                } else {
                    d::empty()
                };
                if peers.is_empty() {
                    let message = match connection::connections(&d) {
                        Some(0) => "No connected peers",
                        _ => "Peer details unavailable",
                    };
                    return crate::components::dom::el2(
                        "stack g-8",
                        sk::empty_state(message, ""),
                        add_peer_bar,
                    );
                }
                let count_lbl = match peers.len() {
                    1 => "1 connected peer".to_string(),
                    n => crate::api::fmt_suf(&n, " connected peers"),
                };
                let rows: Vec<AnyView> = peers
                    .into_iter()
                    .map(|p| {
                        let ip = s_field(&p, &["ip"]).to_string();
                        let port = i_field(&p, &["port"]);
                        let i2p = s_field(&p, &["i2p_dest"]).to_string();
                        let is_i2p = !i2p.is_empty();
                        let addr = if !ip.is_empty() && port > 0 {
                            crate::api::sbuf!(ip, ":", port)
                        } else if !ip.is_empty() {
                            ip
                        } else if is_i2p {
                            i2p.clone()
                        } else {
                            "—".to_string()
                        };
                        let disp_addr = if is_i2p && addr.chars().count() > 24 {
                            let head: String = addr.chars().take(20).collect();
                            crate::api::fmt_suf(&head, "…i2p")
                        } else {
                            addr.clone()
                        };
                        let cc = s_field(&p, &["country_code"]).to_ascii_uppercase();
                        let country_full = s_field(&p, &["country"]).to_string();
                        let client = s_field(&p, &["client"]).to_string();
                        let flags = s_field(&p, &["flags"]).to_string();
                        let flags_desc = s_field(&p, &["flags_desc"]).to_string();
                        let conn = s_field(&p, &["connection"]).to_string();
                        let is_utp = conn.to_ascii_lowercase().contains("utp");
                        let is_mse = flags.contains('E')
                            || flags.contains('e')
                            || conn.to_ascii_lowercase().contains("mse")
                            || conn.to_ascii_lowercase().contains("enc");
                        let prog_pct = norm_pct(f_field(&p, &["progress"]));
                        let rel_opt = p.get("relevance").and_then(Value::as_f64).map(|r| {
                            crate::api::fmt_suf(&fmt_fixed1(norm_pct(r)), "%")
                        });
                        let dl = i_field(&p, &["download_rate_bps"]).max(0) as u64;
                        let ul = i_field(&p, &["upload_rate_bps"]).max(0) as u64;
                        let dl_tot = i_field(&p, &["downloaded_bytes", "downloaded"]).max(0) as u64;
                        let ul_tot = i_field(&p, &["uploaded_bytes", "uploaded"]).max(0) as u64;
                        let rtt = p
                            .get("rtt_ms")
                            .and_then(Value::as_u64)
                            .map(|r| crate::api::fmt_suf(&(r), " ms"))
                            .unwrap_or_else(|| "—".to_string());
                        let mut flag_kids = Vec::new();
                        if is_i2p {
                            flag_kids.push(crate::components::dom::span_s("badge violet", "I2P"));
                        }
                        if is_utp {
                            flag_kids.push(crate::components::dom::span_s("badge accent", "uTP"));
                        }
                        if is_mse {
                            flag_kids.push(crate::components::dom::span_s("badge violet", "MSE"));
                        }
                        if !flags.is_empty() {
                            flag_kids.push(d::span_t_title("badge mono", flags_desc, flags));
                        }
                        let addr_cmp = addr.clone();
                        let addr_act = addr.clone();
                        let h_peer = h_tab.clone();
                        let peer_tip = if app.incognito.get() {
                            String::new()
                        } else {
                            addr
                        };
                        sk::tr_cells(vec![
                            d::td_t_title("mono sensitive-text nowrap", peer_tip, disp_addr),
                            d::td_t_title(
                                "mono fs-12 nowrap",
                                country_full,
                                str_or_dash(cc),
                            ),
                            sk::td_t("sensitive-text", client),
                            sk::td_v("", sk::el_s("flex wrap", "gap:4px;", flag_kids)),
                            sk::td_v(
                                "mono nowrap fs-12",
                                crate::components::dom::el2("", k::div_text(
                                            "",
                                            crate::api::fmt_suf(&fmt_fixed1(prog_pct), "%"),
                                        ), k::div_text(
                                            "field-hint",
                                            rel_opt
                                                .map(|r| crate::api::fmt_pre("rel ", &r))
                                                .unwrap_or_else(|| "—".to_string()),
                                        )),
                            ),
                            sk::td_v("mono nowrap", speed_pair_cell(dl, ul)),
                            sk::td_v(
                                "mono nowrap fs-12",
                                crate::components::dom::el2("", k::div_text("", fmt_bytes(dl_tot)), k::div_text("field-hint", fmt_bytes(ul_tot))),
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
                crate::components::dom::el3(
                    "stack fill-pane",
                    add_peer_bar,
                    k::div_text("field-label", count_lbl),
                    d::table_wrap(
                        &[
                            "Peer",
                            "CC",
                            "Client",
                            "Proto / Flags",
                            "Prog / Rel",
                            "↓ / ↑",
                            "DL / UL",
                            "RTT",
                            "Action",
                        ],
                        "fill-scroll",
                        rows,
                    ),
                )
            }
            "trackers" => {
                let trackers = arr_field(&d, &["trackers"]).to_vec();
                let h_add = h_tab.clone();
                let h_ed = h_tab.clone();
                let writable = qbit && !is_private && requests.writable.get();
                let mut stack = vec![connection::tracker_heading(inf, is_private)];
                if trackers.is_empty() {
                    stack.push(crate::components::dom::div_s(
                        "tracker-empty",
                        "The client returned no tracker reports.",
                    ));
                }
                let mut tools = Vec::new();
                if writable {
                    tools.push(inline_action_bar(
                        "flex wrap g-6",
                        None,
                        "Add tracker URL (https://... or udp://...)",
                        "input-sm sensitive-text f-1",
                        add_tracker_in,
                        "btn",
                        "Add tracker",
                        Box::new(move || {
                            let u = add_tracker_in.get_untracked().trim().to_string();
                            if u.is_empty() {
                                app.toast("warn", "Enter a tracker URL");
                                return;
                            }
                            spawn_inspect_ep_cb(
                                app,
                                false,
                                "/trackers",
                                json!({ "add": [u] }),
                                "Tracker added",
                                "Add tracker failed",
                                false,
                                h_add.clone(),
                                inspected_hash,
                                inspect_data,
                                inspect_diag,
                                Some(Box::new(move || {
                                    let _ = add_tracker_in.try_set(String::new());
                                })),
                            );
                        }),
                    ));
                }
                tools.push(d::show_if_boxed(
                    Box::new(move || writable && !edit_tracker_orig.get().is_empty()),
                    Box::new(move || {
                        let h_save = h_ed.clone();
                        d::el(
                            "subbox flex wrap g-6 ai-c",
                            vec![
                                crate::components::dom::span_s("field-label", "Replace Tracker:"),
                                d::input_aria(
                                    "text",
                                    "input-sm sensitive-text f-1",
                                    "New tracker URL",
                                    "New tracker URL",
                                    edit_tracker_new,
                                    None,
                                ),
                                d::input_aria(
                                    "number",
                                    "input-sm mono w-76",
                                    "Tier",
                                    "Tracker tier",
                                    edit_tracker_tier,
                                    None,
                                ),
                                k::btn(
                                    "btn xs primary",
                                    "Save Edit",
                                    Box::new(move || {
                                        let orig = edit_tracker_orig.get_untracked();
                                        let nu =
                                            edit_tracker_new.get_untracked().trim().to_string();
                                        if orig.is_empty() || nu.is_empty() {
                                            return;
                                        }
                                        let tier_opt = parse_sig_i64(edit_tracker_tier);
                                        spawn_inspect_ep_cb(
                                            app,
                                            false,
                                            "/trackers",
                                            json!({ "replace": { "orig": orig, "new": nu, "tier": tier_opt } }),
                                            "Tracker updated",
                                            "Edit tracker failed",
                                            false,
                                            h_save.clone(),
                                            inspected_hash,
                                            inspect_data,
                                            inspect_diag,
                                            Some(Box::new(move || {
                                                let _ = edit_tracker_orig.try_set(String::new());
                                                let _ = edit_tracker_tier.try_set(String::new());
                                            })),
                                        );
                                    }),
                                ),
                                k::btn(
                                    "btn xs ghost",
                                    "Cancel",
                                    Box::new(move || edit_tracker_orig.set(String::new())),
                                ),
                            ],
                        )
                    }),
                ));
                for tr in trackers {
                    let tier_ed = tr
                        .get("tier")
                        .and_then(Value::as_u64)
                        .map(|n| n.to_string())
                        .unwrap_or_default();
                    let url = s_field(&tr, &["url"]).to_string();
                    let u_ed = url.clone();
                    let u_rm = url.clone();
                    let h_rm_t = h_tab.clone();
                    let is_http = url.starts_with("http://")
                        || url.starts_with("https://")
                        || url.starts_with("udp://");
                    let act_cell = if is_http && writable {
                        row_edit_rm_btns(
                            Box::new(move || {
                                edit_tracker_orig.set(u_ed.clone());
                                edit_tracker_new.set(u_ed.clone());
                                edit_tracker_tier.set(tier_ed.clone());
                            }),
                            Box::new(move || {
                                app.danger_confirm.set(Some(crate::state::DangerConfirmReq {
                                        title: "Remove Tracker?".to_string(),
                                        subtitle: u_rm.clone(),
                                        blast_summary: format!(
                                            "Removes tracker from transfer {h_rm_t}. Peer discovery and seeding credit via this tracker will stop."
                                        ),
                                        confirm_label: "Remove Tracker".to_string(),
                                        ack_label: None,
                                        endpoint: transfer_ep(&h_rm_t, "/trackers"),
                                        method: "POST".to_string(),
                                        payload: json!({ "remove": [u_rm.clone()] }),
                                        on_done_msg: "Tracker removed".to_string(),
                                    }));
                            }),
                        )
                    } else {
                        d::empty()
                    };
                    stack.push(connection::tracker_row(&tr, act_cell));
                }
                stack.extend(tools);
                k::div("tracker-reports", stack)
            }
            "limits" => {
                let h_tune = h_tab.clone();
                let h_loc = h_tab;
                let mut swarm_head = vec![crate::components::dom::span_s(
                    "field-label",
                    "Download order and seeding",
                )];
                if is_private {
                    swarm_head.push(crate::components::dom::span_s(
                        "badge warn",
                        "Locked for private torrents",
                    ));
                }
                let mut swarm_kids = vec![k::div("row", swarm_head)];
                if is_private {
                    swarm_kids.push(crate::components::dom::div_s("field-hint", "Monarr keeps the client’s download order and seeding settings for private torrents."));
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

                crate::components::dom::el2(
                    "stack",
                    k::div(
                        "subbox stack",
                        vec![
                            crate::components::dom::div_s(
                                "field-label",
                                "Speed and seeding limits for this torrent",
                            ),
                            k::div(
                                "two-col",
                                vec![
                                    hk::num_field("Ratio Limit", "", "0.1", "Default", ratio_in),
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
                            k::check("Manage folders automatically", auto_tmm_in),
                            sk::el_s("subbox stack", "gap:6px;", swarm_kids),
                            k::btn(
                                "btn sm primary",
                                "Save settings",
                                Box::new(move || {
                                    let mut patch = crate::json_lite::Map::new();
                                    if let Some(r) = parse_sig_f64(ratio_in) {
                                        patch.insert("ratio_limit".into(), json!(r));
                                    }
                                    if let Some(m) = parse_sig_i64(seed_mins_in) {
                                        patch.insert("seeding_time_limit_mins".into(), json!(m));
                                    }
                                    if let Some(im) = parse_sig_i64(inactive_mins_in) {
                                        patch.insert(
                                            "inactive_seeding_time_limit_mins".into(),
                                            json!(im),
                                        );
                                    }
                                    if let Some(dl) = parse_sig_i64(dl_kib_in) {
                                        patch.insert(
                                            "download_limit_bps".into(),
                                            json!(dl.max(0).saturating_mul(1024)),
                                        );
                                    }
                                    if let Some(ul) = parse_sig_i64(ul_kib_in) {
                                        patch.insert(
                                            "upload_limit_bps".into(),
                                            json!(ul.max(0).saturating_mul(1024)),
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
                                    spawn_inspect_ep(
                                        app,
                                        true,
                                        "/tune",
                                        Value::Object(patch),
                                        "Transfer settings saved",
                                        "Couldn’t save transfer settings",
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
                    crate::components::dom::el2(
                        "subbox stack",
                        crate::components::dom::div_s("field-label", "Move downloaded files"),
                        crate::components::dom::el2(
                            "flex",
                            d::input_aria(
                                "text",
                                "sensitive-text f-1",
                                "Target directory path",
                                "Relocate save path",
                                loc_in,
                                None,
                            ),
                            k::btn(
                                "btn sm primary",
                                "Relocate",
                                Box::new(move || {
                                    let path = loc_in.get_untracked().trim().to_string();
                                    if path.is_empty() {
                                        app.toast("warn", "Enter a target directory path");
                                        return;
                                    }
                                    if path.contains("..") || path.contains('\0') {
                                        app.toast(
                                            "danger",
                                            "Target path cannot contain '..' or NUL bytes.",
                                        );
                                        return;
                                    }
                                    let old_sp = inspect_data.with_untracked(|v| {
                                        v.get("info")
                                            .map(|inf| s_field(inf, &["save_path"]).to_string())
                                            .unwrap_or_default()
                                    });
                                    app.danger_confirm.set(Some(crate::state::DangerConfirmReq {
                                                    title: "Move this transfer’s files?".to_string(),
                                                    subtitle: format!("{old_sp} → {path}"),
                                                    blast_summary: "The client will move the files to the new folder. Keep both folders on the same filesystem to preserve hard links.".to_string(),
                                                    confirm_label: "Move files".to_string(),
                                                    ack_label: None,
                                                    endpoint: transfer_ep(&h_loc, "/location"),
                                                    method: "POST".to_string(),
                                                    payload: json!({ "location": path }),
                                                    on_done_msg: "Transfer relocated".to_string(),
                                                }));
                                }),
                            ),
                        ),
                    ),
                )
            }
            _ => {
                let overview = d::dyn_v(move || inspect_data.with(inspection::overview));
                if !qbit {
                    return overview;
                }
                let h_ren = h_tab.clone();
                let h_cmt = h_tab.clone();
                let h_ws = h_tab.clone();
                let mut stack = Vec::new();
                stack.push(d::dyn_v_boxed(Box::new(move || {
                    let bar = piece_states.with(|st| render_piece_states_bar(st));
                    let av_summary = piece_avail.with(|av| {
                        if av.is_empty() {
                            return d::empty();
                        }
                        let mut mn = i64::MAX;
                        let mut mx = i64::MIN;
                        let mut sum = 0i128;
                        let mut present = 0usize;
                        for &c in av {
                            if c < mn {
                                mn = c;
                            }
                            if c > mx {
                                mx = c;
                            }
                            sum += c.max(0) as i128;
                            if c > 0 {
                                present += 1;
                            }
                        }
                        let avg = (sum as f64) / (av.len() as f64);
                        let tone = if mn > 0 {
                            "ok"
                        } else if present > 0 {
                            "warn"
                        } else {
                            "danger"
                        };
                        crate::components::dom::el2(
                            "flex wrap g-6 ai-c",
                            d::status_badge(
                                tone,
                                crate::api::sbuf!(
                                    "Availability min ",
                                    mn.max(0),
                                    " · avg ",
                                    fmt_fixed2(avg),
                                    " · max ",
                                    mx.max(0)
                                ),
                            ),
                            d::span_t(
                                "field-hint mono fs-12",
                                crate::api::sbuf!(
                                    present,
                                    "/",
                                    av.len(),
                                    " pieces seeded in swarm"
                                ),
                            ),
                        )
                    });
                    crate::components::dom::el2("stack g-4", bar, av_summary)
                })));
                stack.push(inline_action_bar(
                    "subbox flex wrap g-6 ai-c",
                    Some("Display name"),
                    "Display name",
                    "input-sm sensitive-text f-1",
                    rename_torrent_in,
                    "btn xs primary",
                    "Rename",
                    Box::new(move || {
                        let nm = rename_torrent_in.get_untracked().trim().to_string();
                        if nm.is_empty() {
                            app.toast("warn", "Enter a new torrent name");
                            return;
                        }
                        spawn_inspect_ep(
                            app,
                            false,
                            "/rename",
                            json!({ "name": nm }),
                            "Torrent renamed",
                            "Rename failed",
                            true,
                            h_ren.clone(),
                            inspected_hash,
                            inspect_data,
                            inspect_diag,
                        );
                    }),
                ));
                stack.push(inline_action_bar(
                    "subbox flex wrap g-6 ai-c",
                    Some("Comment"),
                    "Torrent comment (qBit 5.x)",
                    "input-sm sensitive-text f-1",
                    comment_in,
                    "btn xs primary",
                    "Save comment",
                    Box::new(move || {
                        let txt = comment_in.get_untracked();
                        spawn_inspect_ep(
                            app,
                            false,
                            "/comment",
                            json!({ "comment": txt }),
                            "Comment updated",
                            "Save comment failed",
                            false,
                            h_cmt.clone(),
                            inspected_hash,
                            inspect_data,
                            inspect_diag,
                        );
                    }),
                ));
                stack.push(d::dyn_v_boxed(Box::new(move || {
                    let ws = webseeds.get();
                    let h_ws_add = h_ws.clone();
                    let h_ws_ed = h_ws.clone();
                    let mut kids = vec![crate::components::dom::el2("row", d::span_t(
                                "field-label",
                                crate::api::fmt_wrap("WebSeeds (", &(ws.len()), ")"),
                            ), if is_private {
                                crate::components::dom::badge_s("violet", "Private Read-Only")
                            } else {
                                d::empty()
                            })];
                    if !is_private {
                        kids.push(inline_action_bar(
                            "flex wrap g-6",
                            None,
                            "Add HTTP/HTTPS webseed URL",
                            "input-sm sensitive-text f-1",
                            add_webseed_in,
                            "btn xs primary",
                            "Add WebSeed",
                            Box::new(move || {
                                let u = add_webseed_in.get_untracked().trim().to_string();
                                if !(u.starts_with("http://") || u.starts_with("https://")) {
                                    app.toast("warn", "Enter an http:// or https:// URL");
                                    return;
                                }
                                spawn_inspect_ep_cb(
                                    app,
                                    false,
                                    "/webseeds",
                                    json!({ "add": [u] }),
                                    "WebSeed added",
                                    "Add webseed failed",
                                    false,
                                    h_ws_add.clone(),
                                    inspected_hash,
                                    inspect_data,
                                    inspect_diag,
                                    Some(Box::new(move || {
                                        let _ = add_webseed_in.try_set(String::new());
                                    })),
                                );
                            }),
                        ));
                    }
                    let cur_orig = edit_webseed_orig.get();
                    if !cur_orig.is_empty() && !is_private {
                        kids.push(crate::components::dom::el4("flex wrap g-6 ai-c", crate::components::dom::span_s("field-hint", "Edit:"), d::input_aria(
                                    "text",
                                    "input-sm sensitive-text f-1",
                                    "Replacement URL",
                                    "Replacement webseed URL",
                                    edit_webseed_new,
                                    None,
                                ), k::btn(
                                    "btn xs primary",
                                    "Save",
                                    Box::new(move || {
                                        let orig = edit_webseed_orig.get_untracked();
                                        let nu =
                                            edit_webseed_new.get_untracked().trim().to_string();
                                        if orig.is_empty() || nu.is_empty() {
                                            return;
                                        }
                                        spawn_inspect_ep_cb(
                                            app,
                                            false,
                                            "/webseeds",
                                            json!({ "edit": { "orig": orig, "new": nu } }),
                                            "WebSeed updated",
                                            "Edit webseed failed",
                                            false,
                                            h_ws_ed.clone(),
                                            inspected_hash,
                                            inspect_data,
                                            inspect_diag,
                                            Some(Box::new(move || {
                                                let _ = edit_webseed_orig.try_set(String::new());
                                            })),
                                        );
                                    }),
                                ), k::btn(
                                    "btn xs ghost",
                                    "Cancel",
                                    Box::new(move || edit_webseed_orig.set(String::new())),
                                )));
                    }
                    if ws.is_empty() {
                        kids.push(crate::components::dom::div_s("field-hint fs-12", "No webseeds configured."));
                    } else {
                        for u in ws {
                            let u_ed = u.clone();
                            let u_rm = u.clone();
                            let h_ws_rm = h_ws.clone();
                            let acts = if is_private {
                                d::empty()
                            } else {
                                row_edit_rm_btns(
                                    Box::new(move || {
                                        edit_webseed_orig.set(u_ed.clone());
                                        edit_webseed_new.set(u_ed.clone());
                                    }),
                                    Box::new(move || {
                                        app.danger_confirm.set(Some(crate::state::DangerConfirmReq {
                                            title: "Remove WebSeed?".to_string(),
                                            subtitle: u_rm.clone(),
                                            blast_summary: format!(
                                                "Removes HTTP/HTTPS webseed from transfer {h_ws_rm}."
                                            ),
                                            confirm_label: "Remove WebSeed".to_string(),
                                            ack_label: None,
                                            endpoint: transfer_ep(&h_ws_rm, "/webseeds"),
                                            method: "POST".to_string(),
                                            payload: json!({ "remove": [u_rm.clone()] }),
                                            on_done_msg: "WebSeed removed".to_string(),
                                        }));
                                    }),
                                )
                            };
                            kids.push(crate::components::dom::el2("row", d::span_t("mono sensitive-text fs-12 brk-word f-1 mw-0", u), acts));
                        }
                    }
                    d::el("subbox stack g-6", kids)
                })));
                d::el2(
                    "stack",
                    overview,
                    d::details_box(
                        "inspect-technical",
                        "",
                        d::text("Advanced qBittorrent tools"),
                        vec![d::el("stack g-8", stack)],
                    ),
                )
            }
        }
    }));

    let technical = d::details_box(
        "inspect-technical",
        "",
        d::text("Release details"),
        vec![
            d::dyn_v(move || {
                inspect_data
                    .with(|v| d::div_t("sensitive-text", s_field(&v["info"], &["name"]).into()))
            }),
            d::div_t(
                "mono sensitive-text transfer-hash",
                crate::api::fmt_pre("Info hash · ", &hash),
            ),
            d::dyn_v(move || inspect_data.with(inspection::release_details)),
            d::dyn_v(move || {
                inspect_diag.with(|v| d::div_t("sensitive-text", s_field(v, &["summary"]).into()))
            }),
        ],
    );
    pk::drawer(
        "Transfer Inspector",
        Box::new(move || inspected_hash.set(None)),
        vec![connection::header(inspector)],
        d::btn_icon("btn ghost", IconKind::Close, 17, "Close", move || inspected_hash.set(None)),
        vec![
            view! {
                <div hidden=move || inspect_data.with(|v| v.get("info").is_none())>
                    {diagnosis}
                    {transfers.map(|rows| usenet_retry::panel(inspected_hash, inspect_data, inspect_tab, rows))}
                    <div class="inspect-navigation">
                        {tab_bar}
                        {d::details_box("inspect-actions", "", d::text("Transfer actions"), vec![action_row, client_actions, danger_row])}
                    </div>
                </div>
            }.into_any(),
            tab_body,
            view! {
                <div hidden=move || inspect_data.with(|v| v.get("info").is_none())>
                    {technical}
                </div>
            }.into_any(),
        ],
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
    if crate::components::media_kind::youtube_network(s_field(v, &["network"])) {
        return true;
    }
    if let Some(meta) = v.get("metadata_json") {
        if b_field(meta, &["is_youtube"])
            || crate::components::media_kind::youtube_network(s_field(meta, &["network"]))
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
        crate::api::sbuf!(series, " ", title)
    } else if !series.is_empty() && (s > 0 || e > 0) {
        crate::api::sbuf!(
            series,
            " S",
            crate::api::PadVal(&(s), 2),
            "E",
            crate::api::PadVal(&(e), 2)
        )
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
        return crate::api::sbuf!(
            "S",
            crate::api::PadVal(&(s), 2),
            "E",
            crate::api::PadVal(&(e), 2)
        );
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
                    return crate::api::sbuf!(
                        "S",
                        crate::api::PadVal(&(sn), 2),
                        "E",
                        crate::api::PadVal(&(en), 2)
                    );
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
    let mut out = crate::api::sbuf!(prefix, ":", ml);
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

#[derive(Clone, Copy)]
struct WantedYouTubeSearch {
    generation: RwSignal<u64>,
    loading: RwSignal<bool>,
    error: RwSignal<Option<String>>,
    results: RwSignal<Vec<Value>>,
}

fn run_yt_search(
    app: AppState,
    cid: String,
    nid: Option<String>,
    q: String,
    search: WantedYouTubeSearch,
) {
    let trimmed = q.trim().to_string();
    if trimmed.is_empty() {
        search
            .error
            .set(Some("Enter a YouTube search query".to_string()));
        return;
    }
    let generation = search.generation.get_untracked().wrapping_add(1);
    search.generation.set(generation);
    search.loading.set(true);
    search.error.set(None);
    search.results.set(Vec::new());
    spawn_req_res(
        "POST",
        "/api/v1/youtube/search-wanted".to_string(),
        Some(json!({
            "query": trimmed,
            "catalog_item_id": cid,
            "node_id": nid,
            "limit": 8,
        })),
        Box::new(move |res| {
            // A previous title's response must never populate this picker.
            if search.generation.try_get_untracked() != Some(generation) {
                return;
            }
            let _ = search.loading.try_set(false);
            match res {
                Ok(v) => {
                    let list = arr_field(&v, &["candidates", "items", "results"]).to_vec();
                    let _ = search.results.try_set(list);
                }
                Err(e) => {
                    let _ = search.error.try_set(Some(e.to_string()));
                    app.toast(
                        "danger",
                        crate::api::fmt_pre("YouTube search failed: ", &(e)),
                    );
                }
            }
        }),
    );
}

fn wanted_preview_search_attrs(
    cur_sub: &str,
    missing_kind: &str,
) -> Option<(&'static str, String)> {
    match cur_sub {
        "missing" if missing_kind != "youtube" => {
            let kind = if missing_kind.is_empty() {
                "all".to_string()
            } else {
                missing_kind.to_string()
            };
            Some(("missing", kind))
        }
        "cutoff" => Some(("cutoff", "all".to_string())),
        _ => None,
    }
}

fn wanted_workspace(app: AppState) -> AnyView {
    let sub = hk::sig_str("missing");
    let missing_kind = hk::sig_str("all");
    let rows = hk::sig_vals();
    let wanted_loading = hk::sig_bool(true);
    let wanted_err = hk::sig_str("");
    let subtitle_mode = hk::sig_str("wanted");
    let scan_report = RwSignal::new(Option::<(bool, Value)>::None);
    let scan_busy = hk::sig_bool(false);

    let yt_target = RwSignal::new(Option::<(String, Option<String>, String)>::None);
    let yt_query = hk::sig_str("");
    let search = WantedYouTubeSearch {
        generation: crate::components::dom::sig_u64(0),
        loading: hk::sig_bool(false),
        error: RwSignal::new(None),
        results: hk::sig_vals(),
    };
    let yt_grabbing_url = crate::components::dom::sig_opt_str();

    let last_esc = RwSignal::new(app.escape_tick.get_untracked());
    k::effect(Box::new(move || {
        let cur = app.escape_tick.get();
        if cur != last_esc.get_untracked() {
            last_esc.set(cur);
            yt_target.set(None);
        }
    }));

    let wanted_seq = crate::components::dom::sig_u64(0);
    let last_wanted = crate::components::dom::sig_str("");
    k::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        let cur = sub.get();
        let seq = wanted_seq.get_untracked().wrapping_add(1);
        wanted_seq.set(seq);
        if last_wanted.get_untracked() != cur {
            rows.set(Vec::new());
            yt_target.set(None);
            last_wanted.set(cur.clone());
        }
        if cur == "subtitles" {
            return;
        }
        let ep = match cur.as_str() {
            "cutoff" => "/api/v1/wanted/cutoff",
            "unreleased" => "/api/v1/wanted/unreleased",
            "queue" => "/api/v1/activity/queue",
            _ => "/api/v1/wanted/missing",
        };
        wanted_loading.set(true);
        wanted_err.set(String::new());
        spawn_req_res(
            "GET",
            ep.to_string(),
            None,
            Box::new(move |res| {
                if wanted_seq.try_get_untracked() != Some(seq)
                    || sub.try_get_untracked() != Some(cur)
                {
                    return;
                }
                match res {
                    Ok(v) => {
                        let list = if let Some(a) = v.as_array() {
                            a.clone()
                        } else {
                            arr_field(&v, &["items", "records", "queue"]).to_vec()
                        };
                        let _ = rows.try_set(list);
                        let _ = wanted_err.try_set(String::new());
                    }
                    Err(e) => {
                        let _ = wanted_err.try_set(e.to_string());
                    }
                }
                let _ = wanted_loading.try_set(false);
            }),
        );
    }));

    let run_sub_scan = move |dry_run: bool| {
        if scan_busy.get_untracked() || !app.is_module_running("media-subtitles") {
            return;
        }
        if !dry_run {
            let previewed = scan_report.with_untracked(|r| {
                r.as_ref().is_some_and(|(preview, report)| {
                    *preview && i_field(report, &["scanned_files"]) > 0
                })
            });
            if !previewed {
                return;
            }
        }
        scan_report.set(None);
        spawn_req_cb(
            app,
            "POST",
            "/api/v1/subtitles/scan".to_string(),
            Some(json!({ "dry_run": dry_run })),
            Some(scan_busy),
            "Subtitle scan failed",
            Box::new(move |v| {
                let _ = scan_report.try_set(Some((dry_run, v)));
                if sub.try_get_untracked().as_deref() != Some("subtitles")
                    || subtitle_mode.try_get_untracked().as_deref() != Some("wanted")
                {
                    app.toast(
                        "ok",
                        if dry_run {
                            "Subtitle preview ready"
                        } else {
                            "Subtitle scan finished"
                        },
                    );
                }
                app.trigger_refresh();
            }),
        );
    };

    let seg_btns: Vec<AnyView> = [
        ("missing", "Missing"),
        ("cutoff", "Upgrades"),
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

    let toolbar = k::div("toolbar", vec![k::div("segmented", seg_btns)]);
    let report_banner = k::show_if(
        Box::new(move || {
            sub.get() == "subtitles"
                && subtitle_mode.get() == "wanted"
                && app.is_module_running("media-subtitles")
        }),
        Box::new(move || {
            let preview = hk::btn_busy_dis(
                "btn sm",
                "Preview subtitle scan",
                "Scanning…",
                Box::new(move || scan_busy.get()),
                Box::new(move || scan_busy.get()),
                Box::new(move || run_sub_scan(true)),
            );
            d::el("subbox stack g-8", vec![
                d::el2("row", d::p_s("field-hint", "Check the whole library for missing subtitles before queuing any downloads."), preview),
                k::dyn_v(Box::new(move || {
                    let Some((dry, v)) = scan_report.get() else { return d::empty(); };
                    let sc = i_field(&v, &["scanned_files"]);
                    let ms = i_field(&v, &["missing_count"]);
                    let qd = i_field(&v, &["queued_count"]);
                    let label = if dry {
                        if sc == 0 { "No eligible video files to scan yet.".into() }
                        else { format!("Preview · {sc} files checked · {ms} missing. A new scan checks the whole library again and may include upgrades.") }
                    } else {
                        format!("{sc} files checked · {ms} missing · {qd} jobs queued.")
                    };
                    let mut actions = vec![d::span_t("", label)];
                    if dry && sc > 0 {
                        actions.push(d::btn("btn sm primary", "Scan and queue subtitle downloads", move || run_sub_scan(false)));
                    }
                    actions.push(d::btn("btn xs", "Dismiss", move || scan_report.set(None)));
                    hk::div_role("banner info", "", "status", "", actions)
                })),
            ])
        }),
    );

    // A module list refresh must not reset the selected subtitle view.
    let subtitles_running = Memo::new(move |_| app.is_module_running("media-subtitles"));
    let main_body = k::dyn_v(Box::new(move || {
        let cur_sub = sub.get();
        if cur_sub == "subtitles" {
            if !subtitles_running.get() {
                return d::empty_state_actions("Subtitles are off",
                    "Enable Subtitles in Setup to find missing tracks, search providers and review previous downloads.",
                    vec![d::btn("btn primary", "Open subtitle setup", move || app.open_modules("media-subtitles"))]);
            }
            return render_subtitles_wanted_panel(app, subtitles_running, subtitle_mode);
        }
        let all_list = rows.get();
        let is_missing = cur_sub == "missing";
        let can_search = is_missing || cur_sub == "cutoff";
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
        let all_len = all_list.len();
        let list: Vec<Value> = if is_missing && kind_f != "all" {
            all_list
                .into_iter()
                .filter(|r| match kind_f.as_str() {
                    "tv" => s_field(r, &["kind"]).eq_ignore_ascii_case("tv"),
                    "movie" => s_field(r, &["kind"]).eq_ignore_ascii_case("movie"),
                    "youtube" => is_youtube_wanted(r),
                    _ => true,
                })
                .collect()
        } else {
            all_list
        };

        let mut kids = Vec::new();
        let preview_btn = wanted_preview_search_attrs(&cur_sub, &kind_f).map(|(backlog, kind)| {
            view! {
                <button type="button" class="btn xs" data-backlog=backlog data-kind=kind>
                    "Preview search"
                </button>
            }
            .into_any()
        });
        if is_missing && (all_len > 0 || kind_f != "all") {
            let bar = chip_filter_bar(
                vec![
                    ("all", "All", all_len),
                    ("tv", "TV", c_tv),
                    ("movie", "Movies", c_mov),
                    ("youtube", "YouTube", c_yt),
                ],
                missing_kind,
                None,
            );
            if let Some(btn) = preview_btn {
                kids.push(crate::components::dom::el2("row", bar, btn));
            } else {
                kids.push(bar);
            }
        } else if let Some(btn) =
            preview_btn.filter(|_| !wanted_loading.get() && wanted_err.with(String::is_empty))
        {
            kids.push(crate::components::dom::el1("flex wrap ai-c g-8", btn));
        }

        let w_err = wanted_err.get();
        let table_view = if !w_err.is_empty() && list.is_empty() {
            crate::components::dom::el2(
                "banner warn",
                d::div_t(
                    "f-1 sensitive-text",
                    crate::api::fmt_pre("Failed to load queue: ", &w_err),
                ),
                d::btn("btn sm", "Retry", move || app.trigger_refresh()),
            )
        } else if wanted_loading.get() && list.is_empty() {
            crate::components::dom::div_s("field-hint", "Loading queue…")
        } else if list.is_empty() {
            match cur_sub.as_str() {
                "cutoff" => sk::empty_state(
                    "No upgrades listed",
                    "Files below your preferred quality appear here.",
                ),
                "unreleased" => sk::empty_state(
                    "No upcoming releases",
                    "Titles waiting for a release date appear here.",
                ),
                "queue" => sk::empty_state(
                    "Nothing queued",
                    "Active downloads and imports will appear here.",
                ),
                _ if kind_f != "all" => d::empty_state_actions(
                    "No missing titles of this type",
                    "Try another media type.",
                    vec![d::btn("btn sm", "Show all types", move || {
                        missing_kind.set("all".into())
                    })],
                ),
                _ => sk::empty_state(
                    "No missing titles",
                    "Monitored titles waiting for files will appear here.",
                ),
            }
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
                        det_parts.push(det_base.clone());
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
                        title_kids.push(crate::components::dom::span_s("badge accent", "YouTube"));
                    }
                    let mut act_kids = Vec::new();
                    if can_search && !id.is_empty() {
                        let id_s = id.clone();
                        let t_s = if nid.is_some() && !det_base.is_empty() {
                            crate::api::sbuf!(title, " › ", det_base)
                        } else {
                            title.clone()
                        };
                        let nid_s = nid.clone();
                        let youtube_target = crate::state::YouTubeTarget::for_item(
                            s_field(&r, &["kind"]),
                            nid_s.is_some(),
                        );
                        act_kids.push(k::btn(
                            if is_yt { "btn xs" } else { "btn xs primary" },
                            "Search",
                            Box::new(move || {
                                app.isearch_target.set(Some(ISearchTarget {
                                    prefer_youtube: is_yt,
                                    youtube_target,
                                    special_episode: false,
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
                                    search,
                                );
                            }),
                        ));
                    }
                    sk::tr_cells(vec![
                        sk::td_v("", sk::el_s("flex wrap", "gap:6px;", title_kids)),
                        sk::td_t("field-hint sensitive-text", detail),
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
                        d::input_aria(
                            "search",
                            "pipeline-yt-search",
                            "Search YouTube...",
                            "Search YouTube",
                            yt_query,
                            Some(Box::new(move || {
                                run_yt_search(
                                    app,
                                    cid_ent.clone(),
                                    nid_ent.clone(),
                                    yt_query.get_untracked(),
                                    search,
                                );
                            })),
                        ),
                        hk::btn_busy_lbl(
                            "btn sm primary",
                            "Search",
                            "Searching...",
                            Box::new(move || search.loading.get()),
                            Box::new(move || {
                                run_yt_search(
                                    app,
                                    cid_go.clone(),
                                    nid_go.clone(),
                                    yt_query.get_untracked(),
                                    search,
                                );
                            }),
                        ),
                    ],
                );

                let err_view = k::dyn_v(Box::new(move || {
                    search.error
                        .get()
                        .map(|err| {
                            hk::div_role("banner danger", "", "alert", "", vec![k::span("", err)])
                        })
                        .unwrap_or_else(sk::empty)
                }));

                let loading_skel = k::show_if(
                    Box::new(move || search.loading.get()),
                    Box::new(|| sk::el_s("skeleton", "height:120px;", vec![])),
                );

                let results_view = k::show_if(
                    Box::new(move || !search.loading.get()),
                    Box::new(move || {
                        k::dyn_v(Box::new(move || {
                            let cands = search.results.get();
                            if cands.is_empty() {
                                return if search.error.get().is_some() {
                                    sk::empty()
                                } else {
                                    sk::empty_state("No matches from the official channels", "Try different search terms.")
                                };
                            }
                            let cards: Vec<AnyView> = cands
                                .into_iter()
                                .map(|c| {
                                    let vid = s_field(&c, &["video_id", "id"]).to_string();
                                    let wurl = {
                                        let u = s_field(&c, &["webpage_url", "url"]).to_string();
                                        if u.is_empty() && !vid.is_empty() {
                                            crate::api::fmt_pre("https://www.youtube.com/watch?v=", &(vid))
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
                                        row_kids.push(d::img("pipeline-video-thumb", thumb, String::new(), false));
                                    }
                                    row_kids.push(sk::el_s(
                                        "",
                                        "flex:1;min-width:0;",
                                        vec![
                                            sk::div_ts("sensitive-text", "font-weight:600;", vtitle),
                                            k::div_text(
                                                "field-hint sensitive-text",
                                                meta_parts.join(" · "),
                                            ),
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
                                            search.error.set(None);
                                            spawn_req_res(
                                                "POST",
                                                "/api/v1/youtube/grab-wanted".to_string(),
                                                Some(json!({
                                                    "catalog_item_id": cid_s,
                                                    "node_id": nid_s,
                                                    "video_url": url_s,
                                                })),
                                                Box::new(move |res| {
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
                                                            let _ =
                                                                search.error.try_set(Some(e.to_string()));
                                                            app.toast(
                                                                "danger",
                                                                crate::api::fmt_pre("Download failed: ", &(e)),
                                                            );
                                                        }
                                                    }
                                                }),
                                            );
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
                    crate::components::dom::el2("", d::h3_t("sensitive-text", crate::api::fmt_pre("YouTube Search — ", &disp_title)), crate::components::dom::div_s("card-sub", "Only videos from this title’s official channels appear here. Monarr checks the uploader again before downloading.")),
                    vec![search_row, err_view, loading_skel, results_view],
                )
            })
            .unwrap_or_else(sk::empty)
    }));

    k::div(
        "page-wrap",
        vec![
            pipeline_heading(
                "Wanted and subtitles",
                "Find missing releases, review upgrades and check subtitle requests.",
                d::empty(),
            ),
            toolbar,
            report_banner,
            main_body,
            yt_modal,
        ],
    )
}

fn render_subtitles_wanted_panel(
    app: AppState,
    running: Memo<bool>,
    mode: RwSignal<String>,
) -> AnyView {
    let rows = hk::sig_vals();
    let sub_seq = crate::components::dom::sig_u64(0);
    let sub_loading = hk::sig_bool(false);
    let sub_err = hk::sig_str("");
    let providers = hk::sig_vals();
    let provider_status = hk::sig_str("loading");
    let sub_filter = hk::sig_str("");
    let block_filter = d::sig_str("");
    let block_limit = d::sig_usize(BLOCK_PAGE_SIZE);
    let search_target = RwSignal::new(Option::<(String, String, Value)>::None);
    let local_tick = crate::components::dom::sig_u64(0);

    k::effect(Box::new(move || {
        let _t = app.refresh_tick.get();
        let _lt = local_tick.get();
        let m = mode.get();
        let my_seq = sub_seq.get_untracked().wrapping_add(1);
        sub_seq.set(my_seq);
        if !running.get() {
            rows.set(Vec::new());
            sub_loading.set(false);
            sub_err.set(String::new());
            return;
        }
        rows.set(Vec::new());
        sub_loading.set(true);
        sub_err.set(String::new());
        let ep = match m.as_str() {
            "history" => "/api/v1/subtitles/history?limit=100",
            "blacklist" => "/api/v1/subtitles/blacklist",
            _ => "/api/v1/subtitles/wanted",
        };
        let wanted = m == "wanted";
        let m_chk = m.clone();
        spawn_req_res(
            "GET",
            ep.to_string(),
            None,
            Box::new(move |res| {
                if sub_seq.try_get_untracked() != Some(my_seq)
                    || mode.try_get_untracked() != Some(m_chk)
                {
                    return;
                }
                match res {
                    Ok(v) => {
                        let list = if let Some(a) = v.as_array() {
                            a.clone()
                        } else {
                            arr_field(&v, &["items", "records"]).to_vec()
                        };
                        let _ = rows.try_set(list);
                        let _ = sub_err.try_set(String::new());
                    }
                    Err(e) => {
                        let _ = sub_err.try_set(crate::api::sbuf!(
                            match m.as_str() {
                                "blacklist" => "Could not load blocked subtitles. ",
                                "history" => "Could not load subtitle history. ",
                                _ => "Could not load wanted subtitles. ",
                            },
                            e
                        ));
                    }
                }
                let _ = sub_loading.try_set(false);
            }),
        );
        if !wanted {
            return;
        }
        spawn_req_res(
            "GET",
            "/api/v1/subtitles/providers".to_string(),
            None,
            Box::new(move |res| {
                if sub_seq.try_get_untracked() != Some(my_seq) {
                    return;
                }
                if let Ok(v) = res {
                    let _ = providers.try_set(arr_field(&v, &["providers", "items"]).to_vec());
                    let _ = provider_status.try_set("ready".into());
                } else {
                    let _ = provider_status.try_set("error".into());
                }
            }),
        );
    }));

    let provider_strip = k::dyn_v(Box::new(move || {
        if mode.get() != "wanted" || !running.get() {
            return sk::empty();
        }
        match provider_status.get().as_str() {
            "error" => {
                return d::el2(
                    "banner warn",
                    d::text("Could not check subtitle providers."),
                    d::btn("btn sm", "Retry", move || local_tick.update(|n| *n += 1)),
                )
            }
            "loading" => return d::p_s("field-hint", "Checking subtitle providers…"),
            _ => {}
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
            "Configure providers",
            Box::new(move || app.open_profiles("subtitles")),
        );
        if active.is_empty() {
            crate::components::dom::el2(
                "banner warn",
                crate::components::dom::span_s(
                    "",
                    "Add or enable a provider to download subtitles.",
                ),
                cfg_btn,
            )
        } else {
            let lbl = crate::api::sbuf!("Providers (", active.len(), ") · ", active.join(", "));
            crate::components::dom::el2(
                "subbox row",
                crate::components::dom::el2(
                    "flex wrap",
                    sk::status_badge(if active.is_empty() { "info" } else { "ok" }, lbl),
                    crate::components::dom::span_s(
                        "field-hint",
                        "Automatic checks use the saved language profiles.",
                    ),
                ),
                cfg_btn,
            )
        }
    }));

    let chips = k::dyn_v(Box::new(move || {
        let cur = mode.get();
        let mut btns: Vec<AnyView> = [
            ("wanted", "Wanted"),
            ("history", "History"),
            ("blacklist", "Blocked subtitles"),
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
        if cur == "wanted" && (!rows.with(Vec::is_empty) || !sub_filter.with(String::is_empty)) {
            btns.push(d::input_aria(
                "search",
                "input-sm w-220",
                "Title, episode, file or language",
                "Filter wanted subtitles",
                sub_filter,
                None,
            ));
        }
        if cur == "blacklist"
            && !app.incognito.get()
            && (rows.with(|list| list.len() > 8) || !block_filter.with(String::is_empty))
        {
            btns.push(d::input_aria(
                "search",
                "input-sm w-full",
                "Title, release, language or provider",
                "Filter blocked subtitles",
                block_filter,
                None,
            ));
        }
        k::div("chip-bar", btns)
    }));

    k::div(
        "stack",
        vec![
            provider_strip,
            chips,
            k::dyn_v(Box::new(move || {
                if mode.get() != "wanted" || app.incognito.get() {
                    return sk::empty();
                }
                let Some((stitle, sitem_id, sr)) = search_target.get() else {
                    return sk::empty();
                };
                let heading = crate::api::sbuf!(
                    "Subtitle Search — ",
                    stitle,
                    " (",
                    arr_field(&sr, &["candidates"]).len(),
                    ")"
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
                if !running.get() {
                    return sk::empty();
                }
                let m = mode.get();
                if m != "wanted" && app.incognito.get() {
                    return d::div_s(
                        "banner info",
                        "Turn off Private mode to review these subtitles.",
                    );
                }
                let list = rows.get();
                let s_err = sub_err.get();
                if !s_err.is_empty() && list.is_empty() {
                    return crate::components::dom::el2(
                        "banner warn",
                        d::div_t("f-1 sensitive-text", s_err),
                        d::btn("btn sm", "Retry", move || {
                            local_tick.update(|n| *n += 1);
                        }),
                    );
                }
                if sub_loading.get() && list.is_empty() {
                    return crate::components::dom::div_s("field-hint", "Loading subtitles…");
                }
                if list.is_empty() {
                    let empty = match m.as_str() {
                        "history" => "No subtitle history recorded yet",
                        "blacklist" => "No blocked subtitles",
                        _ => "No missing or unsynced subtitles",
                    };
                    return sk::empty_state(empty, "");
                }
                match m.as_str() {
                    "history" => subtitle_history(&list),
                    "blacklist" => blocked_subtitles(app, &list, block_filter, block_limit),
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
                                    crate::api::sbuf!(title, " · ", ep_code)
                                };
                                let slots = arr_field(&r, &["missing_slots"]);
                                let unsynced = arr_field(&r, &["unsynced_track_ids"]).len();
                                let first_slot = slots.first();
                                let first_lang = first_slot
                                    .map(|s| s_field(s, &["lang"]))
                                    .unwrap_or_default()
                                    .to_string();
                                let first_forced =
                                    first_slot.is_some_and(|s| b_field(s, &["forced"]));
                                let first_hi = first_slot.is_some_and(|s| {
                                    b_field(s, &["hearing_impaired"])
                                        || s_field(s, &["hi"]).eq_ignore_ascii_case("only")
                                });
                                let mut parts = dedupe_slot_labels(slots);
                                if unsynced > 0 {
                                    parts.push(crate::api::fmt_suf(&(unsynced), " unsynced"));
                                }
                                let summary = parts.join(" · ");
                                if !q.is_empty()
                                    && !display_title.to_ascii_lowercase().contains(&q)
                                    && !file_name.to_ascii_lowercase().contains(&q)
                                    && !summary.to_ascii_lowercase().contains(&q)
                                    && !arr_field(&r, &["language_flags"]).iter().any(|f| {
                                        s_field(f, &["name"]).to_ascii_lowercase().contains(&q)
                                            || s_field(f, &["code"]).contains(&q)
                                    })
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
                                            let body = if f_c.is_empty() {
                                                json!({})
                                            } else {
                                                json!({ "file_id": f_c })
                                            };
                                            let id_s = id_c.clone();
                                            let t_s = title_c.clone();
                                            spawn_req_cb(
                                                app,
                                                "POST",
                                                crate::api::fmt_wrap(
                                                    "/api/v1/subtitles/items/",
                                                    &(url_encode(&id_s)),
                                                    "/search",
                                                ),
                                                Some(body),
                                                None,
                                                "Subtitle search failed",
                                                Box::new(move |v| {
                                                    let cnt = arr_field(&v, &["candidates"]).len();
                                                    let _ =
                                                        search_target.try_set(Some((t_s, id_s, v)));
                                                    app.toast(
                                                        "ok",
                                                        crate::api::fmt_wrap(
                                                            "Found ",
                                                            &(cnt),
                                                            " subtitle candidate(s)",
                                                        ),
                                                    );
                                                }),
                                            );
                                        }),
                                    ));
                                }
                                if !fid.is_empty() && !first_lang.is_empty() {
                                    let cid_dl = cid.clone();
                                    let fid_dl = fid;
                                    acts.push(k::btn(
                                        "btn xs",
                                        "Download",
                                        Box::new(move || {
                                            spawn_mutation(
                                                app,
                                                "POST",
                                                crate::api::fmt_wrap(
                                                    "/api/v1/subtitles/files/",
                                                    &(url_encode(&fid_dl)),
                                                    "/download",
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
                                let title_col = crate::components::dom::el4(
                                    "",
                                    sk::sensitive(display_title),
                                    k::language_badges(&r),
                                    if !file_name.is_empty() {
                                        k::div_text(
                                            "field-hint mono trunc sensitive-text",
                                            file_name,
                                        )
                                    } else {
                                        sk::empty()
                                    },
                                    verification::file_badge(&r),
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

const BLOCK_PAGE_SIZE: usize = 20;

fn subtitle_source(row: &Value) -> String {
    let lang = d::language_name(s_field(row, &["language", "lang"]));
    let provider = match s_field(row, &["provider"]).trim() {
        "opensubtitles" => "OpenSubtitles",
        "podnapisi" => "Podnapisi",
        "gestdown" => "Gestdown",
        "subdl" => "SubDL",
        "manual_upload" => "Uploaded",
        "youtube_creator" => "YouTube creator",
        "youtube_auto" => "YouTube automatic",
        name => name,
    };
    match (lang.is_empty(), provider.is_empty()) {
        (true, true) => "Subtitle".into(),
        (false, true) => lang,
        (true, false) => provider.into(),
        (false, false) => crate::api::sbuf!(lang, " · ", provider),
    }
}

fn blocked_subtitles(
    app: AppState,
    rows: &[Value],
    filter: RwSignal<String>,
    limit: RwSignal<usize>,
) -> AnyView {
    let query = filter.get().trim().to_lowercase();
    let visible = limit.get();
    let mut matched = 0;
    let mut cards = vec![d::div_s(
        "field-hint",
        "Allow a subtitle to include it in future searches for the same video. This won’t start a download.",
    )];
    if rows.len() >= 200 {
        cards.push(d::div_s(
            "field-hint",
            "This list covers the 200 most recent blocks.",
        ));
    }
    for row in rows {
        let title = s_field(
            row,
            &[
                "title",
                "item_title",
                "catalog_title",
                "series_title",
                "movie_title",
            ],
        )
        .trim();
        let release = s_field(row, &["release_name", "file_name"])
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or_default()
            .trim();
        let source = subtitle_source(row);
        if !query.is_empty()
            && ![title, release, &source, s_field(row, &["language"])]
                .iter()
                .any(|value| value.to_lowercase().contains(&query))
        {
            continue;
        }
        matched += 1;
        if matched > visible {
            continue;
        }
        let mut lines = Vec::new();
        if !title.is_empty() {
            lines.push(title.to_owned());
        }
        if !release.is_empty() && release != title {
            lines.push(release.to_owned());
        }
        lines.push(source);
        let date = short_iso_time(s_field(row, &["created_at"]));
        if !date.is_empty() {
            lines.push(crate::api::fmt_pre("Blocked ", &date));
        }
        let summary = lines.join(" · ");
        let mut info = vec![d::strong_t(lines.remove(0))];
        if !lines.is_empty() {
            info.push(d::div_t("field-hint", lines.join(" · ")));
        }
        let reason = s_field(row, &["reason"]).trim();
        if !matches!(
            reason.to_ascii_lowercase().as_str(),
            "" | "blocked by user" | "blacklisted by user" | "blacklisted via ui"
        ) {
            info.push(d::div_t("field-hint", reason.to_owned()));
        }
        let id = s_field(row, &["id", "block_id"]);
        let action = if id.is_empty()
            || id.trim() != id
            || id.len() > 256
            || id == "."
            || id.contains("..")
            || id.contains(['/', '\\'])
            || id.chars().any(char::is_control)
        {
            d::div_s(
                "field-hint",
                "Cannot identify this block. Refresh the list.",
            )
        } else {
            let block_id = id.to_owned();
            d::btn("btn sm", "Allow download", move || {
                crate::components::modals::allow_subtitle_download(app, &block_id, &summary);
            })
        };
        cards.push(d::el2(
            "subbox row brk-word",
            d::el("stack g-4 f-240 sensitive-text", info),
            action,
        ));
    }
    if matched == 0 {
        cards.push(d::el2(
            "subbox row",
            d::strong_s("No blocked subtitles match this filter"),
            d::btn("btn sm", "Clear filter", move || filter.set(String::new())),
        ));
    } else if matched > visible {
        cards.push(d::el2(
            "row",
            d::div_t("field-hint", crate::api::sbuf!(visible, " of ", matched)),
            d::btn("btn sm", "Show more", move || {
                limit.update(|n| *n += BLOCK_PAGE_SIZE)
            }),
        ));
    }
    d::el("stack", cards)
}

fn subtitle_history(rows: &[Value]) -> AnyView {
    let cards = rows
        .iter()
        .map(|row| {
            let (tone, label) = match s_field(row, &["action"]) {
                "blacklisted" => ("warn", "Download blocked".to_owned()),
                "unblocked" => ("ok", "Download allowed".to_owned()),
                "manual_upload" => ("ok", "Uploaded".to_owned()),
                "deleted" if b_field(&row["detail_json"], &["file_removed"]) => {
                    ("warn", "File deleted".to_owned())
                }
                "deleted" => ("warn", "Track removed".to_owned()),
                "sync_failed" => ("danger", "Sync failed".to_owned()),
                "synced" => ("ok", "Synced".to_owned()),
                "downloaded" => ("ok", "Downloaded".to_owned()),
                "" => ("info", "Recorded".to_owned()),
                other => ("info", format_token_label(other)),
            };
            let mut details = vec![subtitle_source(row)];
            let score = i_field(row, &["score"]);
            if score > 0 {
                details.push(crate::api::sbuf!(score, "% match"));
            }
            let sync = s_field(row, &["sync_engine"]);
            if !matches!(sync, "" | "none") {
                details.push(crate::api::fmt_pre("Sync with ", sync));
            }
            d::el2(
                "subbox stack g-4 brk-word sensitive-text",
                d::el2(
                    "row",
                    sk::status_badge(tone, label),
                    d::div_t("field-hint", short_iso_time(s_field(row, &["created_at"]))),
                ),
                d::div_t("", details.join(" · ")),
            )
        })
        .collect();
    d::el("stack g-4", cards)
}

// ── Cross-Seed & History Helpers ─────────────────────────────────────────────

fn format_token_label(raw: &str) -> String {
    let cleaned = raw.trim().replace('_', " ");
    if cleaned.is_empty() {
        return String::new();
    }
    cleaned
        .split_whitespace()
        .map(cap_first_ascii)
        .collect::<Vec<_>>()
        .join(" ")
}

#[inline(never)]
fn time_cell_view(raw: &str) -> AnyView {
    let (rel, local, tip) = format_local_time_parts(raw);
    if (rel.is_empty() || rel == "—") && local.is_empty() {
        return crate::components::dom::span_s("field-hint", "—");
    }
    let mut kids = Vec::with_capacity(2);
    if !rel.is_empty() {
        kids.push(k::span("time-rel", rel));
    }
    if !local.is_empty() {
        kids.push(k::span("time-local", local));
    }
    d::el_title("time-cell", tip, kids)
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
    } else if reason_lc.starts_with("dry_run:") {
        (
            "info",
            if partial {
                "Partial preview"
            } else {
                "Preview"
            }
            .into(),
        )
    } else if verified {
        ("accent", "Verified".to_string())
    } else if matched_files > 0 && partial {
        (
            "warn",
            crate::api::sbuf!("Partial ", matched_files, "/", total_files),
        )
    } else if matched_files > 0 {
        (
            "info",
            crate::api::sbuf!("Matched ", matched_files, "/", total_files),
        )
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
    let cs_matches_seq = crate::components::dom::sig_u64(0);
    let cs_matches_loading = hk::sig_bool(true);
    let cs_matches_err = hk::sig_str("");
    let cs_config = hk::sig_null();
    let search_busy = hk::sig_bool(false);
    let search_report = crate::components::dom::sig_opt_val();
    let upload_busy = hk::sig_bool(false);
    let upload_result = crate::components::dom::sig_opt_val();
    let explainer_open = hk::sig_bool(false);
    crossseed::watch(app, status, cs_config, diag, search_busy);

    k::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        let my_seq = cs_matches_seq.get_untracked().wrapping_add(1);
        cs_matches_seq.set(my_seq);
        cs_matches_loading.set(true);
        cs_matches_err.set(String::new());
        spawn_req_res(
            "GET",
            "/api/v1/crossseed/matches".to_string(),
            None,
            Box::new(move |res| {
                if cs_matches_seq.try_get_untracked() != Some(my_seq) {
                    return;
                }
                match res {
                    Ok(v) => {
                        let _ = matches.try_set(arr_field(&v, &["matches", "items"]).to_vec());
                        let _ = cs_matches_err.try_set(String::new());
                    }
                    Err(e) => {
                        let _ = cs_matches_err.try_set(e.to_string());
                    }
                }
                let _ = cs_matches_loading.try_set(false);
            }),
        );
    }));

    let toolbar = crate::components::dom::el2(
        "toolbar",
        crate::components::dom::el2(
            "toolbar-group",
            d::btn_dyn(
                || "btn sm primary",
                move || crossseed::disabled(status, cs_config, search_busy, false),
                move || {
                    if search_busy.get() {
                        "Preview running…"
                    } else {
                        "Preview matches"
                    }
                    .into()
                },
                move || {
                    if search_busy.get_untracked() {
                        return;
                    }
                    spawn_req_cb(
                        app,
                        "POST",
                        "/api/v1/crossseed/search".to_string(),
                        Some(json!({ "dry_run": true })),
                        Some(search_busy),
                        "Could not preview matches",
                        Box::new(move |v| {
                            let searched = i_field(&v, &["targets_searched"]).max(0);
                            let matched = i_field(&v, &["matched_count"]).max(0);
                            let _ = search_report.try_set(Some(v));
                            app.toast(
                                "ok",
                                crate::api::sbuf!(
                                    "Preview complete · ",
                                    searched,
                                    " searched, ",
                                    matched,
                                    " matched"
                                ),
                            );
                            app.trigger_refresh();
                        }),
                    );
                },
            ),
            d::show_if(
                move || cs_config.with(|c| c["dry_run"].as_bool() == Some(false)),
                move || {
                    d::btn_dyn(
                        || "btn sm",
                        move || crossseed::disabled(status, cs_config, search_busy, true),
                        || "Search and add verified matches".into(),
                        move || {
                            app.danger_confirm.set(Some(crate::state::DangerConfirmReq {
                                title: "Search and add verified matches".to_string(),
                                subtitle: "Starts a new search and spends provider quota."
                                    .to_string(),
                                blast_summary:
                                    "This may link files and add verified torrents to the client. It does not apply the preview. To reuse a result, recheck just that match instead."
                                        .to_string(),
                                confirm_label: "Search and add matches".to_string(),
                                ack_label: Some(
                                    "I checked the link settings and want to add verified matches to the client."
                                        .to_string(),
                                ),
                                endpoint: "/api/v1/crossseed/search".to_string(),
                                method: "POST".to_string(),
                                payload: json!({ "dry_run": false }),
                                on_done_msg: "Search ended. Review the batch for additions, holds and errors.".to_string(),
                            }));
                        },
                    )
                },
            ),
        ),
        crate::components::dom::el1(
            "toolbar-group",
            pk::btn_ex(pk::BtnCfg {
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
            }),
        ),
    );

    let explainer = k::show_if(
        Box::new(move || explainer_open.get()),
        Box::new(|| {
            let steps: Vec<AnyView> = [
                (
                    "1. Compare files",
                    "Monarr compares torrent metadata with files already on disk. Use Preview to review matches before adding them.",
                ),
                (
                    "2. Link existing files",
                    "Live additions follow the configured link method. Hardlinks require a shared filesystem.",
                ),
                (
                    "3. Add to the client",
                    "When live additions are enabled, Monarr can add verified matches to your torrent client. Check the link and pause settings below.",
                ),
            ]
            .into_iter()
            .map(|(t, h)| {
                crate::components::dom::el2("subbox", k::div_text("field-label", t.to_string()), k::div_text("field-hint", h.to_string()))
            })
            .collect();
            crate::components::dom::el1(
                "explainer-banner",
                sk::el_s(
                    "explainer-banner-body",
                    "gap:8px;",
                    vec![
                        crate::components::dom::el2(
                            "row",
                            crate::components::dom::span_s(
                                "explainer-banner-title",
                                "How Cross-Seed Works",
                            ),
                            crate::components::dom::span_s(
                                "explainer-banner-text",
                                "Reuse verified files for other trackers",
                            ),
                        ),
                        sk::el_s("three-col", "gap:8px;", steps),
                    ],
                ),
            )
        }),
    );

    let kpi_section = k::dyn_v(Box::new(move || {
        let st = status.get();
        let d = diag.get();
        if st.get("counts").is_none() {
            return d::empty();
        }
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
        let due = st.get("eligibility").unwrap_or(&Value::Null);
        let next = |key: &str| {
            let t = s_field(due, &[key]);
            if t.is_empty() {
                "none cooling down".into()
            } else {
                crate::api::fmt_pre("next cooldown ends ", &format_local_time_parts(t).1)
            }
        };
        let last_searched_raw = cursor
            .map(|c| s_field(c, &["last_searched_at"]))
            .unwrap_or("");
        let (last_q_rel, _, last_q_tip) = format_local_time_parts(last_searched_raw);

        let matches_det = crate::api::sbuf!(
            injected_count,
            " injected · ",
            unique_trackers,
            " trackers · ",
            fmt_bytes(crossseed_bytes),
            " saved"
        );
        let safe_det = crate::api::sbuf!(
            link_lbl,
            " · Library hardlinks: ",
            fmt_bytes(lib_saved),
            " deduped"
        );
        crate::components::dom::el4("kpi-grid", sk::kpi_card("Cross-Seed Matches", total_matched.to_string(), matches_det), sk::kpi_card(
                    "Hardlink Safety",
                    if d.is_null() {
                        "Unavailable"
                    } else if safe {
                        "Verified"
                    } else {
                        "Check"
                    }
                    .to_string(),
                    safe_det,
                ), sk::kpi_card("Saved targets",total_targets.to_string(),format!("{pending} pending · {} outside age window · {quota_deferred} live quota holds · {} preview holds",i_field(due,&["age_excluded"]),i_field(due,&["preview_deferred"]))), crate::components::dom::el4("kpi-card", crate::components::dom::strong_s("Due by age and cooldown"), d::div_t("overview-detail",format!("Live · {} · {}",i_field(due,&["due_live"]),next("next_live"))), d::div_t("overview-detail",format!("Preview · {} · {}",i_field(due,&["due_preview"]),next("next_preview"))), hk::span_ex("field-hint","",last_q_tip,if last_searched_raw.is_empty(){"No saved live timestamp".into()}else{format!("Latest live check · {last_q_rel}")})))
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
                        crate::components::dom::el2(
                            "flex",
                            crate::components::dom::badge_s("info", "Dry-Run"),
                            k::btn(
                                "btn xs",
                                "Dismiss",
                                Box::new(move || search_report.set(None)),
                            ),
                        ),
                    ),
                    k::div(
                        "chip-bar",
                        vec![
                            k::span(
                                "badge",
                                crate::api::fmt_pre("Targets Discovered: ", &(discovered)),
                            ),
                            k::span("badge info", crate::api::fmt_pre("Searched: ", &(searched))),
                            k::span(
                                "badge",
                                crate::api::fmt_pre("Candidates Evaluated: ", &(evals)),
                            ),
                            k::span(
                                "badge",
                                crate::api::fmt_pre("Pre-Fetch Skipped: ", &(skipped)),
                            ),
                            k::span(
                                if matched > 0 { "badge ok" } else { "badge" },
                                crate::api::fmt_pre("Matched: ", &(matched)),
                            ),
                            k::span(
                                if deferred > 0 { "badge warn" } else { "badge" },
                                crate::api::fmt_pre("Quota Deferred: ", &(deferred)),
                            ),
                            k::span(
                                if err_cnt > 0 {
                                    "badge danger"
                                } else {
                                    "badge ok"
                                },
                                crate::api::fmt_pre("Errors: ", &(err_cnt)),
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
                            .map(|err| k::div_text("field-hint mono sensitive-text", err))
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
                crate::api::fmt_pre("Mode: ", &(format_token_label(match_mode))),
            ));
        }
        if !link_type.is_empty() {
            policy_chips.push(k::span(
                "badge",
                crate::api::fmt_pre("Link: ", &(format_token_label(link_type))),
            ));
        }
        policy_chips.push(k::span(
            "badge",
            crate::api::fmt_pre("Verify Pieces: ", &(if verify { "On" } else { "Off" })),
        ));
        policy_chips.push(k::span(
            "badge",
            crate::api::fmt_pre("Inject Paused: ", &(if paused { "Yes" } else { "No" })),
        ));
        policy_chips.push(k::span(
            "badge",
            crate::api::fmt_pre("Triggers: ", &(trig_lbl)),
        ));
        if !link_dir.is_empty() {
            policy_chips.push(k::span(
                "field-hint mono sensitive-text crossseed-dir",
                crate::api::fmt_pre("Link directory · ", &(link_dir)),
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
                    let lbl = if verified && b_field(&res, &["partial_match"]) {
                        "Partial · readable pieces verified only".to_string()
                    } else if verified {
                        "Full match · pieces verified".to_string()
                    } else {
                        crate::api::sbuf!(mf, "/", tf, " Files Matched")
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
                    let mut box_kids = vec![crate::components::dom::el2(
                        "row",
                        k::div("flex wrap", left),
                        k::btn("btn xs", "Clear", Box::new(move || upload_result.set(None))),
                    )];
                    box_kids.push(d::div_t("overview-detail",format!("{mf}/{tf} files matched · {} skipped · {} missing · no files linked or torrents added",i_field(&res,&["skipped_files"]),fmt_bytes(i_field(&res,&["missing_bytes"]).max(0) as u64))));
                    if !reason.is_empty() {
                        box_kids.push(k::div_text("field-hint sensitive-text", reason));
                    }
                    box_kids.push(d::div_t("field-hint",if verified {"Review the match and your link policy before any live action.".into()} else {"Check that the source files are present and indexed before trying again.".into()}));
                    sk::el_s("subbox stack", "gap:6px;", box_kids)
                }))
            }),
        );

        let rules = if cfg.get("dry_run").is_none() {
            crate::components::dom::div_s(
                "banner warn",
                "Automatic rules unavailable. Retry the settings load.",
            )
        } else {
            let partial = if b_field(&cfg, &["allow_partial_match"]) {
                format!("For unpadded v1 torrents, partial matches may miss up to {}. Strict trackers have additional limits. Only complete readable pieces can be verified. Partial additions remain paused.",fmt_bytes(i_field(&cfg,&["max_size_diff_bytes"]).max(0) as u64))
            } else {
                "Partial matches are disabled.".into()
            };
            crate::components::dom::el3(
                "card stack",
                sk::card_head(
                    "How automatic matches are handled",
                    if cfg_dry {
                        "Preview only · no links or client changes"
                    } else {
                        "Live · eligible matches can be linked and added to the client"
                    },
                    vec![],
                ),
                d::div_t(
                    "overview-detail",
                    format!(
                        "{} · {} · {}. {partial}",
                        if verify {
                            "Verify pieces during preview and live checks"
                        } else {
                            "Verify pieces before live addition"
                        },
                        format_token_label(link_type),
                        if paused {
                            "Add paused"
                        } else {
                            "Client can resume after checks"
                        }
                    ),
                ),
                k::div("chip-bar", policy_chips),
            )
        };
        crate::components::dom::el2("stack",
            d::details_box("subbox", "field-label", d::text("How files are verified, linked and added"), vec![rules]),
            crate::components::dom::el3("card", sk::card_head("Check one .torrent against your files","Choosing a file immediately sends its metadata to Monarr. Maximum 2 MiB.",vec![]), crate::components::dom::el2("file-drop-row", sk::el_s(
                            "stack",
                            "gap:4px;flex:1;min-width:220px;",
                            vec![
                                d::span_s("field-label", "Choose a .torrent to preview"),
                                crate::components::dom::div_s("field-hint", "This can save a test result. No indexer search, file links or additions to the torrent client."),
                            ],
                        ), crate::components::dom::el2("flex wrap", d::file_input("Choose a .torrent to preview",
                                    ".torrent,application/x-bittorrent",
                                    Box::new(move || upload_busy.get()),
                                    Box::new(move |input, file| {
                                        upload_result.set(None);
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
                                                        crate::api::sbuf!("Tested ", fname, ": ", mf, "/", tf, " files matched (dry-run)"),
                                                    );
                                                    app.trigger_refresh();
                                                }
                                                Err(e) => app.toast(
                                                    "danger",
                                                    crate::api::fmt_pre("Test upload failed: ", &(e)),
                                                ),
                                            }
                                            let _ = upload_busy.try_set(false);
                                        });
                                    }),
                                ), k::show_if(
                                    Box::new(move || upload_busy.get()),
                                    Box::new(|| crate::components::dom::span_s("badge info", "Testing...")),
                                ))), upload_res_view))
    }));

    let recent_card = crate::components::dom::el2(
        "card",
        pk::card_head_sub(
            "Recent match checks",
            "Why releases were matched or skipped".to_string(),
            k::dyn_v(Box::new(move || {
                let cnt = status
                    .get()
                    .get("runtime")
                    .map(|r| arr_field(r, &["recent_outcomes"]).len())
                    .unwrap_or(0);
                k::span("badge mono", crate::api::fmt_suf(&(cnt), " recent"))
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
                        "Preview matches or check a .torrent file to see why a release matched or was skipped.",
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
                    let mut cand_kids = vec![sk::sensitive(str_or_dash(name))];
                    if !trig.is_empty() {
                        cand_kids.push(crate::components::dom::el1(
                            "",
                            k::span("badge", format_token_label(&trig)),
                        ));
                    }
                    sk::tr_cells(vec![
                        sk::td_v("", sk::el_s("stack", "gap:3px;", cand_kids)),
                        sk::td_t("sensitive-text", str_or_dash(tracker)),
                        sk::td_v("", sk::status_badge(tone, lbl)),
                        sk::td_t("field-hint sensitive-text", str_or_dash(reason)),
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
    );

    let matches_card = crate::components::dom::el2(
        "card",
        pk::card_head_sub(
            "Cross-Seed Matches",
            "Verified matches and additions to your client".to_string(),
            k::dyn_v(Box::new(move || {
                k::span(
                    "badge mono",
                    crate::api::fmt_suf(&(matches.get().len()), " logged"),
                )
            })),
        ),
        k::dyn_v(Box::new(move || {
            let list = matches.get();
            let cs_err = cs_matches_err.get();
            if !cs_err.is_empty() && list.is_empty() {
                return crate::components::dom::el2(
                    "banner warn",
                    d::div_t(
                        "f-1 sensitive-text",
                        crate::api::fmt_pre("Failed to load cross-seed matches: ", &cs_err),
                    ),
                    d::btn("btn sm", "Retry", move || app.trigger_refresh()),
                );
            }
            if cs_matches_loading.get() && list.is_empty() {
                return crate::components::dom::div_s("field-hint", "Loading cross-seed matches…");
            }
            if list.is_empty() {
                return sk::empty_state(
                    "No cross-seed matches logged yet",
                    "Verified matches and additions to your client will appear here.",
                );
            }
            let rows: Vec<AnyView> = list
                .into_iter()
                .map(|m| {
                    let title = s_field(&m, &["candidate_name", "release_title", "title", "name"])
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
                    let mut rel_kids = vec![sk::sensitive(str_or_dash(title))];
                    if tf > 0 || !reason.is_empty() {
                        let sub_txt = if tf > 0 && !reason.is_empty() {
                            crate::api::sbuf!(mf, "/", tf, " files · ", reason)
                        } else if tf > 0 {
                            crate::api::sbuf!(mf, "/", tf, " files")
                        } else {
                            reason
                        };
                        rel_kids.push(k::div_text("field-hint sensitive-text", sub_txt));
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
                        sk::td_t("sensitive-text", str_or_dash(tracker)),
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
    );

    k::div(
        "page-wrap",
        vec![
            pipeline_heading(
                "Cross-seed",
                "Share files you already have on another tracker without downloading them again.",
                d::empty(),
            ),
            crossseed::cost(app, cs_config, status, diag),
            toolbar,
            crossseed::run_status(app, cs_config, status, search_busy),
            explainer,
            report_card,
            d::hide_when(
                Box::new(move || {
                    matches.with(Vec::is_empty) && cs_matches_err.with(String::is_empty)
                }),
                matches_card,
            ),
            d::hide_when(
                Box::new(move || {
                    status.with(|s| arr_field(&s["runtime"], &["recent_outcomes"]).is_empty())
                }),
                recent_card,
            ),
            policy_card,
            d::details_box(
                "card stack",
                "card-title",
                d::text("Search activity, sources and storage checks"),
                vec![kpi_section, crossseed::sources(status, cs_config)],
            ),
        ],
    )
}

// ── History & Blocklist Workspace ────────────────────────────────────────────

fn history_workspace(app: AppState) -> AnyView {
    let mode = hk::sig_str("history");
    let search_q = hk::sig_str("");
    let indexer_filter = hk::sig_str("all");

    let page = d::sig_null();
    let offset = crate::components::dom::sig_usize(0);
    let sequence = RwSignal::new(0u32);
    let selected = d::sig_null();
    let opened = crate::components::dom::sig_bool(false);
    let scope = Memo::new(move |_| (mode.get(), search_q.get(), indexer_filter.get()));
    let previous = RwSignal::new(None);
    k::effect(Box::new(move || {
        let _tick = app.refresh_tick.get();
        let current = scope.get();
        let mut start = offset.get();
        if previous.get_untracked().as_ref() != Some(&current) {
            previous.set(Some(current.clone()));
            if start != 0 {
                offset.set(0);
                return;
            }
            start = 0;
        }
        let (tab, query, filter) = current;
        let indexer = if filter == "all" { "" } else { &filter };
        let ticket = sequence.get_untracked().wrapping_add(1);
        sequence.set(ticket);
        page.set(Value::Null);
        let url = format!(
            "/api/v1/activity/{tab}?offset={start}&q={}&indexer={}",
            url_encode(query.trim()),
            url_encode(indexer)
        );
        spawn_req_res(
            "GET",
            url,
            None,
            Box::new(move |result| {
                if sequence.try_get_untracked() == Some(ticket) {
                    let _ = page.try_set(result.unwrap_or_else(|_| json!({"error":true})));
                }
            }),
        );
    }));
    let indexer_options = Memo::new(move |last: Option<&Vec<String>>| {
        let response = page.get();
        if response.get("indexers").is_none() {
            return last.cloned().unwrap_or_default();
        }
        arr_field(&response, &["indexers"])
            .iter()
            .filter_map(|v| v.as_str().map(ToOwned::to_owned))
            .collect::<Vec<_>>()
    });

    let toolbar = crate::components::dom::el2(
        "toolbar",
        d::segmented_cb(
            vec![
                ("history", "Download & import history"),
                ("blocklist", "Blocklist"),
            ],
            mode,
            move |val| {
                mode.set(val.to_string());
                search_q.set(String::new());
                indexer_filter.set("all".to_string());
            },
        ),
        d::hide_when(
            Box::new(move || {
                offset.get() == 0
                    && search_q.with(String::is_empty)
                    && indexer_filter.get() == "all"
                    && page.with(|p| p.get("total").and_then(Value::as_u64) == Some(0))
            }),
            crate::components::dom::el4(
                "toolbar-group",
                d::input_aria(
                    "search",
                    "input-sm pipeline-history-search",
                    "Filter release, indexer, event, reason...",
                    "Filter history or blocklist entries",
                    search_q,
                    None,
                ),
                d::hide_when(
                    Box::new(move || {
                        indexer_options.with(Vec::is_empty) && indexer_filter.get() == "all"
                    }),
                    d::select_ex(
                        "",
                        "input-sm",
                        "Filter by indexer",
                        Box::new(move || indexer_filter.get()),
                        Box::new(move |v| indexer_filter.set(v)),
                        Box::new(move || all_set_opts("All Indexers", indexer_options.get())),
                    ),
                ),
                k::show_if(
                    Box::new(move || !search_q.get().is_empty() || indexer_filter.get() != "all"),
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
                    let value = page.get();
                    let Some(count) = value.get("total").and_then(Value::as_u64) else {
                        return sk::empty();
                    };
                    let start = i_field(&value, &["offset"]).max(0) as usize;
                    let end = start + arr_field(&value, &["records"]).len();
                    if start == 0 && end >= count as usize || end == start {
                        return d::empty();
                    }
                    let label = crate::api::sbuf!(start + 1, "–", end, " of ", count);
                    crate::components::dom::el3(
                        "flex wrap",
                        d::btn_boxed(
                            "btn xs",
                            "Previous".into(),
                            start == 0,
                            Box::new(move || offset.set(start.saturating_sub(50))),
                        ),
                        k::span("badge mono", label),
                        d::btn_boxed(
                            "btn xs",
                            "Next".into(),
                            end >= count as usize,
                            Box::new(move || offset.set(end)),
                        ),
                    )
                })),
            ),
        ),
    );

    let card_body = k::dyn_v(Box::new(move || {
        let is_blocklist = mode.get() == "blocklist";
        let loaded = page.get();
        if loaded.is_null() {
            return crate::components::dom::div_s("field-hint", "Loading records…");
        }
        if loaded.get("total").is_none() {
            return d::btn("btn", "Could not load records · Retry", move || {
                app.trigger_refresh()
            });
        }
        let filtered = arr_field(&loaded, &["records"]).to_vec();
        if filtered.is_empty() {
            if offset.get() > 0 {
                return d::empty_state_actions(
                    "No more records on this page",
                    "The list may have changed.",
                    vec![d::btn("btn sm", "First page", move || offset.set(0))],
                );
            }
            if !search_q.get().is_empty() || indexer_filter.get() != "all" {
                return sk::empty_state(
                    "No matching records",
                    "Change the search or clear your filters.",
                );
            }
            return if is_blocklist {
                sk::empty_state(
                    "No blocked releases",
                    "A release you block will appear here so you can allow it again.",
                )
            } else {
                sk::empty_state(
                    "No download history yet",
                    "When Monarr selects or imports a release, its result will appear here.",
                )
            };
        }
        let headers: &'static [&'static str] =
            &["Release", "Indexer", "Event / Reason", "Time", "Actions"];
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
                let mut ev_kids = vec![crate::components::dom::el1("", sk::status_badge(ev_tone, ev_label))];
                if !reason.is_empty() {
                    ev_kids.push(k::div_text("field-hint sensitive-text", reason));
                }
                let title_disp = str_or_dash(title);
                let show = move || { selected.set(it.clone()); opened.set(true); };
                let link = show.clone();
                let mut cells = vec![
                    sk::td_v("", d::btn_boxed("btn ghost sm sensitive-text release-detail-link",
                        title_disp.clone(), false, Box::new(link))),
                    sk::td_v("", sk::el_s("flex wrap", "gap:6px;", idx_kids)),
                    sk::td_v("", sk::el_s("stack", "gap:3px;", ev_kids)),
                    sk::td_v("", time_view),
                ];
                let mut actions = vec![d::btn("btn xs", "Details", show)];
                if is_blocklist {
                    let id_dis = row_id.clone();
                    let id_clk = row_id;
                    let title_bl = title_disp;
                    actions.push(k::btn_dis(
                        "btn xs danger",
                        "Remove from blocklist",
                        Box::new(move || id_dis.is_empty()),
                        "",
                        Box::new(move || {
                            if id_clk.is_empty() {
                                return;
                            }
                            app.confirm_delete(
                                "Remove from Blocklist?",
                                title_bl.clone(),
                                "Removes this release rule so future searches may grab it again. No torrents or files will be deleted. Other rules may still apply.".to_string(),
                                "Remove Entry",
                                crate::api::fmt_pre(
                                    "/api/v1/activity/blocklist/",
                                    &(url_encode(&id_clk)),
                                ),
                                "Blocklist entry removed. Other policies may apply.",
                            );
                        }),
                    ));
                }
                cells.push(sk::td_v("", d::el("flex wrap", actions)));
                sk::tr_cells(cells)
            })
            .collect();
        d::table_wrap(headers, "activity-table", rows)
    }));

    crate::components::dom::el4(
        "page-wrap",
        pipeline_heading(
            "History and blocklist",
            "Review past downloads and releases excluded from future searches.",
            d::empty(),
        ),
        toolbar,
        crate::components::dom::el1("card", card_body),
        d::modal_narrow(opened, "Release details", move || {
            let record = selected.get_untracked();
            let field = |key| s_field(&record, &[key]).to_string();
            let event = field("outcome");
            let protocol = field("protocol");
            let hash = field("info_hash");
            let mut body = vec![
                sk::sensitive(field("release_title")),
                d::div_t(
                    "field-label",
                    crate::api::sbuf!(event, " · ", field("created_at")),
                ),
                d::div_t(
                    "field-hint sensitive-text",
                    crate::api::fmt_pre("Indexer · ", &str_or_dash(field("indexer_id"))),
                ),
                sk::sensitive(crate::api::fmt_pre(
                    "Library · ",
                    &str_or_dash(field("library_title")),
                )),
                d::div_t(
                    "field-hint sensitive-text",
                    crate::api::fmt_pre("Reason · ", &str_or_dash(field("reason"))),
                ),
            ];
            if event.eq_ignore_ascii_case("snatched") {
                body.push(crate::components::dom::div_s(
                    "field-hint",
                    "Selected for download. Import is not confirmed by this event.",
                ));
            }
            if protocol.is_empty() || protocol.eq_ignore_ascii_case("torrent") {
                if !hash.is_empty() {
                    body.push(sk::sensitive(hash.clone()));
                }
                body.push(inspection::transfer_preview(hash, None, None));
            } else {
                body.push(d::div_t(
                    "field-hint",
                    crate::api::fmt_suf(&protocol, " · No torrent to inspect."),
                ));
            }
            d::el("stack release-detail", body)
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_transfer_requires_a_magnet_query_or_a_file() {
        for value in ["", "   ", "magnet:", "magnet:?", "https://example.test/"] {
            assert!(!looks_like_magnet(value));
        }
        assert!(looks_like_magnet("  MAGNET:?xt=urn:btih:example  "));
    }

    #[test]
    fn transfer_clients_distinguish_disabled_offline_and_writable_routes() {
        let route = json!({
            "registered_backends": ["qbittorrent", "usenet"],
            "clients": [{"backend":"qbittorrent","reachable":true}]
        });
        let offline = [json!({"reachable":false})];
        let disabled = transfer_clients(&route, &offline, (false, false, false), false, true);
        assert!(disabled == TransferClients::default());
        let failed = transfer_clients(&route, &offline, (true, false, false), false, false);
        assert!(failed.offline && !failed.online && !failed.torrent && !failed.nzb);
        let partial = transfer_clients(&route, &offline, (true, true, false), false, false);
        assert!(partial.offline && partial.online && !partial.torrent && partial.nzb);
        let read_only = [json!({"reachable":true,"read_only":true})];
        let view = transfer_clients(&route, &read_only, (true, false, false), false, false);
        assert!(view.online && !view.torrent && !view.nzb);
        let locked = transfer_clients(&route, &[], (true, true, false), true, false);
        assert!(locked.online && !locked.torrent && !locked.nzb);
        let transmission = json!({
            "registered_backends":["transmission"],
            "clients":[{"backend":"transmission","reachable":true}]
        });
        let other = transfer_clients(&transmission, &[], (true, false, false), false, false);
        assert!(other.torrent && !other.qbit && !other.nzb);
        let swarm = json!({
            "registered_backends":["monarr_swarm"],
            "clients":[{"backend":"monarr_swarm","reachable":true,"read_only":false}]
        });
        let swarm_only = transfer_clients(&swarm, &[], (false, false, true), false, false);
        assert!(
            swarm_only.online
                && swarm_only.mycelium_only()
                && swarm_only.mycelium_live
                && !swarm_only.qbit
                && !swarm_only.nzb
                && !swarm_only.uncertain
        );
        assert!(transfer_clients(&Value::Null, &[], (true, false, false), false, false).uncertain);
    }

    #[test]
    fn mycelium_staging_respects_locks_and_writable_external_clients() {
        let route = json!({
            "registered_backends":["monarr_swarm","qbittorrent","usenet"],
            "clients":[{"backend":"monarr_swarm","api_version":"swarm-v1","reachable":false}]
        });
        let active = (true, true, true);
        let fleet = [json!({"reachable":true,"read_only":true})];
        let local = transfer_clients(&route, &fleet, active, false, false);
        assert!(local.mycelium_only() && !local.mycelium_live && local.nzb);
        let locked = transfer_clients(&route, &fleet, active, true, false);
        assert!(!locked.torrent && !locked.nzb);
        let writable = [json!({"reachable":true})];
        let mixed = transfer_clients(&route, &writable, active, false, false);
        assert!(mixed.torrent && !mixed.mycelium_only() && mixed.nzb);
        assert!(mixed.mycelium && !mixed.mycelium_live && mixed.qbit_writable);
        assert!(!locked.mycelium && !local.qbit_writable);
        let timeout = json!({
            "registered_backends":["monarr_swarm"],
            "clients":[{"backend":"monarr_swarm","api_version":null,"reachable":false}]
        });
        assert!(!transfer_clients(&timeout, &[], active, false, false).torrent);
    }

    #[test]
    fn pipeline_helpers_preserve_formatting_and_endpoints() {
        assert_eq!(str_or_dash(String::new()), "—");
        assert_eq!(str_or_dash("val".to_string()), "val");
        assert_eq!(split_csv(" a, , b ,c "), vec!["a", "b", "c"]);
        assert_eq!(split_csv(" , "), Vec::<String>::new());
        assert_eq!(
            transfer_ep("abc/123", "/trackers"),
            "/api/v1/transfers/abc%2F123/trackers"
        );
        assert_eq!(
            transfer_ep("a b/café-_.!~*'()", "/files"),
            "/api/v1/transfers/a%20b%2Fcaf%C3%A9-_.!~*'()/files"
        );
    }

    #[test]
    fn focus_and_selection_follow_client_identity_across_reorders_and_filters() {
        let a = TransferRow::from_value(&json!({"instance_id":"a", "info_hash":"same"}));
        let b = TransferRow::from_value(&json!({"instance_id":"b", "info_hash":"same"}));
        let key = a.key.clone();
        let picked = BTreeSet::from([key.clone()]);
        let mut rows = [Arc::new(a), Arc::new(b)];
        rows.swap(0, 1);
        assert_eq!(focused_position(&rows, &key), Some(1));
        assert_eq!(visible_targets(&rows, &picked), ["same"]);
        assert_eq!(focused_position(&rows[..1], &key), None);
        assert!(visible_targets(&rows[..1], &picked).is_empty());
    }

    #[test]
    fn transfer_bucket_and_filter_match_expected_states() {
        assert!(matches!(
            transfer_bucket("downloading", "stalledDL"),
            TransferBucket::StalledDl
        ));
        assert!(matches!(
            transfer_bucket("seeding", "stalledUP"),
            TransferBucket::Seeding
        ));
        let row = TransferRow::from_value(&json!({
            "state": "downloading", "client_state": "stalledDL", "progress": 0.5
        }));
        assert!(transfer_matches_state(&row, "downloading"));
        assert!(transfer_matches_state(&row, "stalled_dl"));
        assert!(!transfer_matches_state(&row, "active"));
    }

    #[test]
    fn transfer_visual_norm_pct_and_option_helpers() {
        assert_eq!(norm_pct(0.5), 50.0);
        assert_eq!(norm_pct(1.0), 100.0);
        assert_eq!(norm_pct(75.0), 75.0);
        assert_eq!(norm_pct(150.0), 100.0);

        let (tone, _, lbl) = transfer_status_visual("seeding", "stalledUP");
        assert_eq!((tone, lbl.as_str()), ("ok", "seeding (idle)"));
        let (tone, _, lbl) = transfer_status_visual("downloading", "metaDL");
        assert_eq!((tone, lbl.as_str()), ("accent", "fetching metadata"));
        let (tone, _, lbl) = transfer_status_visual("error", "");
        assert_eq!((tone, lbl.as_str()), ("danger", "error"));
        let (tone, _, lbl) = transfer_status_visual("customState", "");
        assert_eq!((tone, lbl.as_str()), ("info", "customState"));

        assert_eq!(
            all_set_opts("All Trackers", vec!["t1".into(), "t2".into()]),
            vec![
                ("all".into(), "All Trackers".into()),
                ("t1".into(), "t1".into()),
                ("t2".into(), "t2".into()),
            ]
        );
        let cats = vec![json!({"name": "tv"}), json!({"name": ""})];
        assert_eq!(
            cat_opts_from_values("None", &cats),
            vec![("".into(), "None".into()), ("tv".into(), "tv".into())]
        );
    }

    #[test]
    fn wanted_preview_search_attrs_respects_tab_and_kind() {
        assert_eq!(
            wanted_preview_search_attrs("missing", "all"),
            Some(("missing", "all".to_string()))
        );
        assert_eq!(
            wanted_preview_search_attrs("missing", "tv"),
            Some(("missing", "tv".to_string()))
        );
        assert_eq!(
            wanted_preview_search_attrs("missing", "movie"),
            Some(("missing", "movie".to_string()))
        );
        assert_eq!(wanted_preview_search_attrs("missing", "youtube"), None);
        assert_eq!(
            wanted_preview_search_attrs("cutoff", "youtube"),
            Some(("cutoff", "all".to_string()))
        );
        assert_eq!(
            wanted_preview_search_attrs("cutoff", "tv"),
            Some(("cutoff", "all".to_string()))
        );
        assert_eq!(wanted_preview_search_attrs("unreleased", "all"), None);
        assert_eq!(wanted_preview_search_attrs("queue", "all"), None);
        assert_eq!(wanted_preview_search_attrs("subtitles", "all"), None);
    }
}
