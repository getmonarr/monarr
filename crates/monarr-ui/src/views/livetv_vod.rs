use super::{ask_danger, lt, trigger_vod_download};
use crate::api::{
    arr_field, document, document_is_visible, fmt_bytes, get_stored, i_field, s_field, set_stored,
    spawn_req_res, url_encode, window,
};
use crate::components::icons::IconKind;
use crate::components::modals::ui_kit as k;
use crate::components::{dom, seasons};
use crate::json_lite::{json, Value};
use crate::state::{AppState, LiveTvSubTab, OpsTab, Route};
use crate::views::overview::count as fmt_num;
use crate::views::schedule::kit as sk;
use leptos::prelude::*;
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

const VIEW_KEY: &str = "monarr_vod_view";
const SORT_OPTS: &[(&str, &str)] = &[
    ("year_desc", "Newest releases"),
    ("recent", "Recently synced"),
    ("title_asc", "Title A–Z"),
    ("title_desc", "Title Z–A"),
];
const ERA_OPTS: &[(&str, &str)] = &[
    ("", "Any year"),
    ("2025:2026", "2025–2026"),
    ("2020:2029", "2020s"),
    ("2010:2019", "2010s"),
    ("2000:2009", "2000s"),
    ("1990:1999", "1990s"),
    ("1880:1989", "Classic (<1990)"),
];
const FMT_OPTS: &[(&str, &str)] = &[
    ("", "Any format"),
    ("mkv", "MKV"),
    ("mp4", "MP4"),
    ("ts", "TS"),
];
const LIB_OPTS: &[(&str, &str)] = &[
    ("", "All titles"),
    ("in_library", "In Library"),
    ("not_in_library", "Not in Library"),
];
const SIZE_OPTS: &[(&str, &str)] = &[
    ("24", "24 / page"),
    ("48", "48 / page"),
    ("96", "96 / page"),
];
const AZ_CHARS: &[&str] = &[
    "", "#", "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "O", "P", "Q",
    "R", "S", "T", "U", "V", "W", "X", "Y", "Z",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum QueueState {
    Checking,
    Ready,
    Saving,
    Unavailable,
}

#[derive(Clone, Copy)]
struct VodState {
    app: AppState,
    watch: RwSignal<Option<Value>>,
    kind: RwSignal<String>,
    view_mode: RwSignal<String>,
    sort: RwSignal<String>,
    cat: RwSignal<String>,
    cat_open: RwSignal<bool>,
    cat_q: RwSignal<String>,
    era: RwSignal<String>,
    fmt: RwSignal<String>,
    lib: RwSignal<String>,
    letter: RwSignal<String>,
    search_raw: RwSignal<String>,
    search_q: RwSignal<String>,
    offset: RwSignal<usize>,
    limit: RwSignal<usize>,
    total: RwSignal<usize>,
    cats: RwSignal<Vec<Value>>,
    items: RwSignal<Vec<Value>>,
    dls: RwSignal<Vec<Value>>,
    dl_at: RwSignal<String>,
    dl_tick: RwSignal<u64>,
    loading: RwSignal<bool>,
    catalog_failed: RwSignal<bool>,
    categories_failed: RwSignal<bool>,
    queue: RwSignal<QueueState>,
    queue_gen: RwSignal<u64>,
    filters_open: RwSignal<bool>,
    detail: RwSignal<Option<Value>>,
    queue_open: RwSignal<bool>,
    q_tab: RwSignal<String>,
    vod_gen: RwSignal<u64>,
    ep_gen: RwSignal<u64>,
    ep_data: RwSignal<Option<Value>>,
    ep_loading: RwSignal<bool>,
    ep_err: RwSignal<String>,
    ep_season: RwSignal<i64>,
    ep_q: RwSignal<String>,
}

impl VodState {
    fn has_filters(self) -> bool {
        !self.cat.get().is_empty()
            || !self.era.get().is_empty()
            || !self.fmt.get().is_empty()
            || !self.lib.get().is_empty()
            || !self.letter.get().is_empty()
            || !self.search_q.get().trim().is_empty()
    }

    fn clear_filters(self) {
        self.cat.set(String::new());
        self.era.set(String::new());
        self.fmt.set(String::new());
        self.lib.set(String::new());
        self.letter.set(String::new());
        self.search_raw.set(String::new());
        self.search_q.set(String::new());
        self.offset.set(0);
    }

    fn bump_dl(self) {
        let _ = self.dl_tick.try_update(|n| *n = n.wrapping_add(1));
    }

    fn open_detail(self, item: Value) {
        let is_series = s_field(&item, &["vod_kind"]) == "series";
        let id = s_field(&item, &["id"]).to_string();
        self.ep_q.set(String::new());
        self.ep_err.set(String::new());
        self.ep_data.set(None);
        self.detail.set(Some(item));
        if is_series && !id.is_empty() {
            self.load_episodes(id);
        } else {
            self.ep_loading.set(false);
        }
    }

    fn load_episodes(self, id: String) {
        let gen = self.ep_gen.get_untracked().wrapping_add(1);
        self.ep_gen.set(gen);
        self.ep_loading.set(true);
        self.ep_err.set(String::new());
        let url = crate::api::sbuf!("/api/v1/livetv/vod/", url_encode(&id), "/episodes");
        spawn_req_res(
            "GET",
            url,
            None,
            Box::new(move |res| {
                if self.ep_gen.try_get_untracked() != Some(gen) {
                    return;
                }
                let _ = self.ep_loading.try_set(false);
                match res {
                    Ok(v)
                        if v.get("episodes").and_then(Value::as_object).is_some()
                            && v.get("downloads").and_then(Value::as_array).is_some() =>
                    {
                        let first = first_season_num(&v);
                        let _ = self.ep_season.try_set(first);
                        let _ = self.ep_data.try_set(Some(v));
                    }
                    _ => {
                        let _ = self
                            .ep_err
                            .try_set("Could not load episodes and their download status.".into());
                    }
                }
            }),
        );
    }

    fn queue_notice(self) -> Option<AnyView> {
        let msg = match self.queue.get() {
            QueueState::Ready => return None,
            QueueState::Checking => "Checking server downloads…",
            QueueState::Saving => "Saving to the server…",
            QueueState::Unavailable => {
                return Some(lt::error_banner(
                    "Could not check server downloads. Try again before saving.".into(),
                    Box::new(move || self.bump_dl()),
                ))
            }
        };
        Some(dom::span_s("field-hint", msg))
    }

    // One writer for the title, season and retry buttons. A read that started
    // before this write cannot unlock them, even if it finishes afterwards.
    fn begin_save(self) -> bool {
        if self.queue.try_get_untracked() != Some(QueueState::Ready) || !self.app.current_session()
        {
            return false;
        }
        self.queue_gen.update(|n| *n = n.wrapping_add(1));
        self.queue.set(QueueState::Saving);
        true
    }

    fn finish_save(self) {
        let _ = self.queue.try_set(QueueState::Checking);
        self.bump_dl();
    }

    fn queue_item(self, payload: Value) {
        if !self.begin_save() {
            return;
        }
        spawn_local(async move {
            let result = submit_download(payload).await;
            self.finish_save();
            let (tone, msg) = match result {
                Some(DownloadResult::Saved) => ("ok", "Saved in your server library."),
                Some(DownloadResult::Active) => ("ok", "This title is in Server downloads."),
                None => (
                    "warn",
                    "Could not confirm the save. Check Server downloads before trying again.",
                ),
            };
            self.app.toast_for(Some("vod-save"), tone, msg.into());
        });
    }
}

enum DownloadResult {
    Active,
    Saved,
}

/// A successful request can return an existing job, even a failed one.
/// Only a matching active or completed job confirms that the item was accepted.
async fn submit_download(payload: Value) -> Option<DownloadResult> {
    let mapping = s_field(&payload, &["vod_id"]).to_string();
    let episode = s_field(&payload, &["episode_id"]).to_string();
    let row = crate::api::api_req("POST", "/api/v1/livetv/vod/downloads", Some(payload))
        .await
        .ok()?;
    if mapping.is_empty()
        || s_field(&row, &["mapping_id"]) != mapping
        || s_field(&row, &["id"]).is_empty()
        || (!episode.is_empty() && s_field(&row, &["external_id"]) != episode)
    {
        return None;
    }
    match s_field(&row, &["status"]) {
        "completed" => Some(DownloadResult::Saved),
        s if is_active_dl(s) => Some(DownloadResult::Active),
        _ => None,
    }
}

#[inline(never)]
fn clean_title(raw: &str, year: i64) -> String {
    let t = raw.trim();
    if year > 0 {
        let suffix = crate::api::fmt_wrap(" (", &year, ")");
        if let Some(stripped) = t.strip_suffix(&suffix) {
            let s = stripped.trim();
            if !s.is_empty() {
                return s.to_string();
            }
        }
    }
    t.to_string()
}

#[inline(never)]
fn monogram(title: &str) -> String {
    let mut out = String::new();
    for w in title.split_whitespace() {
        if let Some(c) = w.chars().find(|ch| ch.is_alphanumeric()) {
            for uc in c.to_uppercase() {
                out.push(uc);
            }
            if out.chars().count() >= 2 {
                break;
            }
        }
    }
    if out.is_empty() {
        "TV".into()
    } else {
        out
    }
}

#[inline(never)]
fn meta_line(it: &Value) -> String {
    let mut parts = Vec::with_capacity(3);
    let yr = i_field(it, &["year"]);
    if yr > 0 {
        parts.push(yr.to_string());
    }
    let cat = s_field(it, &["category_name"]);
    if !cat.is_empty() {
        parts.push(cat.to_string());
    }
    if let Some(r) = it
        .get("rating")
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n > 0.0)
    {
        parts.push(crate::api::fmt_pre("★ ", &crate::api::fmt_fixed1(r)));
    } else {
        let ext = s_field(it, &["container_ext"]);
        if !ext.is_empty() {
            parts.push(ext.to_ascii_uppercase());
        }
    }
    parts.join(" · ")
}

