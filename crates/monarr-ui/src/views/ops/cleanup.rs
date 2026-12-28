//! Find, group, sort and delete off-target and same-resolution duplicate files.
//! The server reviews one exact list, then works through it without this page.
use super::storage::size;
use crate::api::{
    arr_field, b_field, document_is_visible, fmt_bytes, s_field, spawn_req_res, ApiError,
};
use crate::components::dom::*;
use crate::json_lite::{json, Value};
use crate::state::{AppState, FetchSeq, LibraryTab, PipelineTab, Route};
use leptos::prelude::*;
use std::collections::{BTreeMap, BTreeSet};

const ENDPOINT: &str = "/api/v1/library/cleanup";
const PAGE_SIZE: usize = 50;
const SHOW_PAGE_SIZE: usize = 25;

#[derive(Clone, Copy)]
struct Cleanup {
    app: AppState,
    report: RwSignal<Value>,
    job: RwSignal<Value>,
    /// A stop can overtake a slow poll. Only the newest request may update progress.
    job_request: RwSignal<(u64, &'static str)>,
    status_stale: RwSignal<bool>,
    error: RwSignal<String>,
    show: RwSignal<String>,
    pair_filter: RwSignal<String>,
    match_filter: RwSignal<String>,
    reason_filter: RwSignal<String>,
    search: RwSignal<String>,
    sort: RwSignal<String>,
    group_view: RwSignal<String>,
    offset: RwSignal<usize>,
    open_shows: RwSignal<BTreeSet<String>>,
    closed_single: RwSignal<BTreeSet<String>>,
    show_pages: RwSignal<BTreeMap<String, usize>>,
    handed_off: RwSignal<bool>,
    selected: RwSignal<BTreeSet<String>>,
    /// Persistent disclosure state across 2-second status polls.
    problems_open: RwSignal<bool>,
    problems_user_toggled: RwSignal<bool>,
    expanded_reasons: RwSignal<BTreeSet<String>>,
    /// The reviewed plan, or null while the server prepares one.
    plan: RwSignal<Value>,
    note: RwSignal<String>,
    confirmed: RwSignal<bool>,
    busy: RwSignal<bool>,
    dialog: NodeRef<leptos::html::Dialog>,
    heading: NodeRef<leptos::html::H3>,
    seq: FetchSeq,
    reviews: FetchSeq,
}

type ProblemGroupRow = (String, usize, Vec<String>, usize);

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReasonNav {
    Downloads,
    StorageRules,
}

fn files(count: usize) -> String {
    crate::api::sbuf!(count, if count == 1 { " file" } else { " files" })
}

fn videos(count: usize) -> String {
    crate::api::sbuf!(count, if count == 1 { " video" } else { " videos" })
}

fn subtitles(count: usize) -> String {
    crate::api::sbuf!(
        count,
        if count == 1 {
            " subtitle file"
        } else {
            " subtitle files"
        }
    )
}

fn fmt_duration(secs: u64) -> String {
    if secs < 60 {
        crate::api::sbuf!(secs, "s")
    } else if secs < 3600 {
        let m = secs / 60;
        let s = secs % 60;
        crate::api::sbuf!(m, "m ", s, "s")
    } else {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        crate::api::sbuf!(h, "h ", m, "m")
    }
}

fn number(row: &Value, key: &str) -> usize {
    row[key].as_u64().unwrap_or_default() as usize
}

/// Never substitute paths from an earlier scan for a missing review.
fn complete_review(plan: &Value) -> bool {
    if !plan["torrents"].is_array() || !plan["skipped"].is_array() {
        return false;
    }
    if plan["fleet_blocker"].is_object() || plan["files"].as_u64() == Some(0) {
        return true;
    }
    let rows = arr_field(plan, &["reviewed_files"]);
    if rows.is_empty()
        || rows.len() != number(plan, "files")
        || s_field(plan, &["review_digest"]).is_empty()
    {
        return false;
    }
    let mut subtitles = 0;
    let mut ids = BTreeSet::new();
    let mut removals = BTreeSet::new();
    for row in rows {
        let Some(paths) = row["subtitles"].as_array() else {
            return false;
        };
        if s_field(row, &["id"]).is_empty()
            || s_field(row, &["path"]).is_empty()
            || s_field(row, &["keep_path"]).is_empty()
            || !ids.insert(s_field(row, &["id"]))
            || !removals.insert(s_field(row, &["path"]))
            || paths.iter().any(|v| {
                v.as_str()
                    .is_none_or(|p| p.is_empty() || !removals.insert(p))
            })
        {
            return false;
        }
        subtitles += paths.len();
    }
    plan["subtitles"].as_u64() == Some(subtitles as u64)
        && rows
            .iter()
            .all(|r| !removals.contains(s_field(r, &["keep_path"])))
        && arr_field(plan, &["torrents"])
            .iter()
            .all(|r| r["staying"].is_array() && !s_field(&r["seed"], &["name"]).is_empty())
}

fn is_same_res(row: &Value) -> bool {
    s_field(row, &["match_kind"]) == "same_resolution"
}

fn pair_key(row: &Value) -> String {
    let orig = s_field(row, &["resolution"]);
    let keep = s_field(&row["keep"], &["resolution"]);
    if is_same_res(row) {
        crate::api::sbuf!(orig, "+", keep)
    } else {
        crate::api::sbuf!(orig, "→", keep)
    }
}

fn pair_label(key: &str) -> String {
    if let Some((a, b)) = key.split_once('→') {
        crate::api::sbuf!(a, " → ", b)
    } else if let Some((a, b)) = key.split_once('+') {
        crate::api::sbuf!(a, " + ", b)
    } else {
        key.to_string()
    }
}

fn pair_counts(rows: &[Value]) -> Vec<(String, usize, usize)> {
    let mut map = BTreeMap::<String, (usize, usize)>::new();
    for r in rows {
        let entry = map.entry(pair_key(r)).or_default();
        entry.0 += 1;
        if b_field(r, &["ready"]) {
            entry.1 += 1;
        }
    }
    let mut out: Vec<_> = map
        .into_iter()
        .map(|(key, (total, ready))| (key, total, ready))
        .collect();
    crate::api::sort_slice_by(&mut out, |a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out
}

fn name(row: &Value) -> String {
    ["title", "episode"]
        .iter()
        .map(|k| s_field(row, &[k]))
        .filter(|v| !v.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

fn total_bytes(rows: &[&Value]) -> u64 {
    rows.iter().fold(0u64, |sum, r| {
        sum.saturating_add(r["bytes"].as_u64().unwrap_or_default())
    })
}

fn total(rows: &[&Value]) -> String {
    fmt_bytes(total_bytes(rows))
}

fn active(job: &Value) -> bool {
    ["running", "waiting", "stopping"].contains(&s_field(job, &["state"]))
}

fn reason_guidance(reason: &str) -> (&'static str, Option<(&'static str, ReasonNav)>) {
    let low = reason.to_lowercase();
    if low.contains("interrupted") {
        (
            "Check the original and the copy in Duplicate cleanup. Monarr will not retry deletion.",
            None,
        )
    } else if low.contains("missing file")
        || low.contains("no file list")
        || low.contains("symlink")
        || low.contains("torrent")
        || low.contains("download client")
        || low.contains("still in use")
        || low.contains("cross-seed")
    {
        (
            "Check the torrent status, missing files, or client path mapping in Activity → Transfers.",
            Some(("Open Transfers", ReasonNav::Downloads)),
        )
    } else if low.contains("seeder")
        || low.contains("seed")
        || low.contains("ratio")
        || low.contains("bonus")
        || low.contains("hours")
        || low.contains("goals")
        || low.contains("guardian")
    {
        (
            "Seeding protection rules are holding this file until goals and seeder minimums are met.",
            Some(("Storage & seeding rules", ReasonNav::StorageRules)),
        )
    } else if low.contains("subtitle") && low.contains("checksum") {
        (
            "Keep both videos. Back up the subtitle and check it before removing anything by hand.",
            None,
        )
    } else if low.contains("checksum") || low.contains("not verified") {
        (
            "Wait for verification to finish, then refresh the list.",
            None,
        )
    } else if low.contains("queued") {
        (
            "Post-processing work is still running for this show. Refresh after it finishes.",
            None,
        )
    } else if low.contains("unmonitored") || low.contains("multiple versions") {
        (
            "This show or episode is excluded from automated cleanup by its monitoring or version settings.",
            None,
        )
    } else if low.contains("audio language") || low.contains("subtitle") {
        (
            "Check that the smaller copy has the audio and subtitles you need. Monarr keeps both videos until it can verify a match.",
            None,
        )
    } else {
        (
            "Monarr kept this file because one of its safety checks did not pass.",
            None,
        )
    }
}

fn problem_groups_list(job: &Value) -> Vec<ProblemGroupRow> {
    let server = arr_field(job, &["problem_groups"]);
    if !server.is_empty() {
        let mut out = Vec::with_capacity(server.len());
        for g in server {
            let mut file_names = Vec::new();
            for v in arr_field(g, &["files"]) {
                if let Some(s) = v.as_str() {
                    file_names.push(s.to_owned());
                }
            }
            out.push((
                s_field(g, &["reason"]).to_string(),
                number(g, "count"),
                file_names,
                number(g, "truncated"),
            ));
        }
        return out;
    }
    let mut out: Vec<ProblemGroupRow> = Vec::new();
    for p in arr_field(job, &["problems"]) {
        let reason = s_field(p, &["reason"]);
        let idx = match out.iter().position(|g| g.0 == reason) {
            Some(i) => i,
            None => {
                out.push((reason.to_string(), 0, Vec::new(), 0));
                out.len() - 1
            }
        };
        let n = number(p, "files").max(1);
        out[idx].1 += n;
        let f = s_field(p, &["name"]);
        if !f.is_empty() {
            if out[idx].2.len() < 50 {
                out[idx].2.push(f.to_string());
            } else {
                out[idx].3 += n;
            }
        }
    }
    for i in 1..out.len() {
        let mut j = i;
        while j > 0
            && (out[j].1 > out[j - 1].1 || (out[j].1 == out[j - 1].1 && out[j].0 < out[j - 1].0))
        {
            out.swap(j, j - 1);
            j -= 1;
        }
    }
    out
}

fn fill_seg(fill_cls: &'static str, pct: f64) -> AnyView {
    let w = crate::api::cat2(&crate::api::fmt_fixed1(pct.clamp(0.0, 100.0)), "%");
    view! { <div class=fill_cls style:width=w></div> }.into_any()
}

fn show_pick_aria_label(incognito: bool, title: &str, ready_count: usize) -> String {
    let what = crate::api::sbuf!(
        ready_count,
        if ready_count == 1 {
            " ready file"
        } else {
            " ready files"
        }
    );
    if incognito {
        crate::api::fmt_wrap("Select ", &what, " in this show")
    } else {
        crate::api::sbuf!("Select ", what, " in ", title)
    }
}

fn episode_pick_aria_label(incognito: bool, title: &str) -> String {
    if incognito {
        "Select duplicate file for deletion".to_string()
    } else {
        crate::api::fmt_wrap("Select ", title, " for deletion")
    }
}

fn listed<'a>(
    rows: &'a [Value],
    show: &str,
    pair: &str,
    match_kind: &str,
    reason: &str,
    search: &str,
    sort: &str,
) -> Vec<&'a Value> {
    let mut out = Vec::new();
    for r in rows {
        let show_ok = match show {
            "ready" => b_field(r, &["ready"]),
            "held" => !b_field(r, &["ready"]),
            _ => true,
        };
        if !show_ok {
            continue;
        }
        if !pair.is_empty() && pair_key(r) != pair {
            continue;
        }
        let match_ok = match_kind.is_empty()
            || (match_kind == "same_resolution" && is_same_res(r))
            || (match_kind == "target" && !is_same_res(r));
        if !match_ok {
            continue;
        }
        if !reason.is_empty() && s_field(r, &["reason"]) != reason {
            continue;
        }
        if !search.is_empty()
            && !name(r).to_lowercase().contains(search)
            && !s_field(r, &["path"]).to_lowercase().contains(search)
        {
            continue;
        }
        out.push(r);
    }
    let mut rows = out;
    let title = |r: &Value| (name(r).to_lowercase(), s_field(r, &["id"]).to_string());
    let largest = |key: &str, r: &Value| std::cmp::Reverse(r[key].as_u64().unwrap_or_default());
    match sort {
        "title" => crate::api::sort_slice_by_key(&mut rows, |r| title(r)),
        "age" => crate::api::sort_slice_by_key(&mut rows, |r| (largest("age_days", r), title(r))),
        _ => crate::api::sort_slice_by_key(&mut rows, |r| (largest("bytes", r), title(r))),
    }
    rows
}

struct ShowGroup<'a> {
    key: String,
    title: String,
    rows: Vec<&'a Value>,
    ready_ids: Vec<String>,
    ready_bytes: u64,
    total_bytes: u64,
    held_count: usize,
    max_age: u64,
    pairs: Vec<(String, usize)>,
}

