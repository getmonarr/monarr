//! Find, group, sort and delete off-target and same-resolution duplicate files.
//! The server reviews one exact list, then works through it without this page.
use super::storage::size;
use crate::api::{
    arr_field, b_field, document_is_visible, fmt_bytes, s_field, spawn_req_res, ApiError,
};
use crate::components::dom::*;
use crate::json_lite::{json, Value};
use crate::state::{AppState, FetchSeq, LibraryTab, Route};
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
    error: RwSignal<String>,
    show: RwSignal<String>,
    pair_filter: RwSignal<String>,
    search: RwSignal<String>,
    sort: RwSignal<String>,
    group_view: RwSignal<String>,
    offset: RwSignal<usize>,
    open_shows: RwSignal<BTreeSet<String>>,
    closed_single: RwSignal<BTreeSet<String>>,
    show_pages: RwSignal<BTreeMap<String, usize>>,
    handed_off: RwSignal<bool>,
    selected: RwSignal<BTreeSet<String>>,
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

fn files(count: usize) -> String {
    crate::api::sbuf!(count, if count == 1 { " file" } else { " files" })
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

fn number(row: &Value, key: &str) -> usize {
    row[key].as_u64().unwrap_or_default() as usize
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
    search: &str,
    sort: &str,
) -> Vec<&'a Value> {
    let mut rows: Vec<_> = rows
        .iter()
        .filter(|r| match show {
            "ready" => b_field(r, &["ready"]),
            "held" => !b_field(r, &["ready"]),
            _ => true,
        })
        .filter(|r| pair.is_empty() || pair_key(r) == pair)
        .filter(|r| {
            search.is_empty()
                || name(r).to_lowercase().contains(search)
                || s_field(r, &["path"]).to_lowercase().contains(search)
        })
        .collect();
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
                    strong_t(files(n)),
                    span_t("sensitive-text", reason),
                )
            })
            .collect(),
    )
}

fn job_line(job: &Value) -> String {
    let (deleted, count) = (number(job, "deleted"), number(job, "files"));
    let done = crate::api::sbuf!(
        deleted,
        " of ",
        files(count),
        " deleted · ",
        size(job, "freed_bytes")
    );
    match s_field(job, &["state"]) {
        "waiting" => crate::api::fmt_pre("Paused while something is playing · ", &done),
        "stopping" => crate::api::fmt_pre("Stopping after this file · ", &done),
        "stopped" => crate::api::fmt_pre("Stopped · ", &done),
        "done" => crate::api::fmt_pre("Finished · ", &done),
        _ => crate::api::fmt_pre("Deleting · ", &done),
    }
}