fn dl_pct(down: u64, total: u64) -> u64 {
    down.saturating_mul(100)
        .checked_div(total)
        .map_or(0, |v| v.min(100))
}

fn is_active_dl(s: &str) -> bool {
    matches!(s, "queued" | "downloading" | "importing")
}

fn now_hms() -> String {
    let d = js_sys::Date::new_0();
    crate::api::sbuf!(
        crate::api::PadVal(&d.get_hours(), 2),
        ":",
        crate::api::PadVal(&d.get_minutes(), 2),
        ":",
        crate::api::PadVal(&d.get_seconds(), 2)
    )
}

#[inline(never)]
fn static_opts(pairs: &'static [(&'static str, &'static str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(v, l)| ((*v).to_string(), (*l).to_string()))
        .collect()
}

#[inline(never)]
fn facet_select(
    aria: &'static str,
    sig: RwSignal<String>,
    pairs: &'static [(&'static str, &'static str)],
    on_chg: Box<dyn Fn()>,
) -> AnyView {
    lt::select_aria(
        "input-sm",
        aria,
        sig,
        Some(on_chg),
        Box::new(move || static_opts(pairs)),
    )
}

#[inline(never)]
fn vod_poster(cls: &'static str, src: &str, title: &str) -> AnyView {
    let url = if src.starts_with('/') {
        src.to_string()
    } else {
        String::new()
    };
    let fb = if cls == "vod-thumb" {
        dom::empty()
    } else {
        // The caption or drawer already announces the title once.
        dom::el_role(
            "vod-fb sensitive-text",
            "",
            String::new(),
            true,
            vec![dom::strong_t(monogram(title))],
        )
    };
    if url.is_empty() {
        return if cls == "vod-thumb" {
            dom::span_t("vod-thumb", String::new())
        } else {
            fb
        };
    }
    let broken = crate::components::dom::sig_bool(false);
    let img_view = k::dyn_v(Box::new(move || {
        if broken.get() {
            dom::empty()
        } else {
            vod_img(cls, url.clone(), broken)
        }
    }));
    if cls == "vod-thumb" {
        img_view
    } else {
        crate::components::dom::el2("", fb, img_view)
    }
}

#[inline(never)]
fn vod_img(cls: &'static str, src: String, broken: RwSignal<bool>) -> AnyView {
    view! {
        <img class=cls src=src alt="" loading="lazy" decoding="async"
            on:error=move |_| { let _ = broken.try_set(true); } />
    }
    .into_any()
}

#[inline(never)]
fn status_info(st: &str, in_lib: bool, down: u64, total: u64) -> (&'static str, String) {
    match st {
        "downloading" if total > 0 => (
            "accent",
            crate::api::fmt_wrap("Downloading ", &dl_pct(down, total), "%"),
        ),
        "downloading" => ("accent", "Downloading".into()),
        "importing" => ("accent", "Importing".into()),
        "queued" => ("info", "Queued".into()),
        "failed" => ("danger", "Failed".into()),
        "cancelled" => ("warn", "Cancelled".into()),
        "completed" => ("ok", "In Library".into()),
        _ if in_lib => ("ok", "In Library".into()),
        _ => ("", String::new()),
    }
}

fn dl_rank(s: &str) -> u8 {
    match s {
        s if is_active_dl(s) => 3,
        "completed" => 2,
        "failed" | "cancelled" => 1,
        _ => 0,
    }
}

fn dl_time(d: &Value) -> &str {
    // Monarr writes UTC. Strip the zone before comparing fractional seconds.
    s_field(d, &["updated_at", "created_at"])
        .trim_end_matches("+00:00")
        .trim_end_matches('Z')
}

fn prefer_dl(next: &Value, current: &Value) -> bool {
    let id = s_field(next, &["id"]);
    let new_time = dl_time(next);
    let old_time = dl_time(current);
    if !id.is_empty() && id == s_field(current, &["id"]) {
        // The live queue follows the episode snapshot. A retry can reuse the ID.
        return new_time.is_empty() || old_time.is_empty() || new_time >= old_time;
    }
    (dl_rank(s_field(next, &["status"])), new_time)
        > (dl_rank(s_field(current, &["status"])), old_time)
}

fn find_mapping_dl(dls: &[Value], item: &Value) -> Option<Value> {
    let mapping_id = s_field(item, &["id"]);
    if mapping_id.is_empty() {
        return None;
    }
    let mut best: Option<&Value> = None;
    for d in dls {
        if s_field(d, &["mapping_id"]) == mapping_id && best.is_none_or(|cur| prefer_dl(d, cur)) {
            best = Some(d);
        }
    }
    // The title has no job timestamp. Only use it if the capped queue has no match.
    if let Some(d) = best {
        return Some(d.clone());
    }
    let status = s_field(item, &["download_status"]);
    if status.is_empty() {
        return None;
    }
    Some(json!({
        "id": s_field(item, &["download_id"]),
        "mapping_id": mapping_id,
        "status": status,
        "bytes_downloaded": i_field(item, &["download_bytes"]),
        "total_bytes": i_field(item, &["download_total_bytes"]),
        "error_msg": s_field(item, &["download_error"])
    }))
}

fn dl_map_by_ext(dls: &[Value], mapping_id: &str) -> HashMap<String, Value> {
    // Resolve each job first so a stale active row cannot hide a different saved job.
    let mut jobs: HashMap<&str, &Value> = HashMap::new();
    for d in dls {
        if s_field(d, &["mapping_id"]) != mapping_id || s_field(d, &["external_id"]).is_empty() {
            continue;
        }
        let id = s_field(d, &["id", "external_id"]);
        if jobs.get(id).is_none_or(|cur| prefer_dl(d, cur)) {
            jobs.insert(id, d);
        }
    }
    let mut out: HashMap<String, Value> = HashMap::new();
    for d in jobs.into_values() {
        let eid = s_field(d, &["external_id"]);
        if out.get(eid).is_none_or(|cur| prefer_dl(d, cur)) {
            out.insert(eid.to_string(), d.clone());
        }
    }
    out
}

fn first_season_num(data: &Value) -> i64 {
    let mut keys: Vec<(bool, i64)> = data
        .get("episodes")
        .and_then(Value::as_object)
        .map(|obj| {
            obj.iter()
                .filter(|(_, rows)| rows.as_array().is_some_and(|a| !a.is_empty()))
                .filter_map(|(k, _)| k.parse::<i64>().ok())
                .map(|n| (n == 0, n))
                .collect()
        })
        .unwrap_or_default();
    crate::api::sort_slice(&mut keys);
    keys.first().map(|(_, n)| *n).unwrap_or(1)
}

#[inline(never)]
fn drawer_shell(
    cls: &'static str,
    aria: &'static str,
    on_close: Box<dyn Fn()>,
    head: Vec<AnyView>,
    body: Vec<AnyView>,
) -> AnyView {
    let close_bg = StoredValue::new_local(on_close);
    view! {
        <div class="drawer-backdrop" on:click=move |_| close_bg.with_value(|f| f())>
            <aside class=cls role="dialog" aria-modal="true" aria-label=aria
                on:click=move |ev| ev.stop_propagation()>
                <div class="drawer-head">{head}</div>
                <div class="drawer-body">{body}</div>
            </aside>
        </div>
    }
    .into_any()
}

#[inline(never)]
fn cancel_dl_btn(app: AppState, id: String, title: String) -> AnyView {
    k::btn(
        "btn xs warning",
        "Stop download",
        Box::new(move || {
            ask_danger(
                app,
                "Stop this server download?",
                title.clone(),
                "Requests a stop for this title only. Check Server downloads for its final status."
                    .to_string(),
                "Stop download",
                crate::api::sbuf!("/api/v1/livetv/vod/downloads/", url_encode(&id), "/cancel"),
                "POST",
                json!({}),
                "Check Server downloads for the final status.",
            );
        }),
    )
}

#[inline(never)]
fn delete_dl_btn(app: AppState, id: String, title: String, completed: bool) -> AnyView {
    // Only the explicit file action may ask the server to remove a saved copy.
    let (label, heading, explanation) = if completed {
        (
            "Delete file & entry",
            "Delete this file from your server?",
            "Permanently deletes the saved file and removes its entry from Server downloads.",
        )
    } else {
        (
            "Remove entry",
            "Remove this download entry?",
            "Removes the entry from Server downloads. Files on the server are kept.",
        )
    };
    dom::btn("btn xs danger", label, move || {
        app.confirm_delete(
            heading,
            title.clone(),
            explanation.to_string(),
            label,
            crate::api::sbuf!(
                "/api/v1/livetv/vod/downloads/",
                url_encode(&id),
                if completed {
                    "?delete_file=true"
                } else {
                    "?delete_file=false"
                }
            ),
            "Queue entry removed",
        );
    })
}

#[inline(never)]
fn retry_payload(d: &Value) -> Value {
    let mid = s_field(d, &["mapping_id"]);
    let vk = s_field(d, &["vod_kind"]);
    let mut obj = json!({ "vod_id": mid, "title": s_field(d, &["title"]) });
    if vk == "series" || vk == "episode" {
        obj["episode_id"] = json!(s_field(d, &["external_id"]));
        let sn = i_field(d, &["season_num"]);
        let en = i_field(d, &["episode_num"]);
        if sn >= 0 {
            obj["season_num"] = json!(sn);
        }
        if en > 0 {
            obj["episode_num"] = json!(en);
        }
    }
    obj
}

#[inline(never)]
fn progress_el(down: u64, total: u64, tone: &'static str) -> AnyView {
    if total == 0 {
        return dom::empty();
    }
    let pct = dl_pct(down, total);
    let cls = if tone == "danger" {
        "progress-fill danger"
    } else {
        "progress-fill"
    };
    dom::progress_track(cls, pct as f64)
}