fn grouped_shows<'a>(rows: &[&'a Value], sort: &str) -> Vec<ShowGroup<'a>> {
    let mut map = BTreeMap::<String, (String, Vec<&'a Value>)>::new();
    for &row in rows {
        let item_id = s_field(row, &["item_id"]);
        let title = s_field(row, &["title"]);
        let title = if title.is_empty() { "Unknown" } else { title };
        let key = if item_id.is_empty() {
            title.to_string()
        } else {
            item_id.to_string()
        };
        map.entry(key)
            .or_insert_with(|| (title.to_string(), Vec::new()))
            .1
            .push(row);
    }
    let mut groups: Vec<_> = map
        .into_iter()
        .map(|(key, (title, group_rows))| {
            let mut ready_ids = Vec::new();
            let mut ready_bytes = 0u64;
            let mut total_bytes = 0u64;
            let mut held_count = 0usize;
            let mut max_age = 0u64;
            let mut pair_map = BTreeMap::<String, usize>::new();
            for &r in &group_rows {
                let bytes = r["bytes"].as_u64().unwrap_or_default();
                total_bytes = total_bytes.saturating_add(bytes);
                max_age = max_age.max(r["age_days"].as_u64().unwrap_or_default());
                *pair_map.entry(pair_key(r)).or_default() += 1;
                if b_field(r, &["ready"]) {
                    ready_ids.push(s_field(r, &["id"]).to_string());
                    ready_bytes = ready_bytes.saturating_add(bytes);
                } else {
                    held_count += 1;
                }
            }
            let mut pairs: Vec<_> = pair_map.into_iter().collect();
            crate::api::sort_slice_by(&mut pairs, |a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            ShowGroup {
                key,
                title,
                rows: group_rows,
                ready_ids,
                ready_bytes,
                total_bytes,
                held_count,
                max_age,
                pairs,
            }
        })
        .collect();
    match sort {
        "title" => {
            crate::api::sort_slice_by_key(&mut groups, |g| (g.title.to_lowercase(), g.key.clone()))
        }
        "count" => crate::api::sort_slice_by_key(&mut groups, |g| {
            (
                std::cmp::Reverse(g.rows.len()),
                std::cmp::Reverse(g.total_bytes),
                g.title.to_lowercase(),
            )
        }),
        "age" => crate::api::sort_slice_by_key(&mut groups, |g| {
            (
                std::cmp::Reverse(g.max_age),
                std::cmp::Reverse(g.total_bytes),
                g.title.to_lowercase(),
            )
        }),
        _ => crate::api::sort_slice_by_key(&mut groups, |g| {
            (
                std::cmp::Reverse(g.ready_bytes),
                std::cmp::Reverse(g.total_bytes),
                g.title.to_lowercase(),
            )
        }),
    }
    groups
}

/// Most common reason first.
fn reasons(rows: &[&Value]) -> Vec<(String, usize)> {
    let mut counts = BTreeMap::<&str, usize>::new();
    for row in rows {
        *counts.entry(s_field(row, &["reason"])).or_default() += 1;
    }
    let mut counts: Vec<_> = counts
        .into_iter()
        .filter(|(reason, _)| !reason.is_empty())
        .map(|(reason, n)| (reason.to_string(), n))
        .collect();
    crate::api::sort_slice_by_key(&mut counts, |(_, n)| std::cmp::Reverse(*n));
    counts
}

fn reason_list(rows: &[&Value]) -> AnyView {
    el(
        "cleanup-reasons",
        reasons(rows)
            .into_iter()
            .map(|(reason, n)| {
                crate::components::dom::el2(
                    "",
                    strong_t(videos(n)),
                    span_t("sensitive-text", reason),
                )
            })
            .collect(),
    )
}

fn removed_size(job: &Value) -> String {
    job["logical_removed_bytes"]
        .as_u64()
        .or_else(|| job["freed_bytes"].as_u64())
        .map(fmt_bytes)
        .unwrap_or_else(|| "—".into())
}

fn free_space_note(report: &Value) -> String {
    let observed = report["available_bytes"]
        .as_u64()
        .map(|v| format!("{} free at the last scan.", fmt_bytes(v)))
        .unwrap_or_else(|| "Free space unavailable for this library.".into());
    format!("{observed} Removed file sizes can exceed the space recovered because links or snapshots can still hold the data.")
}

// Keep the guidance usable in privacy mode. Provider errors, file names and
// raw recovery receipts are never part of a tip or toast.
fn recovery_action(row: &Value) -> &'static str {
    if b_field(row, &["unreadable"]) {
        return "Duplicate removal is paused. Ask an administrator to check the damaged cleanup record against a database backup.";
    }
    if b_field(row, &["legacy"]) {
        return "An older record lacks folder information. Compare the files with your backup manually.";
    }
    match s_field(row, &["check"]) {
        "playback" => "Playback may still be active. Wait for viewing to finish and check the Plex connection if you use it.",
        "permission" => "Monarr could not confirm write access. Check Guardian and the library’s read-only settings.",
        "catalog" => "The library record could not be verified. Compare both copies with the latest library scan.",
        "replacement" => "Monarr could not verify the replacement. Check that the kept copy is readable and matches your backup.",
        "original" => "Monarr could not verify the original. Check for a different file with the same name.",
        "paths" => "Check that the original drive is connected and the files and subtitles have not moved or changed.",
        "download" => "Check the download folder and transfer history before trying again.",
        "receipt" => "The cleanup record is incomplete. Compare the files with your backup manually.",
        "commit" => "Monarr could not save a verified result. Refresh the library and check again.",
        _ => "Connect the original folders and check again when playback has stopped.",
    }
}

fn playback_delay(job: &Value, private: bool) -> String {
    let (readers, streams, plex) = (
        number(job, "monarr_readers"),
        number(job, "monarr_streams"),
        number(job, "plex_sessions"),
    );
    let mut reasons = Vec::new();
    if readers > 0 {
        reasons.push(format!("Monarr · {readers} active file reads"));
    }
    if streams > 0 {
        reasons.push(format!("Monarr · {streams} streaming sessions"));
    }
    if plex > 0 {
        let mut label = format!("Plex · {plex} active");
        if !private {
            let users = arr_field(job, &["plex_viewers"])
                .iter()
                .take(3)
                .filter_map(|s| {
                    let name = s_field(s, &["user"]).trim();
                    if name.is_empty() {
                        return None;
                    }
                    Some(if b_field(s, &["paused"]) {
                        format!("{name} (paused)")
                    } else {
                        name.to_string()
                    })
                })
                .collect::<Vec<_>>();
            if !users.is_empty() {
                label.push_str(&format!(" · {}", users.join(", ")));
            }
        }
        reasons.push(label);
    }
    if b_field(job, &["plex_unavailable"]) {
        reasons.push("Plex hasn’t confirmed that playback is idle. Check its connection".into());
    }
    if reasons.is_empty() {
        return "Checking for active streams. Cleanup resumes automatically when playback is clear.".into();
    }
    format!(
        "{}. Cleanup resumes when all players are idle.",
        reasons.join(". ")
    )
}

fn job_line(job: &Value) -> String {
    let (deleted, count) = (number(job, "deleted"), number(job, "files"));
    let done = crate::api::sbuf!(deleted, " of ", videos(count), " deleted");
    if number(job, "uncertain") > 0 {
        return crate::api::fmt_pre("Interrupted · ", &done);
    }
    match s_field(job, &["state"]) {
        "waiting" if b_field(job, &["plex_unavailable"]) => {
            crate::api::fmt_pre("Waiting for Plex · ", &done)
        }
        "waiting" => crate::api::fmt_pre("Paused for playback · ", &done),
        "stopping" => crate::api::fmt_pre("Stopping · ", &done),
        "blocked" => crate::api::fmt_pre("Blocked by torrent client · ", &done),
        "stopped" => crate::api::fmt_pre("Stopped · ", &done),
        "done" => crate::api::fmt_pre("Finished · ", &done),
        _ => crate::api::fmt_pre("Deleting · ", &done),
    }
}

fn nav_btn(app: AppState, label: &'static str, target: ReasonNav) -> AnyView {
    btn("btn sm", label, move || match target {
        ReasonNav::Downloads => app.navigate(Route::Pipeline(PipelineTab::Transfers)),
        ReasonNav::StorageRules => app.navigate(Route::Library(LibraryTab::Storage)),
    })
}