pub(in crate::views) fn workspace(app: AppState) -> AnyView {
    crate::components::dom::el2(
        "page-wrap library-storage library-duplicates",
        crate::components::dom::el2(
            "workspace-heading",
            h2_cls("workspace-title", vec![text("Duplicates & cleanup")]),
            btn("btn", "Storage & seeding rules", move || {
                app.navigate(Route::Library(LibraryTab::Storage))
            }),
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
        error: sig_str(""),
        show: sig_str("ready"),
        pair_filter: sig_str(""),
        search: sig_str(&seed_search),
        sort: sig_str(""),
        group_view: sig_str("shows"),
        offset: RwSignal::new(0),
        open_shows: RwSignal::new(BTreeSet::new()),
        closed_single: RwSignal::new(BTreeSet::new()),
        show_pages: RwSignal::new(BTreeMap::new()),
        handed_off: sig_bool(has_handoff),
        selected: RwSignal::new(BTreeSet::new()),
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
        this.show.track();
        this.pair_filter.track();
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
        dyn_v(move || this.progress()),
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
    fn load(self) {
        let id = self.seq.next();
        self.error.set(String::new());
        spawn_req_res(
            "GET",
            ENDPOINT.into(),
            None,
            Box::new(move |result| {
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
                        if !current_pair.is_empty()
                            && !all.iter().any(|r| pair_key(r) == current_pair)
                        {
                            self.pair_filter.set(String::new());
                        }
                        if self.handed_off.get_untracked() {
                            self.handed_off.set(false);
                            let q = self.search.get_untracked().trim().to_lowercase();
                            let matching = listed(all, "all", "", &q, "");
                            let matching_ready = matching.iter().any(|r| b_field(r, &["ready"]));
                            if !matching.is_empty() && !matching_ready {
                                self.show.set("all".into());
                            }
                        } else if ready.is_empty() && self.report.with_untracked(Value::is_null) {
                            self.show.set("held".into());
                        }
                        self.job.set(v["job"].clone());
                        self.report.set(v);
                    }
                    Ok(_) => self
                        .error
                        .set("The list of duplicate files is incomplete.".into()),
                    Err(e) => self.error.set(e.message),
                }
            }),
        );
    }

    fn post_job(self, action: &'static str) {
        spawn_req_res(
            "POST",
            ENDPOINT.into(),
            Some(json!({ "action": action })),
            Box::new(move |result| {
                let (Ok(v), Some(before)) = (result, self.job.try_get_untracked()) else {
                    return;
                };
                self.job.set(v["job"].clone());
                if active(&before) && !active(&v["job"]) {
                    self.app.trigger_refresh();
                }
            }),
        );
    }

    fn progress(self) -> AnyView {
        self.job.with(|job| {
            if !job.is_object() {
                return empty();
            }
            let running = active(job);
            let settled = number(job, "deleted") + number(job, "kept");
            let count = number(job, "files");
            let mut body = vec![crate::components::dom::el2(
                "workspace-heading",
                el_role(
                    "",
                    "status",
                    String::new(),
                    false,
                    vec![strong_t(job_line(job))],
                ),
                if running {
                    btn_dis(
                        "btn",
                        "Stop after this file".into(),
                        s_field(job, &["state"]) == "stopping",
                        move || self.post_job("stop"),
                    )
                } else {
                    empty()
                },
            )];
            if running {
                body.push(progress_bar(
                    settled as f64 * 100.0 / count.max(1) as f64,
                    "progress-track",
                    "",
                    settled as i64,
                    count as i64,
                ));
                let current = s_field(job, &["current"]);
                if !current.is_empty() {
                    body.push(div_t(
                        "field-hint sensitive-text",
                        crate::api::fmt_wrap(
                            "Checking ",
                            current,
                            ". Large files take a few minutes.",
                        ),
                    ));
                }
                body.push(crate::components::dom::div_s(
                    "field-hint",
                    "You can leave this page. The server keeps going.",
                ));
            }
            let problems = arr_field(job, &["problems"]);
            if !problems.is_empty() {
                let kept = number(job, "kept");
                body.push(details_box(
                    "cleanup-details",
                    "",
                    text_s(if kept > 0 {
                        crate::api::fmt_suf(&files(kept), " kept. See why")
                    } else {
                        "Why it stopped".into()
                    }),
                    problems
                        .iter()
                        .map(|p| {
                            div_t(
                                "field-hint sensitive-text",
                                crate::api::sbuf!(
                                    s_field(p, &["name"]),
                                    " ",
                                    s_field(p, &["reason"])
                                )
                                .trim()
                                .to_string(),
                            )
                        })
                        .collect(),
                ));
            }
            crate::components::dom::el1(
                if running {
                    "banner info cleanup-job"
                } else {
                    "banner cleanup-job"
                },
                el("stack", body),
            )
        })
    }

    fn summary_strip(self, all: &[Value], px: u64) -> AnyView {
        let ready: Vec<_> = all.iter().filter(|r| b_field(r, &["ready"])).collect();
        let held: Vec<_> = all.iter().filter(|r| !b_field(r, &["ready"])).collect();
        let target_total = all.iter().filter(|r| !is_same_res(r)).count();
        let target_ready = ready.iter().filter(|r| !is_same_res(r)).count();
        let same_total = all.len() - target_total;
        let same_ready = ready.len() - target_ready;
        crate::components::dom::el4(
            "storage-totals",
            crate::components::dom::el2(
                "",
                text("Can be deleted"),
                strong_t(crate::api::sbuf!(files(ready.len()), " · ", total(&ready))),
            ),
            crate::components::dom::el2(
                "",
                text_s(crate::api::fmt_wrap("Higher-res → ", &px, "p")),
                strong_t(crate::api::sbuf!(
                    target_ready,
                    " ready / ",
                    target_total,
                    " total"
                )),
            ),
            crate::components::dom::el2(
                "",
                text("Same-res (keep smaller)"),
                strong_t(crate::api::sbuf!(
                    same_ready,
                    " ready / ",
                    same_total,
                    " total"
                )),
            ),
            crate::components::dom::el2(
                "",
                text("Kept for now"),
                strong_t(crate::api::sbuf!(files(held.len()), " · ", total(&held))),
            ),
        )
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

    fn finder(self, data: &Value) -> AnyView {
        let px = data["target_resolution"].as_u64().unwrap_or(720);
        let all = arr_field(data, &["files"]);
        let hold = s_field(data, &["hold"]).to_string();
        let mut head = vec![
            h3_t(
                "",
                crate::api::fmt_wrap("Duplicate cleanup · ", &px, "p target"),
            ),
            p_t(
                "field-hint",
                if all.is_empty() {
                    crate::api::fmt_wrap(
                        "No higher-resolution files with a ",
                        &px,
                        "p copy or exact same-resolution TV duplicate pairs remain.",
                    )
                } else {
                    crate::api::fmt_wrap(
                        "Higher-resolution copies keep your ",
                        &px,
                        "p version. Same-resolution TV duplicates always keep the smaller file.",
                    )
                },
            ),
        ];
        if !hold.is_empty() {
            head.push(div_t("banner warn", hold));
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
                    ("held", "Kept for now"),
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
            let (filter, pair, query, order, mode) = (
                show.get(),
                self.pair_filter.get(),
                search.get().trim().to_lowercase(),
                sort.get(),
                group_view.get(),
            );
            self.report.with(|data| {
                let rows = listed(arr_field(data, &["files"]), &filter, &pair, &query, &order);
                if rows.is_empty() {
                    return crate::components::dom::el2(
                        "flex wrap",
                        crate::components::dom::span_s(
                            "field-hint",
                            "No files match these filters.",
                        ),
                        btn("btn sm", "Reset filters", move || {
                            self.show.set("all".into());
                            self.pair_filter.set(String::new());
                            self.search.set(String::new());
                        }),
                    );
                }
                let ids: BTreeSet<_> = rows
                    .iter()
                    .filter(|r| b_field(r, &["ready"]))
                    .map(|r| s_field(r, &["id"]).to_string())
                    .collect();
                let mut body = vec![];
                if !ids.is_empty() {
                    body.push(self.selection_bar(ids));
                }
                if filter == "held" {
                    body.push(reason_list(&rows));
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
                    "btn danger",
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
        let key_body = show_key.clone();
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
                crate::api::fmt_suf(&group.held_count, " kept"),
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
        let _ = key_body;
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
        let same_res = is_same_res(row);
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
        let keep_label = if same_res {
            crate::api::sbuf!(
                "Keep smaller · ",
                s_field(keep, &["resolution"]),
                " · ",
                size(keep, "bytes")
            )
        } else {
            crate::api::sbuf!(
                "Keep ",
                s_field(keep, &["resolution"]),
                " · ",
                size(keep, "bytes")
            )
        };
        article(
            "storage-entry",
            vec![crate::components::dom::el3(
                "storage-line",
                crate::components::dom::el2(
                    "sensitive-text",
                    heading,
                    div_t("field-hint", s_field(row, &["path"]).to_string()),
                ),
                crate::components::dom::el2(
                    "",
                    strong_t(crate::api::sbuf!(
                        "Delete ",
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
                        crate::components::dom::span_s("badge warn", "Kept for now")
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
                    Ok(v) if v["torrents"].is_array() && v["skipped"].is_array() => {
                        self.plan.set(v)
                    }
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
        let digest = self
            .plan
            .with_untracked(|p| s_field(p, &["review_digest"]).to_string());
        if digest.is_empty()
            || !self.confirmed.get_untracked()
            || self.busy.get_untracked()
            || self.app.incognito.get_untracked()
        {
            return;
        }
        self.busy.set(true);
        self.note.set(String::new());
        let selected: Vec<_> = self.selected.get_untracked().into_iter().collect();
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
                        self.close();
                        self.selected.update(BTreeSet::clear);
                        self.job.set(v["job"].clone());
                    }
                    Err(e) if e.status == 409 => {
                        self.note.set(
                            "Something changed since this review. Nothing was deleted. Check the new list."
                                .into(),
                        );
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
                        body.push(crate::components::dom::div_s("dup-note", "Privacy mask is on. Turn it off to check these files before deleting them."));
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
        let count = number(plan, "files");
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
            body.push(strong_t(crate::api::sbuf!(
                files(count),
                " · ",
                size(plan, "bytes"),
                " will be permanently deleted"
            )));
            let own = number(plan, "subtitles");
            if own > 0 {
                let sub_note = if same_res_count == 0 {
                    crate::api::fmt_wrap(
                        "Each ",
                        &px,
                        "p copy has subtitles in the same languages.",
                    )
                } else if target_count == 0 {
                    "Each smaller copy kept has subtitles in the same languages.".to_string()
                } else {
                    "Each copy kept has subtitles in the same languages.".to_string()
                };
                body.push(p_t(
                    "field-hint",
                    crate::api::sbuf!(
                        subtitles(own),
                        " saved for them will be deleted too. ",
                        sub_note
                    ),
                ));
            }
            let keep_note = if same_res_count == 0 {
                crate::api::fmt_wrap("The verified ", &px, "p copies stay.")
            } else if target_count == 0 {
                "The smaller copies stay (matching resolution, duration and audio languages)."
                    .to_string()
            } else {
                crate::api::fmt_wrap(
                    "The verified ",
                    &px,
                    "p copies and smaller same-resolution copies stay.",
                )
            };
            body.push(p_t(
                "field-hint",
                crate::api::fmt_suf(
                    &keep_note,
                    " Monarr checks both files again before each deletion and waits while anything is playing. Snapshots may delay the space you regain.",
                ),
            ));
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
                "Each one has met its seeding goals and has enough other seeders.",
            ));
            body.extend(torrents.iter().map(torrent));
        }
        if !skipped.is_empty() {
            body.push(h3_t(
                "",
                crate::api::fmt_suf(&files(skipped.len()), " will be kept"),
            ));
            body.push(reason_list(&skipped));
        }
        if count == 0 {
            return empty();
        }
        let kept: BTreeSet<_> = skipped.iter().map(|r| s_field(r, &["id"])).collect();
        let paths = self.selected.with_untracked(|s| {
            self.report.with_untracked(|v| {
                listed(arr_field(v, &["files"]), "ready", "", "", "title")
                    .into_iter()
                    .filter(|r| {
                        let id = s_field(r, &["id"]);
                        s.contains(id) && !kept.contains(id)
                    })
                    .flat_map(|r| {
                        let own = arr_field(r, &["subtitles"]).iter();
                        std::iter::once(&r["path"]).chain(own)
                    })
                    .map(|path| div_t("field-hint", path.as_str().unwrap_or_default().to_string()))
                    .collect()
            })
        });
        body.push(details_box(
            "cleanup-details sensitive-text",
            "",
            text_s(crate::api::fmt_pre(
                "Show ",
                &files(count + number(plan, "subtitles")),
            )),
            paths,
        ));
        let ack = if torrents.is_empty() {
            "I understand that these files cannot be restored."
        } else {
            "I understand that these files cannot be restored and that their torrents stop seeding."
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
                        crate::api::fmt_pre("Permanently delete ", &files(count))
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
                files(number(row, "files")),
                " deleted · ",
                size(row, "bytes")
            ),
        ),
    ];
    if !staying.is_empty() {
        body.push(details_box(
            "cleanup-details",
            "",
            text_s(crate::api::sbuf!(
                files(staying.len()),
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
    fn files_can_be_found_filtered_by_pair_and_sorted_without_offering_held_ones() {
        let rows = [
            json!({"id":"a","item_id":"s2","title":"Beta","episode":"S01E02","resolution":"1080p","keep":{"resolution":"720p"},"match_kind":"target","bytes":10,"age_days":5,"ready":true}),
            json!({"id":"b","item_id":"s1","title":"Alpha","episode":"S01E01","resolution":"720p","keep":{"resolution":"720p"},"match_kind":"same_resolution","bytes":30,"age_days":1,"ready":true,"path":"/tv/One"}),
            json!({"id":"c","item_id":"s1","title":"Alpha","episode":"S01E02","resolution":"1080p","keep":{"resolution":"720p"},"match_kind":"target","bytes":90,"age_days":9,"ready":false,"reason":"Seeding"}),
            json!({"id":"d","item_id":"s3","title":"Gamma","resolution":"720p","keep":{"resolution":"720p"},"match_kind":"same_resolution","bytes":1,"ready":false,"reason":"Not verified"}),
            json!({"id":"e","item_id":"s3","title":"Gamma","resolution":"720p","keep":{"resolution":"720p"},"match_kind":"same_resolution","bytes":1,"ready":false,"reason":"Seeding"}),
        ];
        let ids = |show, pair, search, sort| {
            listed(&rows, show, pair, search, sort)
                .iter()
                .map(|r| s_field(r, &["id"]))
                .collect::<String>()
        };
        assert_eq!(ids("ready", "", "", ""), "ba");
        assert_eq!(ids("ready", "720p+720p", "", ""), "b");
        assert_eq!(ids("ready", "1080p→720p", "", ""), "a");
        assert_eq!(ids("ready", "", "", "age"), "ab");
        assert_eq!(ids("all", "", "", "title"), "bcade");
        assert_eq!(ids("all", "", "s01e02", ""), "ca");
        assert_eq!(ids("ready", "", "/tv/one", ""), "b");
        assert_eq!(
            pair_counts(&rows),
            [("720p+720p".into(), 3, 1), ("1080p→720p".into(), 2, 1),]
        );
        assert_eq!(
            reasons(&listed(&rows, "held", "", "", "")),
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
        let all = listed(&rows, "all", "", "", "");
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
    fn progress_never_claims_more_than_the_server_deleted() {
        let mut job = json!({"state":"stopped","files":3,"deleted":1,"freed_bytes":1048576});
        assert_eq!(job_line(&job), "Stopped · 1 of 3 files deleted · 1.00 MiB");
        assert!(!active(&job));
        for state in ["running", "waiting", "stopping"] {
            job["state"] = json!(state);
            assert!(active(&job));
        }
        assert!(!active(&Value::Null));
    }
}