#[inline(never)]
fn queue_row(st: VodState, d: &Value) -> AnyView {
    let id = s_field(d, &["id"]).to_string();
    let title = s_field(d, &["title"]).to_string();
    let status = s_field(d, &["status"]).to_string();
    let down = i_field(d, &["bytes_downloaded"]).max(0) as u64;
    let total = i_field(d, &["total_bytes"]).max(0) as u64;
    let err_m = s_field(d, &["error_msg"]).to_string();
    let out_p = s_field(d, &["output_path"]).to_string();
    let sn = i_field(d, &["season_num"]);
    let en = i_field(d, &["episode_num"]);
    let (tone, st_lbl) = status_info(&status, false, down, total);
    let mut meta = vec![sk::status_badge(
        if tone.is_empty() { "info" } else { tone },
        if st_lbl.is_empty() {
            status.clone()
        } else {
            st_lbl
        },
    )];
    if en > 0 {
        meta.push(k::span(
            "badge mono",
            crate::api::sbuf!(
                "S",
                crate::api::PadVal(&sn, 2),
                "E",
                crate::api::PadVal(&en, 2)
            ),
        ));
    }
    meta.push(k::span(
        "badge mono",
        if total > 0 {
            crate::api::sbuf!(fmt_bytes(down), " / ", fmt_bytes(total))
        } else {
            fmt_bytes(down)
        },
    ));
    let may_have_file = !out_p.is_empty();
    let mut body = vec![
        crate::components::dom::el1("flex wrap", lt::strong_sens(title.clone())),
        k::div("flex wrap", meta),
    ];
    if is_active_dl(&status) && total > 0 {
        body.push(progress_el(down, total, ""));
    }
    if !err_m.is_empty() {
        body.push(k::div_text("vod-err sensitive-text", err_m));
    } else if !out_p.is_empty() && status == "completed" {
        body.push(k::div_text("field-hint trunc sensitive-text", out_p));
    }
    let mut btns = Vec::new();
    if matches!(status.as_str(), "queued" | "downloading") {
        btns.push(cancel_dl_btn(st.app, id.clone(), title.clone()));
    } else if matches!(status.as_str(), "failed" | "cancelled") {
        let p = retry_payload(d);
        btns.push(k::btn(
            "btn xs primary",
            "Retry",
            Box::new(move || st.queue_item(p.clone())),
        ));
    }
    if status == "completed"
        || (matches!(status.as_str(), "failed" | "cancelled") && !may_have_file && down == 0)
    {
        btns.push(delete_dl_btn(st.app, id, title, status == "completed"));
    }
    crate::components::dom::el2(
        "subbox stack",
        k::div("stack", body),
        k::div("flex wrap sensitive-text", btns),
    )
}

#[inline(never)]
fn card_view(st: VodState, it: Value) -> AnyView {
    let id = s_field(&it, &["id"]).to_string();
    let yr = i_field(&it, &["year"]);
    let raw_title = s_field(&it, &["title"]);
    let title = clean_title(raw_title, yr);
    let vk = s_field(&it, &["vod_kind"]).to_string();
    let poster = s_field(&it, &["poster_url"]);
    let dls = st.dls.get();
    let dl = find_mapping_dl(&dls, &it);
    let dl_st = dl
        .as_ref()
        .map(|d| s_field(d, &["status"]).to_string())
        .unwrap_or_default();
    let down = dl
        .as_ref()
        .map(|d| i_field(d, &["bytes_downloaded"]).max(0) as u64)
        .unwrap_or(0);
    let tot = dl
        .as_ref()
        .map(|d| i_field(d, &["total_bytes"]).max(0) as u64)
        .unwrap_or(0);
    let in_lib = it
        .get("in_library")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || dl_st == "completed";

    let mut art_kids = vec![vod_poster("vod-img", poster, &title)];
    if dl_st == "failed" {
        art_kids.push(crate::components::dom::span_s("vod-tag fault", "Failed"));
    } else if dl_st == "downloading" {
        let lbl = if tot > 0 {
            crate::api::fmt_suf(&dl_pct(down, tot), "%")
        } else {
            "Saving…".into()
        };
        art_kids.push(k::span("vod-tag", lbl));
        if tot > 0 {
            art_kids.push(vod_art_bar(dl_pct(down, tot)));
        }
    } else if is_active_dl(&dl_st) {
        art_kids.push(crate::components::dom::span_s("vod-tag", "Queued"));
    } else if in_lib {
        art_kids.push(crate::components::dom::span_s("vod-tag lib", "In Library"));
    }

    let it_open = it.clone();
    let it_q = it.clone();
    let meta = meta_line(&it);
    let t_q = title.clone();
    let q_lbl = if vk == "series" { "Episodes" } else { "Watch" };
    let open_btn = dom::btn_kids(
        "vod-card-open sensitive-text",
        String::new(),
        String::new(),
        Box::new(move || st.open_detail(it_open.clone())),
        vec![
            dom::el("vod-art", art_kids),
            crate::components::dom::el2(
                "vod-cap",
                dom::strong_cls("sensitive-text", title),
                dom::span_t("", meta),
            ),
        ],
    );
    let quick_btn = dom::btn_aria_boxed(
        "vod-quick sensitive-text",
        q_lbl.into(),
        crate::api::sbuf!(q_lbl, " ", t_q),
        String::new(),
        false,
        Box::new(move || {
            if vk == "series" {
                st.open_detail(it_q.clone());
            } else {
                st.watch.set(Some(json!({
                    "scope": "vod",
                    "id": id,
                    "title": t_q,
                })));
            }
        }),
    );
    crate::components::dom::el2("vod-card", open_btn, quick_btn)
}

#[inline(never)]
fn vod_art_bar(pct: u64) -> AnyView {
    let w = crate::api::fmt_suf(&pct, "%");
    view! { <div class="vod-art-bar"><i style:width=w></i></div> }.into_any()
}

#[inline(never)]
fn table_view(st: VodState, list: Vec<Value>) -> AnyView {
    let dls = st.dls.get();
    let rows: Vec<AnyView> = list
        .into_iter()
        .map(|it| {
            let id = s_field(&it, &["id"]).to_string();
            let yr = i_field(&it, &["year"]);
            let title = clean_title(s_field(&it, &["title"]), yr);
            let vk = s_field(&it, &["vod_kind"]).to_string();
            let cat = s_field(&it, &["category_name"]).to_string();
            let ext = s_field(&it, &["container_ext"]).to_ascii_uppercase();
            let rating = it
                .get("rating")
                .and_then(Value::as_f64)
                .filter(|n| n.is_finite() && *n > 0.0)
                .map(|r| crate::api::fmt_pre("★ ", &crate::api::fmt_fixed1(r)))
                .unwrap_or_default();
            let dl = find_mapping_dl(&dls, &it);
            let dl_st = dl
                .as_ref()
                .map(|d| s_field(d, &["status"]).to_string())
                .unwrap_or_default();
            let down = dl
                .as_ref()
                .map(|d| i_field(d, &["bytes_downloaded"]).max(0) as u64)
                .unwrap_or(0);
            let tot = dl
                .as_ref()
                .map(|d| i_field(d, &["total_bytes"]).max(0) as u64)
                .unwrap_or(0);
            let in_lib = it
                .get("in_library")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || dl_st == "completed";
            let (tone, st_lbl) = status_info(&dl_st, in_lib, down, tot);
            let status_v = if st_lbl.is_empty() {
                crate::components::dom::span_s("field-hint", "—")
            } else {
                sk::status_badge(tone, st_lbl)
            };
            let thumb = vod_poster("vod-thumb", s_field(&it, &["poster_url"]), &title);
            let it_open = it.clone();
            let it_act = it;
            let t_btn = dom::btn_s("vod-t-btn sensitive-text", title.clone(), move || {
                st.open_detail(it_open.clone())
            });
            let act_lbl = if vk == "series" { "Episodes" } else { "Watch" };
            let act_btn = k::btn(
                "btn xs sensitive-text",
                act_lbl,
                Box::new(move || {
                    if vk == "series" {
                        st.open_detail(it_act.clone());
                    } else {
                        st.watch.set(Some(json!({
                            "scope": "vod",
                            "id": id,
                            "title": title,
                        })));
                    }
                }),
            );
            let fmt_rt = [ext, rating]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            dom::tr_cells(vec![
                dom::td_v("", crate::components::dom::el2("vod-t-cell", thumb, t_btn)),
                dom::td_t("mono", if yr > 0 { yr.to_string() } else { "—".into() }),
                dom::td_t(
                    "sensitive-text",
                    if cat.is_empty() { "—".into() } else { cat },
                ),
                dom::td_t(
                    "mono",
                    if fmt_rt.is_empty() {
                        "—".into()
                    } else {
                        fmt_rt
                    },
                ),
                dom::td_v("", status_v),
                dom::td_v("", act_btn),
            ])
        })
        .collect();
    dom::table_wrap(
        &[
            "Title",
            "Year",
            "Category",
            "Format / Rating",
            "Status",
            "Action",
        ],
        "vod-table",
        rows,
    )
}