fn blocker_banner(
    app: AppState,
    blocker: &Value,
    cls: &'static str,
    on_recheck: impl Fn() + 'static,
    recheck_label: &'static str,
) -> AnyView {
    let msg = s_field(blocker, &["message"]).to_string();
    let tname = s_field(blocker, &["torrent_name"]);
    let inst = s_field(blocker, &["instance_id"]);
    let state = s_field(blocker, &["state"]);
    let meta = [tname, inst, state]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    el_role(
        cls,
        "alert",
        String::new(),
        false,
        vec![
            strong_t("Check this torrent in Activity → Transfers before trying again.".into()),
            div_t("sensitive-text", msg),
            if meta.is_empty() {
                empty()
            } else {
                div_t("field-hint sensitive-text", meta)
            },
            crate::components::dom::el2(
                "flex wrap",
                nav_btn(app, "Open Transfers", ReasonNav::Downloads),
                btn("btn sm", recheck_label, on_recheck),
            ),
        ],
    )
}

pub(in crate::views) fn workspace(app: AppState) -> AnyView {
    crate::components::dom::el2(
        "page-wrap library-storage library-duplicates",
        crate::components::dom::el2(
            "workspace-heading",
            h2_cls("workspace-title", vec![text("Duplicates & cleanup")]),
            crate::components::dom::el2(
                "flex wrap",
                btn("btn", "Refresh", move || app.trigger_refresh()),
                btn("btn", "Storage & seeding rules", move || {
                    app.navigate(Route::Library(LibraryTab::Storage))
                }),
            ),
        ),
        panel(app),
    )
}

pub(super) fn panel(app: AppState) -> AnyView {
    let seed_search = app.duplicates_search.get_untracked().trim().to_string();
    let has_handoff = !seed_search.is_empty();
    if has_handoff {
        app.duplicates_search.set(String::new());
    }
    let this = Cleanup {
        app,
        report: sig_null(),
        job: sig_null(),
        job_request: RwSignal::new((0, "")),
        status_stale: sig_bool(false),
        error: sig_str(""),
        show: sig_str("ready"),
        pair_filter: sig_str(""),
        match_filter: sig_str(""),
        reason_filter: sig_str(""),
        search: sig_str(&seed_search),
        sort: sig_str(""),
        group_view: sig_str("shows"),
        offset: sig_usize(0),
        open_shows: sig_set_str(),
        closed_single: sig_set_str(),
        show_pages: RwSignal::new(BTreeMap::new()),
        handed_off: sig_bool(has_handoff),
        selected: sig_set_str(),
        problems_open: sig_bool(false),
        problems_user_toggled: sig_bool(false),
        expanded_reasons: sig_set_str(),
        plan: sig_null(),
        note: sig_str(""),
        confirmed: sig_bool(false),
        busy: sig_bool(false),
        dialog: NodeRef::new(),
        heading: NodeRef::new(),
        seq: FetchSeq::new(),
        reviews: FetchSeq::new(),
    };
    Effect::new(move |_| {
        app.refresh_tick.track();
        this.load();
    });
    Effect::new(move |_| {
        let s = this.show.get();
        if s == "ready" && !this.reason_filter.get_untracked().is_empty() {
            this.reason_filter.set(String::new());
        }
        this.pair_filter.track();
        this.match_filter.track();
        this.reason_filter.track();
        this.search.track();
        this.sort.track();
        this.group_view.track();
        this.offset.set(0);
        this.show_pages.update(BTreeMap::clear);
    });
    if let Ok(timer) = set_interval_with_handle(
        move || {
            if document_is_visible() && this.job.with_untracked(active) {
                this.post_job("status");
            }
        },
        std::time::Duration::from_secs(2),
    ) {
        on_cleanup(move || timer.clear());
    }
    crate::components::dom::el3(
        "card cleanup-panel",
        show_if(
            move || this.job.with(Value::is_object),
            move || this.progress_card(),
        ),
        dyn_v(move || {
            if !this.error.get().is_empty() {
                return el_role(
                    "banner danger",
                    "alert",
                    String::new(),
                    false,
                    vec![
                        span_t("sensitive-text", this.error.get()),
                        btn("btn", "Retry", move || this.load()),
                    ],
                );
            }
            if this.report.with(Value::is_null) {
                return el_role(
                    "",
                    "status",
                    String::new(),
                    false,
                    vec![text("Scanning duplicate files across your library…")],
                );
            }
            this.report.with_untracked(|v| this.finder(v))
        }),
        this.review_dialog(),
    )
}

impl Cleanup {
    fn reset_disclosure(self) {
        self.problems_open.set(false);
        self.problems_user_toggled.set(false);
        self.expanded_reasons.update(BTreeSet::clear);
    }

    fn set_job(self, job: Value) {
        self.status_stale.set(false);
        if number(&job, "kept") > 0
            && number(&job, "deleted") == 0
            && !self.problems_user_toggled.get_untracked()
        {
            self.problems_open.set(true);
        }
        self.job.set(job);
    }

    fn load(self) {
        let id = self.seq.next();
        let (job_id, _) = self.job_request.get_untracked();
        self.error.set(String::new());
        spawn_req_res(
            "GET",
            ENDPOINT.into(),
            None,
            Box::new(move |result| self.on_load(id, job_id, result)),
        );
    }

    #[inline(never)]
    fn on_load(self, id: u64, job_id: u64, result: Result<Value, ApiError>) {
        if !self.seq.is_current(id) {
            return;
        }
        match result {
            Ok(v) if v["files"].is_array() => {
                let all = arr_field(&v, &["files"]);
                let ready: BTreeSet<_> = all
                    .iter()
                    .filter(|f| b_field(f, &["ready"]))
                    .map(|f| s_field(f, &["id"]).to_string())
                    .collect();
                self.selected.update(|s| s.retain(|id| ready.contains(id)));
                let current_pair = self.pair_filter.get_untracked();
                if !current_pair.is_empty() && !all.iter().any(|r| pair_key(r) == current_pair) {
                    self.pair_filter.set(String::new());
                }
                if self.handed_off.get_untracked() {
                    self.handed_off.set(false);
                    let q = self.search.get_untracked().trim().to_lowercase();
                    let matching = listed(all, "all", "", "", "", &q, "");
                    let matching_ready = matching.iter().any(|r| b_field(r, &["ready"]));
                    if !matching.is_empty() && !matching_ready {
                        self.show.set("all".into());
                    }
                } else if ready.is_empty() && self.report.with_untracked(Value::is_null) {
                    self.show.set("held".into());
                }
                if self.job_request.get_untracked() == (job_id, "") {
                    self.set_job(v["job"].clone());
                }
                self.report.set(v);
            }
            Ok(_) => self
                .error
                .set("The list of duplicate files is incomplete.".into()),
            Err(e) => self.error.set(e.message),
        }
    }

    fn post_job(self, action: &'static str) {
        let (last, pending) = self.job_request.get_untracked();
        if !(pending.is_empty() || pending == "status" && action == "stop") {
            return;
        }
        let id = last.wrapping_add(1);
        self.job_request.set((id, action));
        spawn_req_res(
            "POST",
            ENDPOINT.into(),
            Some(json!({ "action": action })),
            Box::new(move |result| {
                if self.job_request.try_get_untracked() != Some((id, action)) {
                    return;
                }
                // A full scan started during this request may also carry an older snapshot.
                self.job_request.set((id.wrapping_add(1), ""));
                let Ok(v) = result else {
                    match action {
                        "reconcile" => self.app.toast(
                            "danger",
                            "Couldn’t confirm the file check. Refresh the list before trying again.",
                        ),
                        "stop" => self.app.toast(
                            "danger",
                            "Stop wasn’t confirmed. Try again if cleanup is still running.",
                        ),
                        "dismiss" => self
                            .app
                            .toast("danger", "Couldn’t dismiss cleanup. Refresh the list."),
                        _ => self.status_stale.set(true),
                    }
                    return;
                };
                let was_active = self.job.with_untracked(active);
                self.set_job(v["job"].clone());
                if action == "reconcile" {
                    if number(&v, "uncertain") > 0 {
                        self.app.toast(
                            "warn",
                            "Check finished. Some cleanup records are still on hold.",
                        );
                    } else {
                        self.app.toast(
                            "ok",
                            "File check finished. No files were deleted by this check.",
                        );
                    }
                    self.app.trigger_refresh();
                } else if action == "dismiss" {
                    self.reset_disclosure();
                } else if was_active && !active(&v["job"]) {
                    self.app.trigger_refresh();
                }
            }),
        );
    }

    /// Mounted once while a job exists so 2-second status polls never reset
    /// disclosure panels, scroll positions, or focus.
    fn progress_card(self) -> AnyView {
        let summary = dyn_v(move || self.job.with(|j| self.progress_summary(j)));
        let problems = show_if(
            move || {
                self.job.with(|j| {
                    !arr_field(j, &["problem_groups"]).is_empty()
                        || !arr_field(j, &["problems"]).is_empty()
                })
            },
            move || self.progress_problems(),
        );
        el_cls_dyn(
            move || {
                self.job.with(|j| match s_field(j, &["state"]) {
                    "blocked" => "banner danger cleanup-job",
                    "running" | "waiting" | "stopping" => "banner info cleanup-job",
                    _ => "banner cleanup-job",
                })
            },
            vec![el(
                "stack",
                vec![
                    summary,
                    show_if(
                        move || self.status_stale.get(),
                        || {
                            crate::components::dom::div_s(
                                "banner warn",
                                "Progress is out of date. Retrying automatically…",
                            )
                        },
                    ),
                    problems,
                ],
            )],
        )
    }