#[inline(never)]
fn render_detail_drawer(st: VodState) -> AnyView {
    k::show_if(
        Box::new(move || st.detail.get().is_some()),
        Box::new(move || {
            let Some(item) = st.detail.get() else {
                return dom::empty();
            };
            let id = s_field(&item, &["id"]).to_string();
            let vk = s_field(&item, &["vod_kind"]).to_string();
            let yr = i_field(&item, &["year"]);
            let title = clean_title(s_field(&item, &["title"]), yr);
            let ext = s_field(&item, &["container_ext"]).to_string();
            let cat = s_field(&item, &["category_name"]).to_string();
            let tmdb = i_field(&item, &["tmdb_id"]);
            let poster = s_field(&item, &["poster_url"]).to_string();
            let item_plot = s_field(&item, &["plot"]).to_string();
            let item_genre = s_field(&item, &["genre"]).to_string();
            let item_rating = item.get("rating").and_then(Value::as_f64);
            let is_series = vk == "series";

            let head_title = if st.app.incognito.get() {
                if is_series {
                    "Series details".to_string()
                } else {
                    "Movie details".to_string()
                }
            } else {
                title.clone()
            };
            let head = vec![
                dom::h3_t("sensitive-text", head_title),
                dom::btn_kids(
                    "btn sm ghost",
                    "Close".into(),
                    String::new(),
                    Box::new(move || st.detail.set(None)),
                    vec![sk::icon(IconKind::Close, 15)],
                ),
            ];

            let mut pills = Vec::new();
            if yr > 0 {
                pills.push(k::span("badge mono", yr.to_string()));
            }
            if let Some(r) = item_rating.filter(|n| n.is_finite() && *n > 0.0) {
                pills.push(k::span(
                    "badge mono",
                    crate::api::fmt_pre("★ ", &crate::api::fmt_fixed1(r)),
                ));
            }
            if !cat.is_empty() {
                pills.push(k::span("badge", cat));
            }
            if !ext.is_empty() && !is_series {
                pills.push(k::span("badge mono", ext.to_ascii_uppercase()));
            }
            if tmdb > 0 {
                pills.push(k::span("badge mono", crate::api::fmt_pre("TMDB ", &tmdb)));
            }
            let hero_item = item.clone();
            let in_lib_base = item
                .get("in_library")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let status_pill = k::dyn_v(Box::new(move || {
                let dls = st.dls.get();
                let dl = find_mapping_dl(&dls, &hero_item);
                let ds = dl
                    .as_ref()
                    .map(|d| s_field(d, &["status"]).to_string())
                    .unwrap_or_default();
                let dn = dl
                    .as_ref()
                    .map(|d| i_field(d, &["bytes_downloaded"]).max(0) as u64)
                    .unwrap_or(0);
                let tt = dl
                    .as_ref()
                    .map(|d| i_field(d, &["total_bytes"]).max(0) as u64)
                    .unwrap_or(0);
                let (tone, lbl) = status_info(&ds, in_lib_base, dn, tt);
                if lbl.is_empty() {
                    dom::empty()
                } else {
                    sk::status_badge(tone, lbl)
                }
            }));
            pills.push(status_pill);

            let mut hero_meta = vec![k::div("flex wrap", pills)];
            if !item_genre.is_empty() {
                hero_meta.push(k::div_text("field-hint", item_genre));
            }
            if !item_plot.is_empty() {
                hero_meta.push(dom::p_t("vod-plot sensitive-text", item_plot));
            }
            let hero = crate::components::dom::el2(
                "vod-hero",
                crate::components::dom::el1(
                    "vod-art vod-hero-poster",
                    vod_poster("vod-img", &poster, &title),
                ),
                dom::el("vod-hero-meta sensitive-text", hero_meta),
            );

            let mut body = vec![hero];
            if !is_series {
                let id_w = id.clone();
                let t_w = title.clone();
                let id_dl = id.clone();
                let id_sv = id.clone();
                let ext_lbl = if ext.is_empty() {
                    "Download to Browser".to_string()
                } else {
                    crate::api::fmt_wrap("Download to Browser (.", &ext.to_ascii_lowercase(), ")")
                };
                let server_box = k::dyn_v(Box::new(move || {
                    if let Some(notice) = st.queue_notice() {
                        return notice;
                    }
                    let dls = st.dls.get();
                    let dl = find_mapping_dl(&dls, &item);
                    let ds = dl
                        .as_ref()
                        .map(|d| s_field(d, &["status"]).to_string())
                        .unwrap_or_default();
                    let dn = dl
                        .as_ref()
                        .map(|d| i_field(d, &["bytes_downloaded"]).max(0) as u64)
                        .unwrap_or(0);
                    let tt = dl
                        .as_ref()
                        .map(|d| i_field(d, &["total_bytes"]).max(0) as u64)
                        .unwrap_or(0);
                    if is_active_dl(&ds) {
                        let dl_id = dl
                            .as_ref()
                            .map(|d| s_field(d, &["id"]).to_string())
                            .unwrap_or_default();
                        crate::components::dom::el3(
                            "subbox stack",
                            crate::components::dom::el2(
                                "row",
                                sk::status_badge("accent", status_info(&ds, false, dn, tt).1),
                                if ds == "importing" || dl_id.is_empty() {
                                    dom::empty()
                                } else {
                                    cancel_dl_btn(st.app, dl_id, title.clone())
                                },
                            ),
                            progress_el(dn, tt, ""),
                            k::div_text(
                                "field-hint mono",
                                if tt > 0 {
                                    crate::api::sbuf!(fmt_bytes(dn), " / ", fmt_bytes(tt))
                                } else {
                                    fmt_bytes(dn)
                                },
                            ),
                        )
                    } else if ds == "failed" {
                        let err_m = dl
                            .as_ref()
                            .map(|d| s_field(d, &["error_msg"]).to_string())
                            .unwrap_or_default();
                        let id_r = id_sv.clone();
                        crate::components::dom::el2(
                            "banner danger stack",
                            k::span("vod-err sensitive-text", err_m),
                            k::btn(
                                "btn sm primary",
                                "Retry Download",
                                Box::new(move || st.queue_item(json!({ "vod_id": id_r }))),
                            ),
                        )
                    } else if ds == "completed" || in_lib_base {
                        crate::components::dom::el1(
                            "banner ok",
                            crate::components::dom::span_s("", "Already in your server library."),
                        )
                    } else {
                        let id_q = id_sv.clone();
                        dom::el2(
                            "stack",
                            dom::btn("btn", "Save to Server Library", move || {
                                st.queue_item(json!({ "vod_id": id_q }));
                            }),
                            dom::div_s(
                                "field-hint",
                                "Saves a copy to your server’s media folder. Follow its progress in Server downloads.",
                            ),
                        )
                    }
                }));
                body.push(crate::components::dom::el2(
                    "flex wrap",
                    k::btn(
                        "btn primary",
                        "Watch Now",
                        Box::new(move || {
                            st.watch.set(Some(json!({
                                "scope": "vod",
                                "id": id_w,
                                "title": t_w,
                            })));
                        }),
                    ),
                    dom::btn_s("btn ghost", ext_lbl, move || {
                        trigger_vod_download(st.app, id_dl.clone(), String::new())
                    }),
                ));
                body.push(server_box);
            } else {
                body.push(render_series_body(st, id));
            }
            drawer_shell(
                "drawer-panel wide vod-drawer",
                "Title details",
                Box::new(move || st.detail.set(None)),
                head,
                body,
            )
        }),
    )
}