    #[inline(never)]
    fn progress_summary(self, j: &Value) -> AnyView {
        let running = active(j);
        let action = if running {
            let stopping = s_field(j, &["state"]) == "stopping";
            btn_dyn(
                || "btn",
                move || stopping || self.job_request.get().1 == "stop",
                move || {
                    if stopping || self.job_request.get().1 == "stop" {
                        "Stopping…".into()
                    } else {
                        "Stop cleanup".into()
                    }
                },
                move || self.post_job("stop"),
            )
        } else {
            crate::components::dom::el2(
                "flex wrap",
                btn("btn sm", "Refresh list", move || self.load()),
                btn("btn sm", "Dismiss", move || self.post_job("dismiss")),
            )
        };
        let header = crate::components::dom::el2(
            "workspace-heading",
            el_role(
                "",
                "status",
                String::new(),
                false,
                vec![strong_t(job_line(j))],
            ),
            action,
        );
        let d = number(j, "deleted");
        let k = number(j, "kept");
        let c = number(j, "files");
        let total = c.max(1) as f64;
        let bar = el_role(
            "progress-track cleanup-track",
            "progressbar",
            crate::api::sbuf!(d, " deleted, ", k, " skipped of ", videos(c)),
            false,
            vec![
                fill_seg("progress-fill ok", d as f64 * 100.0 / total),
                fill_seg("progress-fill warn", k as f64 * 100.0 / total),
            ],
        );
        let settled = d + k;
        let elapsed_secs = j["elapsed_secs"].as_u64().unwrap_or_default();
        let speed = if elapsed_secs >= 1 && settled > 0 {
            let rpm = (settled as f64 * 60.0 / elapsed_secs as f64).round() as u64;
            crate::api::sbuf!(rpm, " videos/min")
        } else {
            "—".into()
        };
        let elapsed = fmt_duration(elapsed_secs);
        let time = match j["eta_secs"].as_u64() {
            Some(eta) if s_field(j, &["state"]) == "running" => {
                crate::api::sbuf!(elapsed, " · ~", fmt_duration(eta), " left")
            }
            _ => elapsed,
        };
        let stats = crate::components::dom::el4(
            "cleanup-job-stats",
            crate::components::dom::el2("", text("File size removed"), strong_t(removed_size(j))),
            crate::components::dom::el2("", text("Skipped"), strong_t(videos(k))),
            crate::components::dom::el2("", text("Speed"), strong_t(speed)),
            crate::components::dom::el2("", text("Time"), strong_t(time)),
        );
        let mut items = vec![header, bar, stats];
        if d > 0 {
            items.push(p_t("field-hint", self.report.with(free_space_note)));
        }
        if running {
            let stage = s_field(j, &["stage"]);
            if stage == "waiting_playback" {
                items.push(p_t(
                    "field-hint",
                    playback_delay(j, self.app.incognito.get()),
                ));
                if b_field(j, &["plex_unavailable"]) || number(j, "plex_sessions") > 0 {
                    items.push(btn("btn sm", "Open Plex", move || {
                        self.app.navigate(Route::Ops(crate::state::OpsTab::Plex))
                    }));
                }
                return el("stack", items);
            }
            let mut active_names: Vec<&str> = arr_field(j, &["current_files"])
                .iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .collect();
            if active_names.is_empty() {
                let cur = s_field(j, &["current"]);
                if !cur.is_empty() {
                    active_names.push(cur);
                }
            }
            let list = active_names.join(", ");
            let line = match stage {
                "stopping" if list.is_empty() => "Finishing the current checks…".into(),
                "stopping" => crate::api::fmt_pre("Finishing work on ", &list),
                "releasing" if !list.is_empty() => {
                    crate::api::fmt_pre("Stopping seeding for ", &list)
                }
                _ if !list.is_empty() => crate::api::fmt_pre("Checking ", &list),
                _ => "Preparing next file…".into(),
            };
            items.push(crate::components::dom::el2(
                "stack",
                div_t("field-hint sensitive-text", line),
                crate::components::dom::div_s(
                    "field-hint",
                    if stage == "stopping" {
                        "Files already in progress may still be deleted. The rest will stay."
                    } else {
                        "Cleanup continues if you leave. Stop lets work in progress finish."
                    },
                ),
            ));
        }
        let b = &j["fleet_blocker"];
        if b.is_object() && !running {
            items.push(div_t(
                "field-hint sensitive-text",
                s_field(b, &["message"]).to_string(),
            ));
            items.push(nav_btn(self.app, "Open Transfers", ReasonNav::Downloads));
        }
        el("stack", items)
    }

    #[inline(never)]
    fn progress_problems(self) -> AnyView {
        let toggle = btn_expanded_kids(
            "cleanup-toggle-btn",
            Box::new(move || self.problems_open.get()),
            Box::new(move || {
                self.problems_user_toggled.set(true);
                self.problems_open.update(|v| *v = !*v);
            }),
            vec![
                span_dyn(
                    "",
                    Box::new(move || {
                        if self.problems_open.get() {
                            "▼ "
                        } else {
                            "▸ "
                        }
                        .into()
                    }),
                ),
                span_dyn(
                    "",
                    Box::new(move || {
                        let kept = self.job.with(|j| number(j, "kept"));
                        if kept > 0 {
                            crate::api::fmt_suf(&videos(kept), " skipped · See why")
                        } else {
                            "Why it stopped".into()
                        }
                    }),
                ),
            ],
        );
        let body = show_if(
            move || self.problems_open.get(),
            move || dyn_v(move || self.progress_problems_body()),
        );
        el("stack", vec![toggle, body])
    }

    #[inline(never)]
    fn progress_problems_body(self) -> AnyView {
        let app = self.app;
        let groups = self.job.with(problem_groups_list);
        let mut cards = Vec::with_capacity(groups.len());
        for (reason, count, file_names, truncated) in groups {
            let (hint, nav) = reason_guidance(&reason);
            let files_block = if file_names.is_empty() && truncated == 0 {
                empty()
            } else {
                let r_cmp = reason.clone();
                let r_tog = reason.clone();
                let r_lbl = reason.clone();
                let r_show = reason.clone();
                let fcount = file_names.len() + truncated;
                el(
                    "",
                    vec![
                        btn_expanded_kids(
                            "cleanup-toggle-btn",
                            Box::new(move || self.expanded_reasons.with(|s| s.contains(&r_cmp))),
                            Box::new(move || {
                                let key = r_tog.clone();
                                self.expanded_reasons.update(|s| {
                                    if !s.insert(key.clone()) {
                                        s.remove(&key);
                                    }
                                });
                            }),
                            vec![span_dyn(
                                "",
                                Box::new(move || {
                                    if self.expanded_reasons.with(|s| s.contains(&r_lbl)) {
                                        "Hide files".into()
                                    } else {
                                        crate::api::fmt_wrap("Show files (", &fcount, ")")
                                    }
                                }),
                            )],
                        ),
                        show_if(
                            move || self.expanded_reasons.with(|s| s.contains(&r_show)),
                            move || {
                                let mut items = Vec::with_capacity(file_names.len() + 1);
                                for f in &file_names {
                                    items.push(div_t("sensitive-text", f.clone()));
                                }
                                if truncated > 0 {
                                    items.push(div_t(
                                        "field-hint",
                                        crate::api::fmt_wrap("+ ", &truncated, " more"),
                                    ));
                                }
                                el("cleanup-file-list", items)
                            },
                        ),
                    ],
                )
            };
            cards.push(el(
                "cleanup-problem-group",
                vec![
                    crate::components::dom::el2(
                        "flex wrap",
                        span_t("badge warn", videos(count)),
                        strong_cls("sensitive-text", reason),
                    ),
                    crate::components::dom::el2(
                        "cleanup-reason-guide",
                        span_t("field-hint", hint.into()),
                        match nav {
                            Some((label, target)) => nav_btn(app, label, target),
                            None => empty(),
                        },
                    ),
                    files_block,
                ],
            ));
        }
        el("stack", cards)
    }

    fn summary_strip(self, all: &[Value], px: u64) -> AnyView {
        let ready_count = all.iter().filter(|r| b_field(r, &["ready"])).count();
        let ready_b = total_bytes(
            &all.iter()
                .filter(|r| b_field(r, &["ready"]))
                .collect::<Vec<_>>(),
        );
        let held_count = all.len().saturating_sub(ready_count);
        let held_b = total_bytes(
            &all.iter()
                .filter(|r| !b_field(r, &["ready"]))
                .collect::<Vec<_>>(),
        );
        let target_total = all.iter().filter(|r| !is_same_res(r)).count();
        let target_ready = all
            .iter()
            .filter(|r| !is_same_res(r) && b_field(r, &["ready"]))
            .count();
        let same_total = all.len().saturating_sub(target_total);
        let same_ready = ready_count.saturating_sub(target_ready);

        let tile = |label: String,
                    val: String,
                    pressed: Box<dyn Fn() -> bool + Send + Sync>,
                    on_click: Box<dyn Fn()>| {
            btn_pressed_dyn(
                "storage-total-btn",
                "storage-total-btn active",
                pressed,
                crate::api::sbuf!(label, "\n", val),
                on_click,
            )
        };

        crate::components::dom::el4(
            "storage-totals",
            tile(
                "Can be deleted".into(),
                crate::api::sbuf!(videos(ready_count), " · ", fmt_bytes(ready_b)),
                Box::new(move || self.show.get() == "ready" && self.match_filter.get().is_empty()),
                Box::new(move || {
                    self.show.set("ready".into());
                    self.match_filter.set(String::new());
                    self.reason_filter.set(String::new());
                }),
            ),
            tile(
                crate::api::fmt_wrap("Higher-res → ", &px, "p"),
                crate::api::sbuf!(target_ready, " ready / ", target_total, " total"),
                Box::new(move || self.match_filter.get() == "target"),
                Box::new(move || {
                    self.match_filter.update(|m| {
                        *m = if m == "target" {
                            String::new()
                        } else {
                            "target".into()
                        };
                    });
                }),
            ),
            tile(
                "Same-res copies".into(),
                crate::api::sbuf!(same_ready, " ready / ", same_total, " total"),
                Box::new(move || self.match_filter.get() == "same_resolution"),
                Box::new(move || {
                    self.match_filter.update(|m| {
                        *m = if m == "same_resolution" {
                            String::new()
                        } else {
                            "same_resolution".into()
                        };
                    });
                }),
            ),
            tile(
                "On hold".into(),
                crate::api::sbuf!(videos(held_count), " · ", fmt_bytes(held_b)),
                Box::new(move || self.show.get() == "held" && self.match_filter.get().is_empty()),
                Box::new(move || {
                    self.show.set("held".into());
                    self.match_filter.set(String::new());
                    self.reason_filter.set(String::new());
                }),
            ),
        )
    }

    fn held_reason_chips(self, held_rows: &[&Value], active_reason: &str) -> AnyView {
        let grouped = reasons(held_rows);
        if grouped.is_empty() {
            return empty();
        }
        let all_n = held_rows.len();
        let mut chips = vec![btn_pressed_dyn(
            "chip",
            "chip active",
            Box::new(move || self.reason_filter.get().is_empty()),
            crate::api::fmt_wrap("All on hold (", &all_n, ")"),
            Box::new(move || self.reason_filter.set(String::new())),
        )];
        for (reason, n) in grouped {
            let r_cmp = reason.clone();
            let r_set = reason.clone();
            chips.push(btn_pressed_dyn(
                "chip",
                "chip active",
                Box::new(move || self.reason_filter.get() == r_cmp),
                crate::api::sbuf!(reason, " (", n, ")"),
                Box::new(move || {
                    self.reason_filter.update(|cur| {
                        *cur = if *cur == r_set {
                            String::new()
                        } else {
                            r_set.clone()
                        };
                    })
                }),
            ));
        }
        let mut items = vec![el_role(
            "cleanup-pairs chip-bar",
            "group",
            "Filter held files by reason".into(),
            false,
            chips,
        )];
        if !active_reason.is_empty() {
            let (hint, nav) = reason_guidance(active_reason);
            items.push(crate::components::dom::el2(
                "banner info cleanup-reason-guide",
                span_t("field-hint", hint.into()),
                match nav {
                    Some((label, target)) => nav_btn(self.app, label, target),
                    None => empty(),
                },
            ));
        }
        el("stack", items)
    }

    fn pair_chips(self, all: &[Value]) -> AnyView {
        let pairs = pair_counts(all);
        if pairs.is_empty() {
            return empty();
        }
        let all_count = all.len();
        let mut chips = vec![btn_pressed_dyn(
            "chip",
            "chip active",
            Box::new(move || self.pair_filter.get().is_empty()),
            crate::api::fmt_wrap("All pairs (", &all_count, ")"),
            Box::new(move || self.pair_filter.set(String::new())),
        )];
        for (key, total_n, ready_n) in pairs {
            let k_cmp = key.clone();
            let k_set = key.clone();
            let label = if ready_n > 0 {
                crate::api::sbuf!(pair_label(&key), " (", ready_n, "/", total_n, " ready)")
            } else {
                crate::api::sbuf!(pair_label(&key), " (", total_n, ")")
            };
            chips.push(btn_pressed_dyn(
                "chip",
                "chip active",
                Box::new(move || self.pair_filter.get() == k_cmp),
                label,
                Box::new(move || self.pair_filter.set(k_set.clone())),
            ));
        }
        el_role(
            "cleanup-pairs chip-bar",
            "group",
            "Filter by resolution pair".into(),
            false,
            chips,
        )
    }

    fn recovery_notice(self, pending: &[Value], last: &Value) -> AnyView {
        let mut content = Vec::new();
        // Keep a record that blocks all removal above any collapsed file groups.
        let (unreadable, pending): (Vec<_>, Vec<_>) = pending
            .iter()
            .partition(|row| b_field(row, &["unreadable"]));
        if let Some(row) = unreadable.first() {
            content.push(strong_t(recovery_action(row).to_owned()));
        }
        if !pending.is_empty() {
            content.push(strong_t(crate::api::fmt_pre(
                "File check needed · ",
                &videos(pending.len()),
            )));
            content.push(text(
                "Cleanup was interrupted. Checking updates the library without deleting files.",
            ));
            let mut groups: BTreeMap<&'static str, Vec<&Value>> = BTreeMap::new();
            for &row in &pending {
                groups.entry(recovery_action(row)).or_default().push(row);
            }
            let private = self.app.incognito.get();
            let multiple = groups.len() > 1;
            let mut details = Vec::new();
            for (advice, rows) in groups {
                if multiple {
                    details.push(strong_t(format!("{} · {advice}", videos(rows.len()))));
                } else {
                    content.push(text(advice));
                }
                if private {
                    continue;
                }
                let mut entries = Vec::new();
                for row in rows {
                    let mut paths = Vec::new();
                    for (key, label) in [
                        ("original", "Original · "),
                        ("keep_path", "Replacement · "),
                        ("download", "Download · "),
                    ] {
                        let path = s_field(row, &[key]);
                        if !path.is_empty() {
                            paths.push(div_t("field-hint", crate::api::fmt_pre(label, path)));
                        }
                    }
                    if !paths.is_empty() {
                        entries.push(el("stack", paths));
                    }
                }
                details.extend(entries);
            }
            if !details.is_empty() {
                content.push(details_box(
                    if private {
                        "cleanup-details"
                    } else {
                        "cleanup-details sensitive-text"
                    },
                    "",
                    text(match (multiple, private) {
                        (true, true) => "Show why checks stopped",
                        (true, false) => "Show checks and affected paths",
                        _ => "Show affected paths",
                    }),
                    details,
                ));
            }
            if !self.app.auth.with(|a| a.is_admin) {
                content.push(text("Ask an administrator to check the files."));
            } else if self
                .app
                .status
                .with(crate::views::settings_setup::runtime_locked)
            {
                content.push(text(
                    "Library changes are locked. Check the files once changes are allowed.",
                ));
            } else if pending
                .iter()
                .any(|r| !b_field(r, &["legacy"]) && s_field(r, &["check"]) != "receipt")
            {
                content.push(btn_dyn(
                    || "btn sm",
                    move || !self.job_request.get().1.is_empty() || self.job.with(active),
                    move || {
                        if self.job_request.get().1 == "reconcile" {
                            "Checking files…".into()
                        } else {
                            "Check files again".into()
                        }
                    },
                    move || self.post_job("reconcile"),
                ));
            }
        }
        let repaired = number(last, "repaired");
        let retained = number(last, "retained");
        let remaining = number(last, "remaining_subtitles");
        if repaired + retained > 0 {
            content.push(div_t(
                "field-hint",
                crate::api::sbuf!(
                    "Last recovery check · ",
                    repaired,
                    " library records repaired · ",
                    retained,
                    " original videos still present"
                ),
            ));
        }
        let detached = number(last, "detached_transfers");
        if detached > 0 {
            let present = number(last, "remaining_download_files");
            content.push(div_t("field-hint", format!(
                "Previously stopped transfers · {detached}. Files still in the download folder · {present}. Checking does not restart sharing."
            )));
        }
        if remaining > 0 {
            content.push(div_t(
                "field-hint",
                crate::api::fmt_suf(&subtitles(remaining), " left in the original folders."),
            ));
        }
        el_role(
            if pending.is_empty() && unreadable.is_empty() {
                "field-hint"
            } else {
                "banner warn stack"
            },
            "status",
            String::new(),
            false,
            content,
        )
    }

    fn finder(self, data: &Value) -> AnyView {
        let px = data["target_resolution"].as_u64().unwrap_or(720);
        let all = arr_field(data, &["files"]);
        let hold = s_field(data, &["hold"]).to_string();
        if all.is_empty()
            && arr_field(data, &["interrupted"]).is_empty()
            && !data["last_check"].is_object()
            && !data["fleet_blocker"].is_object()
        {
            let app = self.app;
            return el2("stack", empty_state_actions(
                "No matching duplicates found",
                "Monarr compares copies of the same movie or episode. Import folders in All Media to add files. Choose In recovery there to find copies you moved earlier.",
                vec![btn("btn","Open All Media",move || app.navigate(Route::Library(LibraryTab::All)))]
            ), if hold.is_empty(){empty()}else{div_t("field-hint",hold)});
        }
        let mut head = vec![
            h3_t(
                "",
                crate::api::fmt_wrap("Duplicate cleanup · ", &px, "p target"),
            ),
            p_t(
                "field-hint",
                if all.is_empty() {
                    let records = arr_field(data, &["interrupted"]);
                    if records.iter().any(|row| b_field(row, &["unreadable"])) {
                        "Monarr cannot confirm which copies to keep.".into()
                    } else if records.is_empty() {
                        "No matching duplicates found.".into()
                    } else {
                        "Cleanup is on hold for the files below.".into()
                    }
                } else {
                    crate::api::fmt_wrap(
                        "Select copies for permanent deletion. Monarr keeps the ",
                        &px,
                        "p version. For matching resolutions, it prefers the smaller file.",
                    )
                },
            ),
        ];
        let pending = arr_field(data, &["interrupted"]);
        if !pending.is_empty() || data["last_check"].is_object() {
            head.push(self.recovery_notice(pending, &data["last_check"]));
        }
        if !hold.is_empty() {
            head.push(div_t("banner warn", hold));
        }
        if data["fleet_blocker"].is_object() {
            head.push(blocker_banner(
                self.app,
                &data["fleet_blocker"],
                "banner warn cleanup-blocker",
                move || self.load(),
                "Check again",
            ));
        }
        if all.is_empty() {
            return el("stack", head);
        }
        head.push(self.summary_strip(all, px));
        head.push(self.pair_chips(all));
        let (show, search, sort, group_view) = (self.show, self.search, self.sort, self.group_view);
        head.push(crate::components::dom::el4(
            "library-filters",
            input_aria(
                "search",
                "sensitive-text",
                "Title, episode or path",
                "Search duplicate files",
                search,
                None,
            ),
            select_static(
                "",
                "Show",
                show,
                &[
                    ("ready", "Can be deleted"),
                    ("held", "On hold"),
                    ("all", "All matches"),
                ],
            ),
            select_static(
                "",
                "Sort duplicates",
                sort,
                &[
                    ("", "Largest first"),
                    ("count", "Most files"),
                    ("title", "Title A–Z"),
                    ("age", "Oldest first"),
                ],
            ),
            segmented_cb(
                vec![("shows", "By show"), ("flat", "Flat list")],
                group_view,
                move |mode| group_view.set(mode.to_string()),
            ),
        ));
        head.push(dyn_v(move || {
            let (filter, pair, match_kind, reason, query, order, mode) = (
                show.get(),
                self.pair_filter.get(),
                self.match_filter.get(),
                self.reason_filter.get(),
                search.get().trim().to_lowercase(),
                sort.get(),
                group_view.get(),
            );
            self.report.with(|data| {
                let all_files = arr_field(data, &["files"]);
                let held_scope = listed(all_files, "held", &pair, &match_kind, "", &query, &order);
                let rows = listed(
                    all_files,
                    &filter,
                    &pair,
                    &match_kind,
                    &reason,
                    &query,
                    &order,
                );
                let mut body = vec![];
                if filter == "held" {
                    body.push(self.held_reason_chips(&held_scope, &reason));
                }
                if rows.is_empty() {
                    body.push(crate::components::dom::el2(
                        "flex wrap",
                        crate::components::dom::span_s(
                            "field-hint",
                            "No files match these filters.",
                        ),
                        btn("btn sm", "Reset filters", move || {
                            self.show.set("all".into());
                            self.pair_filter.set(String::new());
                            self.match_filter.set(String::new());
                            self.reason_filter.set(String::new());
                            self.search.set(String::new());
                        }),
                    ));
                    return el("stack", body);
                }
                let ids: BTreeSet<_> = rows
                    .iter()
                    .filter(|r| b_field(r, &["ready"]))
                    .map(|r| s_field(r, &["id"]).to_string())
                    .collect();
                if !ids.is_empty() {
                    body.push(self.selection_bar(ids));
                }
                let torrents = arr_field(data, &["torrents"]);
                if mode == "shows" {
                    let groups = grouped_shows(&rows, &order);
                    let single = groups.len() == 1;
                    let count = groups.len();
                    let start = self
                        .offset
                        .get()
                        .min((count - 1) / SHOW_PAGE_SIZE * SHOW_PAGE_SIZE);
                    let end = (start + SHOW_PAGE_SIZE).min(count);
                    body.extend(
                        groups[start..end]
                            .iter()
                            .map(|g| self.show_card(g, torrents, single)),
                    );
                    if count > SHOW_PAGE_SIZE {
                        body.push(self.pager(start, end, count, SHOW_PAGE_SIZE, "shows"));
                    }
                } else {
                    let count = rows.len();
                    let start = self.offset.get().min((count - 1) / PAGE_SIZE * PAGE_SIZE);
                    let end = (start + PAGE_SIZE).min(count);
                    body.extend(rows[start..end].iter().map(|r| self.row(r, torrents)));
                    if count > PAGE_SIZE {
                        body.push(self.pager(start, end, count, PAGE_SIZE, "files"));
                    }
                }
                el("stack", body)
            })
        }));
        el("stack", head)
    }