#[inline(never)]
fn render_series_body(st: VodState, vid: String) -> AnyView {
    let filter = k::show_if(
        Box::new(move || {
            st.ep_data.with(|data| {
                data.as_ref()
                    .and_then(|v| v.get("episodes"))
                    .and_then(Value::as_object)
                    .is_some_and(|seasons| !seasons.is_empty())
            })
        }),
        Box::new(move || {
            lt::input_ac(lt::Inp {
                ty: "search",
                cls: "input-sm",
                ph: "Filter episodes…",
                ac: "",
                min: "",
                max: "",
                step: "",
                sig: st.ep_q,
                on_extra: None,
            })
        }),
    );
    let results = k::dyn_v(Box::new(move || {
        if st.ep_loading.get() {
            return crate::components::dom::el4(
                "stack",
                crate::components::dom::div_s("field-hint", "Loading seasons and episodes…"),
                crate::components::dom::el0("skeleton"),
                crate::components::dom::el0("skeleton"),
                crate::components::dom::el0("skeleton"),
            );
        }
        let err_s = st.ep_err.get();
        if !err_s.is_empty() {
            let vid_r = vid.clone();
            return crate::components::dom::el2(
                "banner danger row",
                k::span("f-1", err_s),
                k::btn(
                    "btn xs",
                    "Retry",
                    Box::new(move || st.load_episodes(vid_r.clone())),
                ),
            );
        }
        let Some(data) = st.ep_data.get() else {
            return dom::empty();
        };
        let mut groups = BTreeMap::<(bool, i64), Vec<Value>>::new();
        let mut seen = std::collections::HashSet::new();
        if let Some(obj) = data.get("episodes").and_then(Value::as_object) {
            for (key, rows) in obj {
                for ep in rows.as_array().map(Vec::as_slice).unwrap_or(&[]) {
                    let id = s_field(ep, &["id"]);
                    if id.is_empty() || !seen.insert(id) {
                        continue;
                    }
                    let num = key
                        .parse::<i64>()
                        .unwrap_or_else(|_| i_field(ep, &["season"]));
                    groups.entry((num == 0, num)).or_default().push(ep.clone());
                }
            }
        }
        if groups.is_empty() {
            return crate::components::dom::div_s(
                "field-hint",
                "No episodes returned by provider.",
            );
        }
        let mut all_dls = arr_field(&data, &["downloads"]).to_vec();
        all_dls.extend(st.dls.get());
        let dl_map = dl_map_by_ext(&all_dls, &vid);
        let active_s = st.ep_season.get();
        let season_tabs: Vec<AnyView> = groups
            .iter()
            .map(|((_, sn), eps)| {
                let s_num = *sn;
                let lbl = crate::api::sbuf!(seasons::label(s_num), " (", eps.len(), ")");
                let cls = if active_s == s_num {
                    "chip active"
                } else {
                    "chip"
                };
                dom::btn_s(cls, lbl, move || st.ep_season.set(s_num))
            })
            .collect();

        let eps_for_season = groups
            .iter()
            .find(|((_, sn), _)| *sn == active_s)
            .or_else(|| groups.iter().next())
            .map(|((_, sn), list)| (*sn, list.clone()))
            .unwrap_or((active_s, Vec::new()));
        let s_num = eps_for_season.0;
        let q = st.ep_q.get().trim().to_ascii_lowercase();
        let missing: Vec<Value> = eps_for_season
            .1
            .iter()
            .filter(|ep| {
                let eid = s_field(ep, &["id"]);
                !dl_map.get(eid).is_some_and(|d| {
                    matches!(
                        s_field(d, &["status"]),
                        "queued" | "downloading" | "importing" | "completed"
                    )
                })
            })
            .cloned()
            .collect();
        let miss_n = missing.len();
        let vid_b = vid.clone();
        let queue_notice = st.queue_notice();
        let ready = queue_notice.is_none();
        let batch_btn = if let Some(notice) = queue_notice {
            notice
        } else if !q.is_empty() {
            dom::btn("btn sm", "Clear episode search", move || {
                st.ep_q.set(String::new())
            })
        } else if miss_n == 0 {
            dom::span_s(
                "field-hint",
                "All episodes in this season are saved or in Server downloads.",
            )
        } else {
            dom::btn_s(
                "btn sm primary",
                crate::api::fmt_wrap("Save Season to Library (", &miss_n, ")"),
                move || {
                    if !st.begin_save() {
                        return;
                    }
                    let to_q = missing.clone();
                    let v_id = vid_b.clone();
                    spawn_local(async move {
                        let mut ok_n = 0usize;
                        let mut fail_n = 0usize;
                        for ep in to_q {
                            if !st.app.current_session() {
                                return;
                            }
                            let eid = s_field(&ep, &["id"]).to_string();
                            let ep_n = i_field(&ep, &["episode_num"]);
                            let et = s_field(&ep, &["title"]).to_string();
                            let body = json!({
                                "vod_id": v_id,
                                "episode_id": eid,
                                "season_num": s_num,
                                "episode_num": ep_n,
                                "title": et,
                            });
                            if submit_download(body).await.is_some() {
                                ok_n += 1;
                            } else {
                                fail_n += 1;
                            }
                        }
                        st.finish_save();
                        let (tone, msg) = if fail_n > 0 {
                            (
                                "warn",
                                crate::api::sbuf!(
                                    "Confirmed ",
                                    ok_n,
                                    " of ",
                                    miss_n,
                                    " episodes. Check Server downloads before retrying."
                                ),
                            )
                        } else {
                            (
                                "ok",
                                "All missing episodes are saved or in Server downloads."
                                    .to_string(),
                            )
                        };
                        st.app.toast_for(Some("vod-save"), tone, msg);
                    });
                },
            )
        };

        let ep_rows: Vec<AnyView> = eps_for_season
            .1
            .into_iter()
            .filter(|ep| q.is_empty() || s_field(ep, &["title"]).to_ascii_lowercase().contains(&q))
            .map(|ep| {
                let eid = s_field(&ep, &["id"]).to_string();
                let ep_n = i_field(&ep, &["episode_num"]);
                let et = s_field(&ep, &["title"]).to_string();
                let ep_code = crate::api::fmt_pre("E", &crate::api::PadVal(&ep_n, 2));
                let dl = dl_map.get(&eid);
                let ds = dl.map(|d| s_field(d, &["status"])).unwrap_or("");
                let (tone, st_lbl) = status_info(ds, false, 0, 0);
                let mut left = vec![
                    k::span("badge mono", ep_code.clone()),
                    lt::strong_sens(et.clone()),
                ];
                if !st_lbl.is_empty() {
                    left.push(sk::status_badge(tone, st_lbl));
                }
                let vid_w = vid.clone();
                let eid_w = eid.clone();
                let tw = crate::api::sbuf!("S", crate::api::PadVal(&s_num, 2), ep_code, " · ", et);
                let vid_dl = vid.clone();
                let eid_dl = eid.clone();
                let mut btns = vec![k::btn(
                    "btn xs",
                    "Watch",
                    Box::new(move || {
                        st.watch.set(Some(json!({
                            "scope": "vod",
                            "id": vid_w,
                            "episode_id": eid_w,
                            "title": tw,
                        })));
                    }),
                )];
                if ready && is_active_dl(ds) {
                    if let Some(d) =
                        dl.filter(|d| ds != "importing" && !s_field(d, &["id"]).is_empty())
                    {
                        btns.push(cancel_dl_btn(
                            st.app,
                            s_field(d, &["id"]).to_string(),
                            et.clone(),
                        ));
                    }
                } else if ready && ds != "completed" {
                    let vid_q = vid.clone();
                    let eid_q = eid;
                    let lbl = if ds == "failed" {
                        "Retry"
                    } else {
                        "Save to Library"
                    };
                    btns.push(k::btn(
                        "btn xs primary",
                        lbl,
                        Box::new(move || {
                            st.queue_item(json!({
                                "vod_id": vid_q,
                                "episode_id": eid_q,
                                "season_num": s_num,
                                "episode_num": ep_n,
                                "title": et,
                            }))
                        }),
                    ));
                }
                btns.push(k::btn(
                    "btn xs ghost",
                    "Download to Browser",
                    Box::new(move || trigger_vod_download(st.app, vid_dl.clone(), eid_dl.clone())),
                ));
                crate::components::dom::el2(
                    "vod-ep-row",
                    k::div("flex wrap", left),
                    k::div("flex wrap", btns),
                )
            })
            .collect();

        let episodes = if ep_rows.is_empty() {
            dom::div_s(
                "field-hint",
                "No episodes match this search in the selected season.",
            )
        } else {
            k::div("subbox", ep_rows)
        };
        dom::el3(
            "stack",
            k::div("chip-bar", season_tabs),
            batch_btn,
            episodes,
        )
    }));
    dom::el2("stack", filter, results)
}

#[inline(never)]
fn render_queue_drawer(st: VodState) -> AnyView {
    k::show_if(
        Box::new(move || st.queue_open.get()),
        Box::new(move || {
            let head = vec![
                crate::components::dom::el2(
                    "",
                    crate::components::dom::h3_s("", "Server downloads"),
                    k::dyn_v(Box::new(move || {
                        let dls = st.dls.get();
                        let active = dls.iter().any(|d| is_active_dl(s_field(d, &["status"])));
                        let ts = st.dl_at.get();
                        let txt = if st.queue.get() == QueueState::Unavailable {
                            "Queue unavailable".into()
                        } else if ts.is_empty() {
                            "Checking downloads…".into()
                        } else if active {
                            "Checking every 2.5 seconds".into()
                        } else {
                            crate::api::fmt_pre("Updated ", &ts)
                        };
                        k::div_text("card-sub", txt)
                    })),
                ),
                crate::components::dom::el2(
                    "flex",
                    sk::btn_icon(
                        "btn sm",
                        IconKind::Refresh,
                        14,
                        "Refresh queue",
                        move || st.bump_dl(),
                    ),
                    dom::btn_kids(
                        "btn sm ghost",
                        "Close".into(),
                        String::new(),
                        Box::new(move || st.queue_open.set(false)),
                        vec![sk::icon(IconKind::Close, 15)],
                    ),
                ),
            ];
            let body = vec![k::dyn_v(Box::new(move || {
                if let Some(notice) = st.queue_notice() {
                    return notice;
                }
                let dls = st.dls.get();
                let n_act = dls
                    .iter()
                    .filter(|d| is_active_dl(s_field(d, &["status"])))
                    .count();
                let n_fail = dls
                    .iter()
                    .filter(|d| s_field(d, &["status"]) == "failed")
                    .count();
                let n_ok = dls
                    .iter()
                    .filter(|d| s_field(d, &["status"]) == "completed")
                    .count();
                let n_all = dls.len();
                let cur = st.q_tab.get();
                let mk_tab = |key: &'static str, lbl: String| {
                    let cls = if cur == key { "chip active" } else { "chip" };
                    dom::btn_s(cls, lbl, move || st.q_tab.set(key.into()))
                };
                let tabs = crate::components::dom::el4(
                    "chip-bar",
                    mk_tab("active", crate::api::fmt_wrap("Active (", &n_act, ")")),
                    mk_tab("failed", crate::api::fmt_wrap("Failed (", &n_fail, ")")),
                    mk_tab("completed", crate::api::fmt_wrap("Completed (", &n_ok, ")")),
                    mk_tab("all", crate::api::fmt_wrap("All (", &n_all, ")")),
                );
                let filtered: Vec<AnyView> = dls
                    .iter()
                    .filter(|d| match cur.as_str() {
                        "active" => is_active_dl(s_field(d, &["status"])),
                        "failed" => s_field(d, &["status"]) == "failed",
                        "completed" => s_field(d, &["status"]) == "completed",
                        _ => true,
                    })
                    .map(|d| queue_row(st, d))
                    .collect();
                let content = if filtered.is_empty() {
                    crate::components::dom::div_s("field-hint", "No downloads in this view.")
                } else {
                    k::div("stack", filtered)
                };
                crate::components::dom::el2("stack", tabs, content)
            }))];
            drawer_shell(
                "drawer-panel vod-drawer",
                "Server downloads",
                Box::new(move || st.queue_open.set(false)),
                head,
                body,
            )
        }),
    )
}