    fn pager(
        self,
        start: usize,
        end: usize,
        count: usize,
        step: usize,
        unit: &'static str,
    ) -> AnyView {
        crate::components::dom::el2(
            "workspace-heading",
            span_t(
                "field-hint",
                crate::api::sbuf!(start + 1, "–", end, " of ", count, " ", unit),
            ),
            crate::components::dom::el2(
                "flex",
                btn_dis("btn", "Previous".into(), start == 0, move || {
                    self.offset.set(start.saturating_sub(step))
                }),
                btn_dis("btn", "Next".into(), end == count, move || {
                    self.offset.set(end)
                }),
            ),
        )
    }

    fn selection_bar(self, shown: BTreeSet<String>) -> AnyView {
        let count = shown.len();
        crate::components::dom::el2(
            "workspace-heading cleanup-bar",
            crate::components::dom::el2(
                "flex wrap",
                btn_s(
                    "btn",
                    crate::api::fmt_pre("Select all ", &count),
                    move || self.selected.update(|s| s.extend(shown.iter().cloned())),
                ),
                btn_dis_fn(
                    "btn",
                    "Clear",
                    Box::new(move || self.selected.with(BTreeSet::is_empty)),
                    "",
                    Box::new(move || self.selected.update(BTreeSet::clear)),
                ),
            ),
            crate::components::dom::el2(
                "flex wrap",
                el_role(
                    "",
                    "status",
                    String::new(),
                    false,
                    vec![span_dyn(
                        "",
                        Box::new(move || {
                            self.selected.with(|s| {
                                self.report.with(|v| {
                                    let rows: Vec<_> = arr_field(v, &["files"])
                                        .iter()
                                        .filter(|r| s.contains(s_field(r, &["id"])))
                                        .collect();
                                    crate::api::sbuf!(rows.len(), " selected · ", total(&rows))
                                })
                            })
                        }),
                    )],
                ),
                btn_dis_fn(
                    "btn primary",
                    "Review deletion",
                    Box::new(move || {
                        self.selected.with(BTreeSet::is_empty) || self.job.with(active)
                    }),
                    "",
                    Box::new(move || self.open()),
                ),
            ),
        )
    }

    fn show_card(self, group: &ShowGroup<'_>, torrents: &[Value], single: bool) -> AnyView {
        let show_key = group.key.clone();
        let key_toggle = show_key.clone();
        let key_open = show_key.clone();
        let key_page = show_key.clone();
        let ready_ids = group.ready_ids.clone();
        let ready_count = ready_ids.len();
        let has_ready = ready_count > 0;
        let all_ids_chk = ready_ids.clone();
        let all_ids_ind = ready_ids.clone();
        let all_ids_set = ready_ids.clone();
        let all_ids_btn = ready_ids.clone();
        let all_ids_clr = ready_ids.clone();
        let title_aria = group.title.clone();
        let app = self.app;

        let is_open = move || {
            if single {
                !self.closed_single.with(|s| s.contains(&key_open))
            } else {
                self.open_shows.with(|s| s.contains(&key_open))
            }
        };
        let toggle_open = move || {
            if single {
                self.closed_single.update(|s| {
                    if !s.insert(key_toggle.clone()) {
                        s.remove(&key_toggle);
                    }
                });
            } else {
                self.open_shows.update(|s| {
                    if !s.insert(key_toggle.clone()) {
                        s.remove(&key_toggle);
                    }
                });
            }
        };

        let checkbox = if has_ready {
            view! {
                <label class="cleanup-show-check">
                    <input type="checkbox"
                        aria-label=move || show_pick_aria_label(app.incognito.get(), &title_aria, ready_count)
                        prop:checked=move || self.selected.with(|s| all_ids_chk.iter().all(|id| s.contains(id)))
                        prop:indeterminate=move || self.selected.with(|s| {
                            let hit = all_ids_ind.iter().filter(|id| s.contains(*id)).count();
                            hit > 0 && hit < all_ids_ind.len()
                        })
                        on:change=move |ev| {
                            let on = event_target_checked(&ev);
                            self.selected.update(|s| {
                                if on {
                                    s.extend(all_ids_set.iter().cloned());
                                } else {
                                    for id in &all_ids_set {
                                        s.remove(id);
                                    }
                                }
                            });
                        } />
                </label>
            }
            .into_any()
        } else {
            empty()
        };

        let mut pair_badges: Vec<AnyView> = group
            .pairs
            .iter()
            .map(|(k, n)| span_t("badge", crate::api::sbuf!(pair_label(k), " (", n, ")")))
            .collect();
        if has_ready {
            pair_badges.push(span_t(
                "badge ok",
                crate::api::sbuf!(ready_count, " ready · ", fmt_bytes(group.ready_bytes)),
            ));
        }
        if group.held_count > 0 {
            pair_badges.push(span_t(
                "badge warn",
                crate::api::fmt_suf(&group.held_count, " on hold"),
            ));
        }

        let head = crate::components::dom::el2(
            "cleanup-show-head",
            checkbox,
            btn_expanded_kids(
                "cleanup-show-toggle",
                Box::new(is_open.clone()),
                Box::new(toggle_open),
                vec![
                    strong_cls("sensitive-text", group.title.clone()),
                    span_kids("cleanup-show-meta flex wrap", pair_badges),
                ],
            ),
        );

        let ep_rows: Vec<Value> = group.rows.iter().map(|&r| r.clone()).collect();
        let torrents_owned = torrents.to_vec();
        let body = show_if(is_open, move || {
            let mut inner = vec![];
            if has_ready {
                let ids_for_sel = all_ids_btn.clone();
                let ids_for_clr = all_ids_clr.clone();
                inner.push(crate::components::dom::el2(
                    "flex wrap cleanup-show-actions",
                    btn_s(
                        "btn sm",
                        crate::api::fmt_wrap("Select all ", &ready_count, " ready"),
                        move || {
                            self.selected
                                .update(|s| s.extend(ids_for_sel.iter().cloned()))
                        },
                    ),
                    btn("btn sm", "Clear show", move || {
                        self.selected.update(|s| {
                            for id in &ids_for_clr {
                                s.remove(id);
                            }
                        })
                    }),
                ));
            }
            let kp = key_page.clone();
            let kp_prev = key_page.clone();
            let kp_next = key_page.clone();
            let total_eps = ep_rows.len();
            let page_start = self
                .show_pages
                .with(|m| m.get(&kp).copied().unwrap_or(0))
                .min(total_eps.saturating_sub(1) / PAGE_SIZE * PAGE_SIZE);
            let page_end = (page_start + PAGE_SIZE).min(total_eps);
            inner.extend(
                ep_rows[page_start..page_end]
                    .iter()
                    .map(|r| self.row(r, &torrents_owned)),
            );
            if total_eps > PAGE_SIZE {
                inner.push(crate::components::dom::el2(
                    "workspace-heading",
                    span_t(
                        "field-hint",
                        crate::api::sbuf!(
                            page_start + 1,
                            "–",
                            page_end,
                            " of ",
                            total_eps,
                            " files"
                        ),
                    ),
                    crate::components::dom::el2(
                        "flex",
                        btn_dis("btn sm", "Previous".into(), page_start == 0, move || {
                            self.show_pages.update(|m| {
                                m.insert(kp_prev.clone(), page_start.saturating_sub(PAGE_SIZE));
                            })
                        }),
                        btn_dis("btn sm", "Next".into(), page_end == total_eps, move || {
                            self.show_pages.update(|m| {
                                m.insert(kp_next.clone(), page_end);
                            })
                        }),
                    ),
                ));
            }
            el("cleanup-show-body stack", inner)
        });

        let has_selected_here = move || {
            self.selected
                .with(|s| ready_ids.iter().any(|id| s.contains(id)))
        };
        el_cls_dyn(
            move || {
                if has_selected_here() {
                    "cleanup-show has-selected"
                } else {
                    "cleanup-show"
                }
            },
            vec![head, body],
        )
    }

    fn row(self, row: &Value, torrents: &[Value]) -> AnyView {
        let title = name(row);
        let ready = b_field(row, &["ready"]);
        let heading = if ready {
            let id = s_field(row, &["id"]).to_string();
            let picked = id.clone();
            let aria_title = title.clone();
            let app = self.app;
            view! {
                <label class="dup-pick">
                    <input type="checkbox"
                        aria-label=move || episode_pick_aria_label(app.incognito.get(), &aria_title)
                        prop:checked=move || self.selected.with(|s| s.contains(&picked))
                        on:change=move |ev| self.selected.update(|s| {
                            if event_target_checked(&ev) { s.insert(id.clone()); } else { s.remove(&id); }
                        }) />
                    {title}
                </label>
            }
            .into_any()
        } else {
            strong_t(title)
        };
        let seed = torrents
            .iter()
            .find(|t| row["torrent"].is_number() && t["transfer_id"] == row["torrent"]);
        let own = arr_field(row, &["subtitles"]).len();
        let mut note = match seed {
            _ if !ready => s_field(row, &["reason"]).to_string(),
            Some(seed) => crate::api::fmt_pre("Stops seeding ", s_field(seed, &["name"])),
            None => "Not in a torrent".into(),
        };
        if ready && own > 0 {
            note = crate::api::sbuf!(note, " · Also deletes ", subtitles(own));
        }
        let keep = &row["keep"];
        let keep_label = crate::api::sbuf!(
            if ready { "Keep " } else { "Other copy " },
            s_field(keep, &["resolution"]),
            " · ",
            size(keep, "bytes")
        );
        article(
            "storage-entry",
            vec![crate::components::dom::el3(
                "storage-line",
                crate::components::dom::el2(
                    "sensitive-text",
                    heading,
                    div_t(
                        "field-hint",
                        if ready {
                            format!(
                                "Keep {}\nRemove {}",
                                s_field(keep, &["path"]),
                                s_field(row, &["path"])
                            )
                        } else {
                            s_field(row, &["path"]).to_string()
                        },
                    ),
                ),
                crate::components::dom::el2(
                    "",
                    strong_t(crate::api::sbuf!(
                        if ready { "Remove " } else { "On hold · " },
                        s_field(row, &["resolution"]),
                        " · ",
                        size(row, "bytes")
                    )),
                    div_t("field-hint", keep_label),
                ),
                crate::components::dom::el2(
                    "",
                    if ready {
                        crate::components::dom::span_s("badge ok", "Can be deleted")
                    } else {
                        crate::components::dom::span_s("badge warn", "On hold")
                    },
                    div_t("field-hint sensitive-text", note),
                ),
            )],
        )
    }

    fn open(self) {
        let Some(dialog) = self.dialog.get_untracked() else {
            return;
        };
        if dialog.show_modal().is_ok() {
            self.note.set(String::new());
            self.review();
        }
    }

    fn close(self) {
        if self.busy.get_untracked() {
            return;
        }
        self.reviews.invalidate();
        if let Some(dialog) = self.dialog.get_untracked() {
            dialog.close();
        }
        self.plan.set(Value::Null);
    }

    fn review(self) {
        self.plan.set(Value::Null);
        self.confirmed.set(false);
        if let Some(h) = self.heading.get_untracked() {
            let _ = h.focus();
        }
        if self.app.incognito.get_untracked() {
            return;
        }
        let id = self.reviews.next();
        let selected: Vec<_> = self.selected.get_untracked().into_iter().collect();
        spawn_req_res(
            "POST",
            ENDPOINT.into(),
            Some(json!({"action":"review","file_ids":selected})),
            Box::new(move |result| {
                if !self.reviews.is_current(id) {
                    return;
                }
                match result {
                    Ok(v) if complete_review(&v) => self.plan.set(v),
                    Ok(_) => self.fail("The review is incomplete.".into()),
                    Err(e) => self.fail(e.message),
                }
            }),
        );
    }

    fn fail(self, message: String) {
        self.note.set(message);
        self.plan.set(json!({"failed":true}));
    }

    fn apply(self) {
        // A background refresh can change the selected rows during review.
        // Submit only the videos shown in this confirmation.
        let (digest, selected) = self.plan.with_untracked(|p| {
            let ids = arr_field(p, &["reviewed_files"])
                .iter()
                .map(|r| s_field(r, &["id"]).to_owned())
                .collect::<Vec<_>>();
            (s_field(p, &["review_digest"]).to_owned(), ids)
        });
        if digest.is_empty()
            || selected.is_empty()
            || !self.confirmed.get_untracked()
            || self.busy.get_untracked()
            || self.app.incognito.get_untracked()
        {
            return;
        }
        self.busy.set(true);
        self.note.set(String::new());
        spawn_req_res(
            "POST",
            ENDPOINT.into(),
            Some(json!({"action":"delete","file_ids":selected,
                "review_digest":digest,"confirm_permanent":true})),
            Box::new(move |result: Result<Value, ApiError>| {
                if self.busy.try_set(false).is_some() {
                    return;
                }
                match result {
                    Ok(v) => {
                        self.seq.invalidate();
                        let (id, _) = self.job_request.get_untracked();
                        self.job_request.set((id.wrapping_add(1), ""));
                        self.close();
                        self.reset_disclosure();
                        self.selected.update(BTreeSet::clear);
                        self.set_job(v["job"].clone());
                    }
                    Err(e) if e.status == 409 => {
                        self.note
                            .set("The list changed. Review it again before deleting.".into());
                        self.review();
                    }
                    Err(e) => self.fail(e.message),
                }
            }),
        );
    }

    fn review_dialog(self) -> AnyView {
        let (dialog, heading) = (self.dialog, self.heading);
        view! {
            <dialog class="modal-card duplicate-review" node_ref=dialog aria-labelledby="cleanup-heading"
                on:cancel=move |ev: web_sys::Event| { ev.prevent_default(); self.close(); }
                on:keydown=move |ev| ev.stop_propagation()>
                <div class="modal-head">
                    <div><h3 id="cleanup-heading" tabindex="-1" node_ref=heading>"Review permanent deletion"</h3></div>
                    {btn_dyn(|| "btn sm", move || self.busy.get(), || "Close".into(), move || self.close())}
                </div>
                {dyn_v(move || {
                    let mut body = vec![];
                    let note = self.note.get();
                    if !note.is_empty() {
                        body.push(el_role("dup-note sensitive-text", "status", String::new(), false, vec![text_s(note)]));
                    }
                    let foot = if self.app.incognito.get() {
                        body.push(crate::components::dom::div_s("dup-note", "Turn off Private mode to compare the files before deleting anything."));
                        empty()
                    } else {
                        self.plan.with(|plan| self.plan_view(plan, &mut body))
                    };
                    vec![el("modal-body", body), crate::components::dom::el1("modal-foot", foot)].into_any()
                })}
            </dialog>
        }
        .into_any()
    }

    fn plan_view(self, plan: &Value, body: &mut Vec<AnyView>) -> AnyView {
        if plan.is_null() {
            body.push(el_role(
                "dup-note",
                "status",
                String::new(),
                false,
                vec![text("Checking files, torrents and seeding goals…")],
            ));
            return empty();
        }
        if b_field(plan, &["failed"]) {
            return btn("btn", "Try again", move || {
                self.note.set(String::new());
                self.review()
            });
        }
        if plan["fleet_blocker"].is_object() {
            let b = &plan["fleet_blocker"];
            let msg = s_field(b, &["message"]).to_string();
            let tname = s_field(b, &["torrent_name"]);
            let inst = s_field(b, &["instance_id"]);
            let meta = [tname, inst]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            body.push(el_role(
                "banner danger cleanup-blocker",
                "alert",
                String::new(),
                false,
                vec![
                    crate::components::dom::strong_s(
                        "Nothing was deleted. Check this torrent in Activity → Transfers.",
                    ),
                    div_t("sensitive-text", msg),
                    if meta.is_empty() {
                        empty()
                    } else {
                        div_t("field-hint sensitive-text", meta)
                    },
                ],
            ));
            return crate::components::dom::el2(
                "flex wrap",
                btn("btn primary", "Open Transfers", move || {
                    self.close();
                    self.app.navigate(Route::Pipeline(PipelineTab::Transfers));
                }),
                btn("btn", "Check again", move || {
                    self.note.set(String::new());
                    self.review()
                }),
            );
        }
        let count = number(plan, "files");
        let own = number(plan, "subtitles");
        let delete_count = count + own;
        let same_res_count = number(plan, "same_resolution_files");
        let target_count = count.saturating_sub(same_res_count);
        let px = number(plan, "target_resolution");
        let torrents = arr_field(plan, &["torrents"]);
        let skipped: Vec<_> = arr_field(plan, &["skipped"]).iter().collect();
        if count == 0 {
            body.push(crate::components::dom::strong_s(
                "None of these files can be deleted now.",
            ));
        } else {
            let keep_note = if same_res_count == 0 {
                crate::api::fmt_wrap("The verified ", &px, "p copies stay.")
            } else if target_count == 0 {
                "You keep one copy of each episode at the same resolution.".to_string()
            } else {
                crate::api::fmt_wrap(
                    "You keep the verified ",
                    &px,
                    "p versions and one file from each same-resolution pair.",
                )
            };
            body.push(strong_t(keep_note));
            let rows = arr_field(plan, &["reviewed_files"]);
            body.push(p_t(
                "",
                format!(
                    "Permanently remove {} ({} of video) and {}.",
                    videos(count),
                    size(plan, "bytes"),
                    subtitles(own)
                ),
            ));
            let mut paths = Vec::new();
            for r in rows {
                paths.push(strong_t(name(r)));
                paths.push(div_t(
                    "field-hint",
                    format!("Keep · {}", s_field(r, &["keep_path"])),
                ));
                paths.push(div_t(
                    "field-hint",
                    format!("Remove · {}", s_field(r, &["path"])),
                ));
                for sub in arr_field(r, &["subtitles"]) {
                    paths.push(div_t(
                        "field-hint",
                        format!("Remove subtitle · {}", sub.as_str().unwrap_or_default()),
                    ));
                }
            }
            body.push(if rows.len() <= 2 {
                el("cleanup-details sensitive-text", paths)
            } else {
                details_box(
                    "cleanup-details sensitive-text",
                    "",
                    text("Compare every file to keep and remove"),
                    paths,
                )
            });
            if own > 0 {
                body.push(crate::components::dom::p_s(
                    "field-hint",
                    "The copies you keep have the same subtitle languages.",
                ));
            }
            body.push(crate::components::dom::p_s("field-hint","Monarr rechecks the files and pauses during playback. Links or snapshots can keep using disk space."));
        }
        if !torrents.is_empty() {
            let word = if torrents.len() == 1 {
                " torrent stops seeding"
            } else {
                " torrents stop seeding"
            };
            body.push(h3_t("", crate::api::sbuf!(torrents.len(), word)));
            body.push(crate::components::dom::p_s(
                "field-hint",
                "Seeding stops for every file in each listed torrent, including files you keep.",
            ));
            body.extend(torrents.iter().map(torrent));
        }
        if !skipped.is_empty() {
            body.push(h3_t(
                "",
                crate::api::fmt_suf(&videos(skipped.len()), " excluded from cleanup"),
            ));
            body.push(reason_list(&skipped));
        }
        if count == 0 {
            return empty();
        }
        let ack = if torrents.is_empty() {
            "I understand that deletion is permanent."
        } else {
            "I understand that deletion is permanent and the listed torrents will stop seeding."
        };
        body.push(
            view! {
                <label class="dup-pick dup-ack">
                    <input type="checkbox" prop:checked=move || self.confirmed.get()
                        on:change=move |ev| self.confirmed.set(event_target_checked(&ev)) />
                    <span>{ack}</span>
                </label>
            }
            .into_any(),
        );
        vec![
            btn_dis_fn(
                "btn",
                "Cancel",
                Box::new(move || self.busy.get()),
                "",
                Box::new(move || self.close()),
            ),
            btn_dyn(
                || "btn danger",
                move || !self.confirmed.get() || self.busy.get(),
                move || {
                    if self.busy.get() {
                        "Starting…".into()
                    } else {
                        crate::api::fmt_pre("Permanently delete ", &files(delete_count))
                    }
                },
                move || self.apply(),
            ),
        ]
        .into_any()
    }
}