#[inline(never)]
pub(super) fn live_tv_vod(app: AppState, watch: RwSignal<Option<Value>>) -> AnyView {
    let saved_mode = get_stored(VIEW_KEY)
        .filter(|v| v == "table" || v == "posters")
        .unwrap_or_else(|| "posters".into());
    let st = VodState {
        app,
        watch,
        kind: dom::sig_str("movie"),
        view_mode: RwSignal::new(saved_mode),
        sort: dom::sig_str("year_desc"),
        cat: dom::sig_str(""),
        cat_open: dom::sig_bool(false),
        cat_q: dom::sig_str(""),
        era: dom::sig_str(""),
        fmt: dom::sig_str(""),
        lib: dom::sig_str(""),
        letter: dom::sig_str(""),
        search_raw: dom::sig_str(""),
        search_q: dom::sig_str(""),
        offset: crate::components::dom::sig_usize(0),
        limit: RwSignal::new(48usize),
        total: crate::components::dom::sig_usize(0),
        cats: dom::sig_vals(),
        items: dom::sig_vals(),
        dls: dom::sig_vals(),
        dl_at: dom::sig_str(""),
        dl_tick: crate::components::dom::sig_u64(0),
        loading: dom::sig_bool(true),
        catalog_failed: dom::sig_bool(false),
        categories_failed: dom::sig_bool(false),
        queue: RwSignal::new(QueueState::Checking),
        queue_gen: dom::sig_u64(0),
        filters_open: dom::sig_bool(false),
        detail: RwSignal::new(None),
        queue_open: dom::sig_bool(false),
        q_tab: dom::sig_str("active"),
        vod_gen: crate::components::dom::sig_u64(0),
        ep_gen: crate::components::dom::sig_u64(0),
        ep_data: RwSignal::new(None),
        ep_loading: dom::sig_bool(false),
        ep_err: dom::sig_str(""),
        ep_season: RwSignal::new(1i64),
        ep_q: dom::sig_str(""),
    };

    // Debounced search (220ms) with handle cleanup.
    let deb_handle: StoredValue<Option<TimeoutHandle>> = StoredValue::new(None);
    k::effect(Box::new(move || {
        let raw = st.search_raw.get();
        if let Some(prev) = deb_handle.get_value() {
            prev.clear();
        }
        if raw.is_empty() && st.search_q.get_untracked().is_empty() {
            return;
        }
        if let Ok(h) = set_timeout_with_handle(
            move || {
                if st.search_q.try_get_untracked().as_deref() != Some(raw.as_str()) {
                    let _ = st.search_q.try_set(raw);
                    let _ = st.offset.try_set(0);
                }
            },
            Duration::from_millis(220),
        ) {
            deb_handle.set_value(Some(h));
        }
    }));
    on_cleanup(move || {
        if let Some(h) = deb_handle.get_value() {
            h.clear();
        }
    });

    // Global Escape closes topmost drawer/popover; `/` focuses VOD search.
    let last_esc = RwSignal::new(app.escape_tick.get_untracked());
    k::effect(Box::new(move || {
        let cur = app.escape_tick.get();
        if cur != last_esc.get_untracked() {
            last_esc.set(cur);
            if st.detail.get_untracked().is_some() {
                st.detail.set(None);
            } else if st.queue_open.get_untracked() {
                st.queue_open.set(false);
            } else if st.cat_open.get_untracked() {
                st.cat_open.set(false);
            }
        }
    }));
    let on_key =
        Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new(move |ev: web_sys::KeyboardEvent| {
            if ev.key() != "/"
                || ev.meta_key()
                || ev.ctrl_key()
                || ev.alt_key()
                || st.detail.get_untracked().is_some()
                || st.queue_open.get_untracked()
                || st.app.incognito.get_untracked()
            {
                return;
            }
            if let Some(el) = document()
                .active_element()
                .and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok())
            {
                let tag = el.tag_name();
                if matches!(tag.as_str(), "INPUT" | "TEXTAREA" | "SELECT")
                    || el.is_content_editable()
                {
                    return;
                }
            }
            if let Some(inp) = document().get_element_by_id("vod-search-input") {
                if let Ok(h) = inp.dyn_into::<web_sys::HtmlElement>() {
                    ev.prevent_default();
                    let _ = h.focus();
                }
            }
        });
    let key_stored = StoredValue::new_local(on_key);
    let _ = key_stored.with_value(|c| {
        window().add_event_listener_with_callback("keydown", c.as_ref().unchecked_ref())
    });
    on_cleanup(move || {
        let _ = key_stored.with_value(|c| {
            window().remove_event_listener_with_callback("keydown", c.as_ref().unchecked_ref())
        });
        key_stored.dispose();
    });

    // A reply from the previous category or privacy setting must not
    // replace the current list. Background refreshes keep the same choices.
    let cat_gen = dom::sig_u64(0);
    let cat_url = StoredValue::new(String::new());
    k::effect(Box::new(move || {
        let _t = app.refresh_tick.get();
        let k_str = st.kind.get();
        let inc = if app.incognito.get() { "false" } else { "true" };
        let url = crate::api::sbuf!(
            "/api/v1/livetv/vod/categories?vod_kind=",
            url_encode(&k_str),
            "&include_adult=",
            inc
        );
        if cat_url.with_value(|previous| *previous != url) {
            cat_url.set_value(url.clone());
            st.cats.set(Vec::new());
            st.categories_failed.set(false);
        }
        let gen = cat_gen.get_untracked().wrapping_add(1);
        cat_gen.set(gen);
        lt::fetch_rows_gen(
            cat_gen,
            gen,
            url,
            &["items"],
            Box::new(move |_, rows| {
                let _ = st.cats.try_set(rows);
                let _ = st.categories_failed.try_set(false);
            }),
            Box::new(move |_, _| {
                let _ = st.categories_failed.try_set(true);
            }),
        );
    }));

    // Fetch downloads on refresh, WS Live TV event, local mutations, and 2.5s poll while active.
    let queue_gen = st.queue_gen;
    k::effect(Box::new(move || {
        let _t = app.refresh_tick.get();
        let _e = app.livetv_event_tick.get();
        let _d = st.dl_tick.get();
        if st.queue.get_untracked() == QueueState::Saving {
            return;
        }
        let gen = queue_gen.get_untracked().wrapping_add(1);
        queue_gen.set(gen);
        lt::fetch_rows_gen(
            queue_gen,
            gen,
            "/api/v1/livetv/vod/downloads".into(),
            &["items"],
            Box::new(move |_, rows| {
                if rows.iter().any(|d| {
                    s_field(d, &["id"]).is_empty()
                        || s_field(d, &["mapping_id"]).is_empty()
                        || s_field(d, &["status"]).is_empty()
                }) {
                    let _ = st.queue.try_set(QueueState::Unavailable);
                    return;
                }
                // Do not tear down the focused control on an unchanged poll.
                if st.dls.try_with_untracked(|current| *current != rows) == Some(true) {
                    let _ = st.dls.try_set(rows);
                }
                let _ = st.dl_at.try_set(now_hms());
                if st.queue.try_get_untracked() != Some(QueueState::Ready) {
                    let _ = st.queue.try_set(QueueState::Ready);
                }
            }),
            Box::new(move |_, _| {
                let _ = st.queue.try_set(QueueState::Unavailable);
            }),
        );
    }));
    if let Ok(iv) = set_interval_with_handle(
        move || {
            let active = st.dls.try_with_untracked(|list| {
                list.iter().any(|d| is_active_dl(s_field(d, &["status"])))
            }) == Some(true);
            if active && document_is_visible() {
                st.bump_dl();
            }
        },
        Duration::from_millis(2500),
    ) {
        on_cleanup(move || iv.clear());
    }

    // Retain results during a refresh, never across different searches.
    let catalog_url = StoredValue::new(String::new());
    let has_catalog = dom::sig_bool(false);
    k::effect(Box::new(move || {
        let _t = app.refresh_tick.get();
        let k_str = st.kind.get();
        let c_str = st.cat.get();
        let q_str = st.search_q.get();
        let sort_s = st.sort.get();
        let era_s = st.era.get();
        let fmt_s = st.fmt.get();
        let lib_s = st.lib.get();
        let ltr_s = st.letter.get();
        let off = st.offset.get();
        let lim = st.limit.get();
        let inc = if app.incognito.get() { "false" } else { "true" };
        let gen = st.vod_gen.get_untracked().wrapping_add(1);
        st.vod_gen.set(gen);
        st.loading.set(true);
        let mut url = crate::api::sbuf!(
            "/api/v1/livetv/vod/mappings?vod_kind=",
            url_encode(&k_str),
            "&sort=",
            url_encode(&sort_s),
            "&limit=",
            lim,
            "&offset=",
            off,
            "&include_adult=",
            inc
        );
        if !c_str.is_empty() {
            url.push_str(&crate::api::fmt_pre("&category_name=", &url_encode(&c_str)));
        }
        if !q_str.trim().is_empty() {
            url.push_str(&crate::api::fmt_pre("&search=", &url_encode(q_str.trim())));
        }
        if let Some((ymin, ymax)) = era_s.split_once(':') {
            url.push_str(&crate::api::sbuf!("&year_min=", ymin, "&year_max=", ymax));
        }
        if !fmt_s.is_empty() && k_str == "movie" {
            url.push_str(&crate::api::fmt_pre("&container_ext=", &url_encode(&fmt_s)));
        }
        if !lib_s.is_empty() {
            url.push_str(&crate::api::fmt_pre(
                "&library_status=",
                &url_encode(&lib_s),
            ));
        }
        if !ltr_s.is_empty() && (sort_s == "title_asc" || sort_s == "title_desc") {
            url.push_str(&crate::api::fmt_pre("&starts_with=", &url_encode(&ltr_s)));
        }
        if catalog_url.with_value(|previous| *previous != url) {
            catalog_url.set_value(url.clone());
            st.items.set(Vec::new());
            st.total.set(0);
            st.catalog_failed.set(false);
        }
        lt::fetch_rows_gen(
            st.vod_gen,
            gen,
            url,
            &["items"],
            Box::new(move |v, rows| {
                let total = (i_field(&v, &["total"]).max(0) as usize).max(rows.len());
                let _ = st.total.try_set(total);
                if total > 0 || !st.has_filters() && off == 0 {
                    let _ = has_catalog.try_set(total > 0);
                }
                let _ = st.items.try_set(rows);
                let _ = st.catalog_failed.try_set(false);
                let _ = st.loading.try_set(false);
            }),
            Box::new(move |_, _| {
                let _ = st.catalog_failed.try_set(true);
                let _ = st.loading.try_set(false);
            }),
        );
    }));

    // Header band.
    let empty_kind = Memo::new(move |_| {
        (!has_catalog.get() || (!st.loading.get() && !st.catalog_failed.get()))
            && st.items.with(Vec::is_empty)
            && st.offset.get() == 0
            && !st.has_filters()
            && st.search_raw.with(String::is_empty)
    });
    let head = crate::components::dom::el2(
        "vod-head",
        crate::components::dom::el2(
            "vod-head-copy",
            k::dyn_v(Box::new(move || {
                let tot = st.total.get();
                let noun = if st.kind.get() == "series" {
                    "series"
                } else {
                    "movies"
                };
                let label = if tot == 0 && (st.loading.get() || st.catalog_failed.get()) {
                    "On Demand".into()
                } else if st.has_filters() {
                    if tot == 1 {
                        "1 result".into()
                    } else {
                        crate::api::fmt_suf(&fmt_num(tot as u64), " results")
                    }
                } else if tot == 1 && noun == "movies" {
                    "1 movie".into()
                } else {
                    crate::api::sbuf!(fmt_num(tot as u64), " ", noun)
                };
                dom::h2_cls("vod-title", vec![dom::text_s(label)])
            })),
            dom::p_t(
                "vod-sub",
                "Choose a title to watch, download to this device or save to your server.".into(),
            ),
        ),
        crate::components::dom::el2(
            "vod-head-act",
            k::dyn_v(Box::new(move || {
                let dls = st.dls.get();
                let act = dls
                    .iter()
                    .filter(|d| is_active_dl(s_field(d, &["status"])))
                    .count();
                let fail = dls
                    .iter()
                    .filter(|d| s_field(d, &["status"]) == "failed")
                    .count();
                let (cls, lbl) = if st.queue.get() == QueueState::Unavailable {
                    ("btn sm vod-q-btn", "Check downloads".into())
                } else if fail > 0 {
                    (
                        "btn sm vod-q-btn has-fault",
                        crate::api::fmt_wrap("Server downloads · ", &fail, " failed"),
                    )
                } else if act > 0 {
                    (
                        "btn sm vod-q-btn has-act",
                        crate::api::fmt_wrap("Server downloads · ", &act, " active"),
                    )
                } else {
                    ("btn sm vod-q-btn", "Server downloads".into())
                };
                dom::btn_s(cls, lbl, move || {
                    st.q_tab.set(
                        if fail > 0 {
                            "failed"
                        } else if act > 0 {
                            "active"
                        } else {
                            "all"
                        }
                        .into(),
                    );
                    st.queue_open.set(true);
                })
            })),
            dom::hide_when(
                Box::new(move || empty_kind.get()),
                crate::components::dom::el2(
                    "segmented",
                    lt::seg_tab(
                        Box::new(move || st.view_mode.get() == "posters"),
                        "Posters",
                        Box::new(move || {
                            st.view_mode.set("posters".into());
                            set_stored(VIEW_KEY, "posters", true);
                        }),
                    ),
                    lt::seg_tab(
                        Box::new(move || st.view_mode.get() == "table"),
                        "Table",
                        Box::new(move || {
                            st.view_mode.set("table".into());
                            set_stored(VIEW_KEY, "table", true);
                        }),
                    ),
                ),
            ),
        ),
    );

    // The header opens downloads and reports failures. Show live progress only once.
    let strip = k::dyn_v(Box::new(move || {
        if st.queue.get() == QueueState::Unavailable {
            return dom::empty();
        }
        let dls = st.dls.get();
        let active = dls.iter().find(|d| is_active_dl(s_field(d, &["status"])));
        let Some(d) = active else { return dom::empty() };
        let t = s_field(d, &["title"]).to_string();
        let dn = i_field(d, &["bytes_downloaded"]).max(0) as u64;
        let tt = i_field(d, &["total_bytes"]).max(0) as u64;
        let pct_s = if tt > 0 {
            crate::api::sbuf!(dl_pct(dn, tt), "% · ", fmt_bytes(dn), " / ", fmt_bytes(tt))
        } else {
            crate::api::fmt_suf(&fmt_bytes(dn), " downloaded")
        };
        dom::el2(
            "vod-strip",
            dom::el2("row", lt::strong_sens(t), k::span("badge mono", pct_s)),
            progress_el(dn, tt, ""),
        )
    }));

    // Controls: primary row + collapsible facets + A-Z strip + active chips.
    let search_box = view! {
        <div class="vod-search-wrap">
            {sk::icon(IconKind::Search, 15)}
            <input id="vod-search-input" type="search" class="input-sm"
                aria-label="Search on-demand titles"
                placeholder=move || {
                    let noun = if st.kind.get() == "series" { "series" } else { "movies" };
                    let tot = st.total.get();
                    if tot > 0 {
                        crate::api::sbuf!("Search ", fmt_num(tot as u64), " ", noun, "… (/)")
                    } else {
                        crate::api::fmt_wrap("Search ", noun, "… (/)")
                    }
                }
                prop:value=move || st.search_raw.get()
                on:input=move |ev| st.search_raw.set(event_target_value(&ev))
                on:keydown=move |ev: web_sys::KeyboardEvent| {
                    if ev.key() == "Enter" {
                        let v = st.search_raw.get_untracked();
                        st.search_q.set(v);
                        st.offset.set(0);
                    }
                } />
            {move || (!st.search_raw.get().is_empty()).then(|| view! {
                <button type="button" class="vod-search-clr" aria-label="Clear search"
                    on:click=move |_| {
                        st.search_raw.set(String::new());
                        st.search_q.set(String::new());
                        st.offset.set(0);
                    }>"×"</button>
            })}
        </div>
    }
    .into_any();

    let cat_picker = dom::btn_expanded_kids(
        "btn sm",
        Box::new(move || st.cat_open.get()),
        Box::new(move || {
            st.cat_q.set(String::new());
            st.cat_open.update(|o| *o = !*o);
        }),
        vec![dom::span_dyn(
            "",
            Box::new(move || {
                if st.categories_failed.get() || st.cats.with(Vec::is_empty) {
                    "Categories".into()
                } else {
                    crate::api::fmt_wrap("Categories (", &st.cats.with(Vec::len), ")")
                }
            }),
        )],
    );
    // In the page flow so that a category search cannot extend beyond the right edge.
    let cat_list = k::show_if(
        Box::new(move || st.cat_open.get()),
        Box::new(move || {
            let q_inp = lt::input_ac(lt::Inp {
                ty: "search",
                cls: "input-sm",
                ph: "Filter categories…",
                ac: "",
                min: "",
                max: "",
                step: "",
                sig: st.cat_q,
                on_extra: None,
            });
            let list_v = k::dyn_v(Box::new(move || {
                let q = st.cat_q.get().trim().to_ascii_lowercase();
                let mut btns = vec![k::btn(
                    if st.cat.get().is_empty() {
                        "picker-option active"
                    } else {
                        "picker-option"
                    },
                    "All Categories",
                    Box::new(move || {
                        st.cat.set(String::new());
                        st.offset.set(0);
                        st.cat_open.set(false);
                    }),
                )];
                for c in st.cats.get() {
                    let nm = s_field(&c, &["category_name"]).to_string();
                    if nm.is_empty() || (!q.is_empty() && !nm.to_ascii_lowercase().contains(&q)) {
                        continue;
                    }
                    let cnt = i_field(&c, &["item_count"]).max(0) as u64;
                    let cls = if st.cat.get() == nm {
                        "picker-option active"
                    } else {
                        "picker-option"
                    };
                    let nm_c = nm.clone();
                    btns.push(dom::btn_s(
                        cls,
                        crate::api::sbuf!(nm, " · ", fmt_num(cnt)),
                        move || {
                            st.cat.set(nm_c.clone());
                            st.offset.set(0);
                            st.cat_open.set(false);
                        },
                    ));
                }
                if btns.len() == 1 && !q.is_empty() {
                    btns.push(dom::div_s(
                        "field-hint",
                        "No matching categories. Try a different name.",
                    ));
                }
                dom::el("vod-cat-list", btns)
            }));
            dom::el2("vod-cat-pop", q_inp, list_v)
        }),
    );

    let bar = dom::el(
        "vod-bar",
        vec![
            crate::components::dom::el2(
                "segmented",
                lt::seg_tab(
                    Box::new(move || st.kind.get() == "movie"),
                    "Movies",
                    Box::new(move || {
                        st.kind.set("movie".into());
                        st.cat.set(String::new());
                        st.cat_open.set(false);
                        st.fmt.set(String::new());
                        st.letter.set(String::new());
                        st.offset.set(0);
                    }),
                ),
                lt::seg_tab(
                    Box::new(move || st.kind.get() == "series"),
                    "Series",
                    Box::new(move || {
                        st.kind.set("series".into());
                        st.cat.set(String::new());
                        st.cat_open.set(false);
                        st.fmt.set(String::new());
                        st.letter.set(String::new());
                        st.offset.set(0);
                    }),
                ),
            ),
            search_box,
            facet_select(
                "Sort catalog",
                st.sort,
                SORT_OPTS,
                Box::new(move || {
                    if !matches!(st.sort.get_untracked().as_str(), "title_asc" | "title_desc") {
                        st.letter.set(String::new());
                    }
                    st.offset.set(0);
                }),
            ),
            cat_picker,
            dom::btn_expanded_kids(
                "btn sm phone-filters",
                Box::new(move || st.filters_open.get()),
                Box::new(move || st.filters_open.update(|v| *v = !*v)),
                vec![dom::text("Filters")],
            ),
            k::show_if(
                Box::new(move || st.loading.get()),
                Box::new(|| crate::components::dom::span_s("field-hint", "Searching…")),
            ),
        ],
    );

    let facets = crate::components::dom::el3(
        "vod-facets",
        facet_select(
            "Release era",
            st.era,
            ERA_OPTS,
            Box::new(move || st.offset.set(0)),
        ),
        k::show_if(
            Box::new(move || st.kind.get() == "movie"),
            Box::new(move || {
                facet_select(
                    "Container format",
                    st.fmt,
                    FMT_OPTS,
                    Box::new(move || st.offset.set(0)),
                )
            }),
        ),
        facet_select(
            "Library status",
            st.lib,
            LIB_OPTS,
            Box::new(move || st.offset.set(0)),
        ),
    );

    let az_strip = k::show_if(
        Box::new(move || matches!(st.sort.get().as_str(), "title_asc" | "title_desc")),
        Box::new(move || {
            let cur = st.letter.get();
            let btns: Vec<AnyView> = AZ_CHARS
                .iter()
                .map(|ch| {
                    let lbl = if ch.is_empty() { "All" } else { *ch };
                    let active = cur == *ch;
                    let val = (*ch).to_string();
                    dom::btn_pressed_dyn(
                        if active { "chip active" } else { "chip" },
                        "",
                        Box::new(move || active),
                        lbl.into(),
                        Box::new(move || {
                            st.letter.set(val.clone());
                            st.offset.set(0);
                        }),
                    )
                })
                .collect();
            dom::el("vod-az", btns)
        }),
    );

    let active_chips = k::dyn_v(Box::new(move || {
        let mut pills: Vec<AnyView> = Vec::new();
        let c = st.cat.get();
        if !c.is_empty() {
            pills.push(dom::btn_s(
                "chip active sensitive-text",
                crate::api::fmt_wrap("Category: ", &c, " ×"),
                move || {
                    st.cat.set(String::new());
                    st.offset.set(0);
                },
            ));
        }
        let e = st.era.get();
        if !e.is_empty() {
            let lbl = ERA_OPTS
                .iter()
                .find(|(k, _)| *k == e)
                .map(|(_, l)| *l)
                .unwrap_or(&e);
            pills.push(dom::btn_s(
                "chip active",
                crate::api::fmt_wrap("Era: ", lbl, " ×"),
                move || {
                    st.era.set(String::new());
                    st.offset.set(0);
                },
            ));
        }
        let f = st.fmt.get();
        if !f.is_empty() {
            pills.push(dom::btn_s(
                "chip active",
                crate::api::fmt_wrap("Format: ", &f.to_ascii_uppercase(), " ×"),
                move || {
                    st.fmt.set(String::new());
                    st.offset.set(0);
                },
            ));
        }
        let l = st.lib.get();
        if !l.is_empty() {
            let lbl = if l == "in_library" {
                "In Library"
            } else {
                "Not in Library"
            };
            pills.push(dom::btn_s(
                "chip active",
                crate::api::fmt_suf(lbl, " ×"),
                move || {
                    st.lib.set(String::new());
                    st.offset.set(0);
                },
            ));
        }
        let lt_s = st.letter.get();
        if !lt_s.is_empty() {
            pills.push(dom::btn_s(
                "chip active",
                crate::api::fmt_wrap("Letter: ", &lt_s, " ×"),
                move || {
                    st.letter.set(String::new());
                    st.offset.set(0);
                },
            ));
        }
        let q = st.search_q.get();
        if !q.trim().is_empty() {
            pills.push(dom::btn_s(
                "chip active sensitive-text",
                crate::api::fmt_wrap("Search: ", &q, " ×"),
                move || {
                    st.search_raw.set(String::new());
                    st.search_q.set(String::new());
                    st.offset.set(0);
                },
            ));
        }
        if pills.is_empty() {
            return dom::empty();
        }
        pills.push(k::btn(
            "btn xs ghost",
            "Clear all",
            Box::new(move || st.clear_filters()),
        ));
        dom::el("chip-bar", pills)
    }));

    let controls = dom::el_cls_dyn(
        Box::new(move || {
            if st.filters_open.get() {
                "vod-controls"
            } else {
                "vod-controls vod-tidy"
            }
        }),
        vec![bar, cat_list, facets, az_strip, active_chips],
    );

    let err_banner = k::dyn_v(Box::new(move || {
        let message = if st.catalog_failed.get() {
            if st.items.with(Vec::is_empty) {
                "Could not load on-demand titles."
            } else {
                "Could not refresh on-demand titles. Showing the last results."
            }
        } else if st.queue.get() == QueueState::Unavailable {
            "Could not check downloads. Refresh before starting another download."
        } else if st.categories_failed.get() && !empty_kind.get() {
            "Could not load categories. You can still search by title."
        } else {
            return dom::empty();
        };
        lt::error_banner(message.into(), Box::new(move || app.trigger_refresh()))
    }));

    let catalog = k::dyn_v(Box::new(move || {
        let list = st.items.get();
        if st.loading.get() && list.is_empty() {
            if empty_kind.get() {
                return lt::loading_box("Checking on-demand titles…");
            }
            let skels: Vec<AnyView> = (0..12)
                .map(|_| crate::components::dom::el0("skeleton vod-skel"))
                .collect();
            return dom::el("vod-grid", skels);
        }
        if list.is_empty() {
            if st.catalog_failed.get() {
                return dom::empty();
            }
            if st.has_filters() {
                return crate::components::dom::el3(
                    "empty-state",
                    crate::components::dom::strong_s("No titles match these filters"),
                    crate::components::dom::div_s(
                        "field-hint",
                        "Try a different search or clear the filters.",
                    ),
                    k::btn(
                        "btn sm primary",
                        "Clear all filters",
                        Box::new(move || st.clear_filters()),
                    ),
                );
            }
            if st.offset.get() > 0 {
                return lt::empty_box(
                    "No more titles on this page",
                    "Return to the start of the catalog.",
                    Some(dom::btn("btn sm", "First page", move || st.offset.set(0))),
                );
            }
            let series = st.kind.get() == "series";
            return dom::empty_state_actions(
                if series { "No on-demand series yet" } else { "No on-demand movies yet" },
                "Connect a provider and turn on Sync Movies & Series under Sources & Clients. Your provider must offer on-demand titles.",
                vec![
                    dom::btn("btn primary", "Open Sources & Clients", move || {
                        app.navigate(Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Endpoints)))
                    }),
                    dom::btn("btn", if series { "Browse movies" } else { "Browse series" }, move || {
                        st.kind.set(if series { "movie" } else { "series" }.into());
                        st.offset.set(0);
                    }),
                ],
            );
        }
        if st.view_mode.get() == "table" {
            table_view(st, list)
        } else {
            let cards: Vec<AnyView> = list.into_iter().map(|it| card_view(st, it)).collect();
            dom::el("vod-grid", cards)
        }
    }));

    // Pagination footer with page size and direct jump.
    let size_sig = dom::sig_str("48");
    let pager = crate::components::dom::el2(
        "vod-pager",
        k::dyn_v(Box::new(move || {
            let tot = st.total.get();
            let off = st.offset.get();
            let lim = st.limit.get();
            let lbl = if tot == 0 {
                "0 items".into()
            } else {
                crate::api::sbuf!(
                    "Showing ",
                    fmt_num((off + 1) as u64),
                    "–",
                    fmt_num(off.saturating_add(lim).min(tot) as u64),
                    " of ",
                    fmt_num(tot as u64)
                )
            };
            dom::el_role(
                "badge mono",
                "status",
                String::new(),
                false,
                vec![dom::text_s(lbl)],
            )
        })),
        crate::components::dom::el4(
            "flex wrap",
            facet_select(
                "Items per page",
                size_sig,
                SIZE_OPTS,
                Box::new(move || {
                    if let Ok(n) = size_sig.get_untracked().parse::<usize>() {
                        st.limit.set(n);
                        st.offset.set(0);
                    }
                }),
            ),
            lt::btn_d(
                "btn sm",
                "Prev".into(),
                Box::new(move || st.offset.get() == 0),
                Box::new(move || {
                    let lim = st.limit.get_untracked();
                    st.offset.update(|o| *o = o.saturating_sub(lim));
                }),
            ),
            view! {
                <label class="vod-pg-jump">
                    <span>"Page"</span>
                    <input type="number" class="input-sm mono" min="1"
                        aria-label="Jump to page"
                        prop:value=move || {
                            let lim = st.limit.get().max(1);
                            ((st.offset.get() / lim) + 1).to_string()
                        }
                        on:change=move |ev| {
                            if let Ok(p) = event_target_value(&ev).parse::<usize>() {
                                let lim = st.limit.get_untracked().max(1);
                                let pages = st.total.get_untracked().div_ceil(lim).max(1);
                                let target = p.clamp(1, pages);
                                st.offset.set((target - 1) * lim);
                            }
                        } />
                    <span>{move || {
                        let lim = st.limit.get().max(1);
                        let pages = st.total.get().div_ceil(lim).max(1);
                        crate::api::fmt_pre("of ", &fmt_num(pages as u64))
                    }}</span>
                </label>
            }
            .into_any(),
            lt::btn_d(
                "btn sm",
                "Next".into(),
                Box::new(move || st.offset.get() + st.limit.get() >= st.total.get()),
                Box::new(move || {
                    let lim = st.limit.get_untracked();
                    let nxt = st.offset.get_untracked() + lim;
                    if nxt < st.total.get_untracked() {
                        st.offset.set(nxt);
                    }
                }),
            ),
        ),
    );

    dom::el(
        "vod-page",
        vec![
            dom::hide_when(
                Box::new(move || empty_kind.get() && st.dls.with(Vec::is_empty)),
                head,
            ),
            strip,
            dom::hide_when(Box::new(move || empty_kind.get()), controls),
            err_banner,
            catalog,
            dom::hide_when(
                Box::new(move || st.offset.get() == 0 && st.total.get() <= st.limit.get()),
                pager,
            ),
            render_detail_drawer(st),
            render_queue_drawer(st),
        ],
    )
}