fn torrent(row: &Value) -> AnyView {
    let seed = &row["seed"];
    let staying = arr_field(row, &["staying"]);
    let mut body = vec![
        strong_cls("sensitive-text", s_field(seed, &["name"]).to_string()),
        div_t(
            "field-hint sensitive-text",
            crate::api::sbuf!(
                s_field(seed, &["tracker_domain"]),
                " · ",
                videos(number(row, "files")),
                " to delete · ",
                size(row, "bytes")
            ),
        ),
    ];
    if !staying.is_empty() {
        if let Some(f) = staying.first() {
            let extra = staying.len() - 1;
            let rest = if extra == 0 {
                String::new()
            } else {
                format!(" and {extra} more")
            };
            body.push(div_t(
                "banner warn sensitive-text",
                format!(
                    "Also stops seeding {}{rest}. These files stay in your library.",
                    name(f)
                ),
            ));
            if extra == 0 {
                return el("dup-group", body);
            }
        }
        body.push(details_box(
            "cleanup-details",
            "",
            text_s(crate::api::sbuf!(
                videos(staying.len()),
                " from this torrent ",
                if staying.len() == 1 { "stays" } else { "stay" },
                " in your library without seeding"
            )),
            staying
                .iter()
                .map(|f| {
                    div_t(
                        "field-hint sensitive-text",
                        crate::api::sbuf!(name(f), " · ", s_field(f, &["resolution"])),
                    )
                })
                .collect(),
        ));
    }
    el("dup-group", body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_cleanup_gives_one_safe_next_step_without_showing_error_text() {
        let row = json!({"check":"playback","original":"/private/video","error":"secret"});
        let tip = recovery_action(&row);
        assert!(tip.contains("Playback"));
        assert!(!tip.contains("secret") && !tip.contains("private"));
        assert!(recovery_action(&json!({"check":"replacement"})).contains("kept copy"));
        assert!(recovery_action(&json!({"legacy":true})).contains("manually"));
        assert!(
            recovery_action(&json!({"unreadable": true, "check":"receipt"}))
                .contains("Duplicate removal is paused")
        );
        assert!(recovery_action(&json!({"check":"/private/video"})).contains("folders"));
    }

    #[test]
    fn maintenance_identifies_playback_without_titles_or_masked_users() {
        let job = json!({"monarr_streams":2,"plex_sessions":1,"plex_viewers":[{"user":"Alex","paused":true,"title":"Private Film"}]});
        let message = playback_delay(&job, false);
        assert!(
            message.contains("Alex")
                && message.contains("paused")
                && message.contains("2 streaming")
        );
        assert!(!message.contains("Private Film"));
        assert!(!playback_delay(&job, true).contains("Alex"));
        assert!(playback_delay(&json!({"plex_unavailable":true}), true)
            .contains("Check its connection"));
    }

    #[test]
    fn actionable_review_requires_all_video_and_subtitle_paths() {
        let mut plan = json!({
            "files":1, "subtitles":1, "review_digest":"approved",
            "skipped":[{"id":"held"}], "torrents":[]
        });
        assert!(!complete_review(&plan));
        plan["reviewed_files"] = json!([{
            "id":"old", "path":"old.mkv", "keep_path":"new.mkv", "subtitles":["old.en.srt"]
        }]);
        assert!(complete_review(&plan));
        for keeper in ["old.mkv", "old.en.srt"] {
            let mut conflict = plan.clone();
            conflict["reviewed_files"].as_array_mut().unwrap()[0]["keep_path"] = json!(keeper);
            assert!(!complete_review(&conflict));
        }
        plan["subtitles"] = json!(2);
        assert!(!complete_review(&plan));
        plan["subtitles"] = json!(1);
        plan["reviewed_files"].as_array_mut().unwrap()[0]["keep_path"] = Value::Null;
        assert!(!complete_review(&plan));
        plan["fleet_blocker"] = json!({"message":"Missing file"});
        assert!(complete_review(&plan));
        assert!(complete_review(
            &json!({"files":0,"skipped":[],"torrents":[]})
        ));
    }

    #[test]
    fn files_can_be_found_filtered_by_pair_and_sorted_without_offering_held_ones() {
        let rows = [
            json!({"id":"a","item_id":"s2","title":"Beta","episode":"S01E02","resolution":"1080p","keep":{"resolution":"720p"},"match_kind":"target","bytes":10,"age_days":5,"ready":true}),
            json!({"id":"b","item_id":"s1","title":"Alpha","episode":"S01E01","resolution":"720p","keep":{"resolution":"720p"},"match_kind":"same_resolution","bytes":30,"age_days":1,"ready":true,"path":"/tv/One"}),
            json!({"id":"c","item_id":"s1","title":"Alpha","episode":"S01E02","resolution":"1080p","keep":{"resolution":"720p"},"match_kind":"target","bytes":90,"age_days":9,"ready":false,"reason":"Seeding"}),
            json!({"id":"d","item_id":"s3","title":"Gamma","resolution":"720p","keep":{"resolution":"720p"},"match_kind":"same_resolution","bytes":1,"ready":false,"reason":"Not verified"}),
            json!({"id":"e","item_id":"s3","title":"Gamma","resolution":"720p","keep":{"resolution":"720p"},"match_kind":"same_resolution","bytes":1,"ready":false,"reason":"Seeding"}),
        ];
        let ids = |show, pair, mk, reason, search, sort| {
            listed(&rows, show, pair, mk, reason, search, sort)
                .iter()
                .map(|r| s_field(r, &["id"]))
                .collect::<String>()
        };
        assert_eq!(ids("ready", "", "", "", "", ""), "ba");
        assert_eq!(ids("ready", "720p+720p", "", "", "", ""), "b");
        assert_eq!(ids("ready", "1080p→720p", "", "", "", ""), "a");
        assert_eq!(ids("ready", "", "same_resolution", "", "", ""), "b");
        assert_eq!(ids("ready", "", "target", "", "", ""), "a");
        assert_eq!(ids("held", "", "", "Seeding", "", ""), "ce");
        assert_eq!(ids("held", "", "", "Not verified", "", ""), "d");
        assert_eq!(ids("ready", "", "", "", "", "age"), "ab");
        assert_eq!(ids("all", "", "", "", "", "title"), "bcade");
        assert_eq!(ids("all", "", "", "", "s01e02", ""), "ca");
        assert_eq!(ids("ready", "", "", "", "/tv/one", ""), "b");
        assert_eq!(
            pair_counts(&rows),
            [("720p+720p".into(), 3, 1), ("1080p→720p".into(), 2, 1),]
        );
        assert_eq!(
            reasons(&listed(&rows, "held", "", "", "", "", "")),
            [("Seeding".into(), 2), ("Not verified".into(), 1)]
        );
    }

    #[test]
    fn grouped_shows_sorts_and_scopes_ready_ids_and_redacts_aria() {
        let rows = [
            json!({"id":"a1","item_id":"alpha","title":"Alpha","resolution":"1080p","keep":{"resolution":"720p"},"match_kind":"target","bytes":40,"age_days":2,"ready":true}),
            json!({"id":"a2","item_id":"alpha","title":"Alpha","resolution":"720p","keep":{"resolution":"720p"},"match_kind":"same_resolution","bytes":100,"age_days":8,"ready":false}),
            json!({"id":"b1","item_id":"beta","title":"Beta","resolution":"720p","keep":{"resolution":"720p"},"match_kind":"same_resolution","bytes":80,"age_days":4,"ready":true}),
            json!({"id":"g1","item_id":"gamma","title":"Gamma","resolution":"1080p","keep":{"resolution":"720p"},"match_kind":"target","bytes":10,"age_days":1,"ready":true}),
            json!({"id":"g2","item_id":"gamma","title":"Gamma","resolution":"1080p","keep":{"resolution":"720p"},"match_kind":"target","bytes":10,"age_days":1,"ready":true}),
            json!({"id":"g3","item_id":"gamma","title":"Gamma","resolution":"1080p","keep":{"resolution":"720p"},"match_kind":"target","bytes":10,"age_days":1,"ready":true}),
        ];
        let all = listed(&rows, "all", "", "", "", "", "");
        let by_bytes = grouped_shows(&all, "");
        assert_eq!(
            by_bytes
                .iter()
                .map(|g| g.title.as_str())
                .collect::<Vec<_>>(),
            vec!["Beta", "Alpha", "Gamma"]
        );
        assert_eq!(by_bytes[1].ready_ids, vec!["a1"]);
        assert_eq!(by_bytes[1].held_count, 1);
        let by_count = grouped_shows(&all, "count");
        assert_eq!(by_count[0].title, "Gamma");
        let by_title = grouped_shows(&all, "title");
        assert_eq!(by_title[0].title, "Alpha");
        let by_age = grouped_shows(&all, "age");
        assert_eq!(by_age[0].title, "Alpha");
        assert_eq!(
            show_pick_aria_label(false, "Alpha", 1),
            "Select 1 ready file in Alpha"
        );
        assert_eq!(
            show_pick_aria_label(false, "Alpha", 2),
            "Select 2 ready files in Alpha"
        );
        assert_eq!(
            show_pick_aria_label(true, "Alpha", 1),
            "Select 1 ready file in this show"
        );
        assert_eq!(
            episode_pick_aria_label(false, "Alpha · S01E01"),
            "Select Alpha · S01E01 for deletion"
        );
        assert_eq!(
            episode_pick_aria_label(true, "Alpha · S01E01"),
            "Select duplicate file for deletion"
        );
    }

    #[test]
    fn progress_never_claims_more_than_the_server_deleted_and_groups_problems() {
        let mut job = json!({"state":"stopped","files":3,"deleted":1,"freed_bytes":1048576});
        assert_eq!(job_line(&job), "Stopped · 1 of 3 videos deleted");
        assert_eq!(removed_size(&job), "1.00 MiB");
        assert!(free_space_note(&job).contains("unavailable"));
        assert!(free_space_note(&json!({"available_bytes":2097152}))
            .starts_with("2.00 MiB free at the last scan"));
        assert!(!active(&job));
        job["state"] = json!("blocked");
        assert!(!active(&job));
        assert!(job_line(&job).starts_with("Blocked by torrent client"));
        for state in ["running", "waiting", "stopping"] {
            job["state"] = json!(state);
            assert!(active(&job));
        }
        assert!(!active(&Value::Null));

        // Client fallback grouping when problem_groups is absent.
        let fallback_job = json!({
            "problems": [
                {"name": "Show A S01E01", "files": 1, "reason": "Missing file"},
                {"name": "Show B S01E02", "files": 1, "reason": "Seeding"},
                {"name": "Show A S01E02", "files": 1, "reason": "Missing file"},
            ]
        });
        let groups = problem_groups_list(&fallback_job);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0, "Missing file");
        assert_eq!(groups[0].1, 2);
        assert_eq!(groups[0].2, vec!["Show A S01E01", "Show A S01E02"]);
        assert_eq!(groups[1].0, "Seeding");
        assert_eq!(groups[1].1, 1);

        // Server-provided problem_groups take precedence.
        let server_job = json!({
            "problem_groups": [
                {"reason": "Torrent blocked", "count": 250, "files": ["Ep 1"], "truncated": 249}
            ],
            "problems": [{"name": "Ep 1", "files": 1, "reason": "Old"}]
        });
        let sgroups = problem_groups_list(&server_job);
        assert_eq!(sgroups.len(), 1);
        assert_eq!(sgroups[0].1, 250);
        assert_eq!(sgroups[0].3, 249);
        assert_eq!(fmt_duration(45), "45s");
        assert_eq!(fmt_duration(125), "2m 5s");
        assert_eq!(fmt_duration(3720), "1h 2m");
    }
}
