//! Find, sort and delete originals that a verified copy has replaced. The
//! server reviews one exact list, then works through it without this page.
use super::storage::size;
use crate::api::{
    arr_field, b_field, document_is_visible, fmt_bytes, s_field, spawn_req_res, ApiError,
};
use crate::components::dom::*;
use crate::json_lite::{json, Value};
use crate::state::{AppState, FetchSeq};
use leptos::prelude::*;
use std::collections::{BTreeMap, BTreeSet};

const ENDPOINT: &str = "/api/v1/library/cleanup";
const PAGE_SIZE: usize = 50;

#[derive(Clone, Copy)]
struct Cleanup {
    app: AppState,
    report: RwSignal<Value>,
    job: RwSignal<Value>,
    error: RwSignal<String>,
    show: RwSignal<String>,
    search: RwSignal<String>,
    sort: RwSignal<String>,
    offset: RwSignal<usize>,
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
    format!("{count} {}", if count == 1 { "file" } else { "files" })
}

fn subtitles(count: usize) -> String {
    format!(
        "{count} subtitle {}",
        if count == 1 { "file" } else { "files" }
    )
}

fn number(row: &Value, key: &str) -> usize {
    row[key].as_u64().unwrap_or_default() as usize
}

fn name(row: &Value) -> String {
    ["title", "episode"]
        .iter()
        .map(|k| s_field(row, &[k]))
        .filter(|v| !v.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

fn total(rows: &[&Value]) -> String {
    fmt_bytes(rows.iter().fold(0u64, |sum, r| {
        sum.saturating_add(r["bytes"].as_u64().unwrap_or_default())
    }))
}

fn active(job: &Value) -> bool {
    ["running", "waiting", "stopping"].contains(&s_field(job, &["state"]))
}

fn listed<'a>(rows: &'a [Value], show: &str, search: &str, sort: &str) -> Vec<&'a Value> {
    let mut rows: Vec<_> = rows
        .iter()
        .filter(|r| match show {
            "ready" => b_field(r, &["ready"]),
            "held" => !b_field(r, &["ready"]),
            _ => true,
        })
        .filter(|r| {
            search.is_empty()
                || name(r).to_lowercase().contains(search)
                || s_field(r, &["path"]).to_lowercase().contains(search)
        })
        .collect();
    let title = |r: &Value| (name(r).to_lowercase(), s_field(r, &["id"]).to_string());
    let largest = |key: &str, r: &Value| std::cmp::Reverse(r[key].as_u64().unwrap_or_default());
    match sort {
        "title" => rows.sort_by_cached_key(|r| title(r)),
        "age" => rows.sort_by_cached_key(|r| (largest("age_days", r), title(r))),
        _ => rows.sort_by_cached_key(|r| (largest("bytes", r), title(r))),
    }
    rows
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
    counts.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    counts
}

fn reason_list(rows: &[&Value]) -> AnyView {
    el(
        "cleanup-reasons",
        reasons(rows)
            .into_iter()
            .map(|(reason, n)| {
                el(
                    "",
                    vec![strong_t(files(n)), span_t("sensitive-text", reason)],
                )
            })
            .collect(),
    )
}

fn job_line(job: &Value) -> String {
    let (deleted, count) = (number(job, "deleted"), number(job, "files"));
    let done = format!(
        "{deleted} of {} deleted · {}",
        files(count),
        size(job, "freed_bytes")
    );
    match s_field(job, &["state"]) {
        "waiting" => format!("Paused while something is playing · {done}"),
        "stopping" => format!("Stopping after this file · {done}"),
        "stopped" => format!("Stopped · {done}"),
        "done" => format!("Finished · {done}"),
        _ => format!("Deleting · {done}"),
    }
}

pub(super) fn panel(app: AppState) -> AnyView {
    let this = Cleanup {
        app,
        report: sig_null(),
        job: sig_null(),
        error: sig_str(""),
        show: sig_str("ready"),
        search: sig_str(""),
        sort: sig_str(""),
        offset: RwSignal::new(0),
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
        this.search.track();
        this.sort.track();
        this.offset.set(0);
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
    el(
        "card cleanup-panel",
        vec![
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
                        vec![text("Looking for files with a verified smaller copy…")],
                    );
                }
                this.report.with_untracked(|v| this.finder(v))
            }),
            this.review_dialog(),
        ],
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
                        let ready: BTreeSet<_> = arr_field(&v, &["files"])
                            .iter()
                            .filter(|f| b_field(f, &["ready"]))
                            .map(|f| s_field(f, &["id"]).to_string())
                            .collect();
                        self.selected.update(|s| s.retain(|id| ready.contains(id)));
                        if ready.is_empty() && self.report.with_untracked(Value::is_null) {
                            self.show.set("held".into());
                        }
                        self.job.set(v["job"].clone());
                        self.report.set(v);
                    }
                    Ok(_) => self
                        .error
                        .set("The list of matched files is incomplete.".into()),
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
            let mut body = vec![el(
                "workspace-heading",
                vec![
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
                ],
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
                        format!("Checking {current}. Large files take a few minutes."),
                    ));
                }
                body.push(div_t(
                    "field-hint",
                    "You can leave this page. The server keeps going.".into(),
                ));
            }
            let problems = arr_field(job, &["problems"]);
            if !problems.is_empty() {
                let kept = number(job, "kept");
                body.push(details_box(
                    "cleanup-details",
                    "",
                    text_s(if kept > 0 {
                        format!("{} kept. See why", files(kept))
                    } else {
                        "Why it stopped".into()
                    }),
                    problems
                        .iter()
                        .map(|p| {
                            div_t(
                                "field-hint sensitive-text",
                                format!("{} {}", s_field(p, &["name"]), s_field(p, &["reason"]))
                                    .trim()
                                    .to_string(),
                            )
                        })
                        .collect(),
                ));
            }
            el(
                if running {
                    "banner info cleanup-job"
                } else {
                    "banner cleanup-job"
                },
                vec![el("stack", body)],
            )
        })
    }

    fn finder(self, data: &Value) -> AnyView {
        let px = data["target_resolution"].as_u64().unwrap_or(720);
        let all = arr_field(data, &["files"]);
        let ready = listed(all, "ready", "", "");
        let held = all.len() - ready.len();
        let hold = s_field(data, &["hold"]).to_string();
        let mut head = vec![
            h3_t("", format!("Files replaced by a verified {px}p copy")),
            p_t(
                "field-hint",
                if all.is_empty() {
                    format!("No larger file has a {px}p copy of the same episode yet.")
                } else {
                    format!(
                        "{} can be deleted · {} · {held} kept for now",
                        files(ready.len()),
                        total(&ready)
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
        let (show, search, sort, offset) = (self.show, self.search, self.sort, self.offset);
        head.push(el(
            "library-filters",
            vec![
                input_aria(
                    "search",
                    "sensitive-text",
                    "Title, episode or path",
                    "Search replaced files",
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
                    "Sort replaced files",
                    sort,
                    &[
                        ("", "Largest first"),
                        ("title", "Title A–Z"),
                        ("age", "Oldest first"),
                    ],
                ),
            ],
        ));
        head.push(dyn_v(move || {
            let (filter, query, order) =
                (show.get(), search.get().trim().to_lowercase(), sort.get());
            self.report.with(|data| {
                let rows = listed(arr_field(data, &["files"]), &filter, &query, &order);
                if rows.is_empty() {
                    return div_t("field-hint", "No files match these filters.".into());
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
                let count = rows.len();
                let start = offset.get().min((count - 1) / PAGE_SIZE * PAGE_SIZE);
                let end = (start + PAGE_SIZE).min(count);
                let torrents = arr_field(data, &["torrents"]);
                body.extend(rows[start..end].iter().map(|r| self.row(r, torrents)));
                if count > PAGE_SIZE {
                    body.push(el(
                        "workspace-heading",
                        vec![
                            span_t("field-hint", format!("{}–{end} of {count}", start + 1)),
                            el(
                                "flex",
                                vec![
                                    btn_dis("btn", "Previous".into(), start == 0, move || {
                                        offset.set(start.saturating_sub(PAGE_SIZE))
                                    }),
                                    btn_dis("btn", "Next".into(), end == count, move || {
                                        offset.set(end)
                                    }),
                                ],
                            ),
                        ],
                    ));
                }
                el("stack", body)
            })
        }));
        el("stack", head)
    }

    fn selection_bar(self, shown: BTreeSet<String>) -> AnyView {
        let count = shown.len();
        el(
            "workspace-heading cleanup-bar",
            vec![
                el(
                    "flex wrap",
                    vec![
                        btn_s("btn", format!("Select all {count}"), move || {
                            self.selected.update(|s| s.extend(shown.iter().cloned()))
                        }),
                        btn_dis_fn(
                            "btn",
                            "Clear",
                            Box::new(move || self.selected.with(BTreeSet::is_empty)),
                            "",
                            Box::new(move || self.selected.update(BTreeSet::clear)),
                        ),
                    ],
                ),
                el(
                    "flex wrap",
                    vec![
                        view! {
                            <span role="status">{move || self.selected.with(|s| {
                                self.report.with(|v| {
                                    let rows: Vec<_> = arr_field(v, &["files"]).iter()
                                        .filter(|r| s.contains(s_field(r, &["id"]))).collect();
                                    format!("{} selected · {}", rows.len(), total(&rows))
                                })
                            })}</span>
                        }
                        .into_any(),
                        btn_dis_fn(
                            "btn danger",
                            "Review deletion",
                            Box::new(move || {
                                self.selected.with(BTreeSet::is_empty) || self.job.with(active)
                            }),
                            "",
                            Box::new(move || self.open()),
                        ),
                    ],
                ),
            ],
        )
    }

    fn row(self, row: &Value, torrents: &[Value]) -> AnyView {
        let title = name(row);
        let ready = b_field(row, &["ready"]);
        let heading = if ready {
            let id = s_field(row, &["id"]).to_string();
            let picked = id.clone();
            view! {
                <label class="dup-pick">
                    <input type="checkbox" prop:checked=move || self.selected.with(|s| s.contains(&picked))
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
            Some(seed) => format!("Stops seeding {}", s_field(seed, &["name"])),
            None => "Not in a torrent".into(),
        };
        if ready && own > 0 {
            note = format!("{note} · Also deletes {}", subtitles(own));
        }
        let keep = &row["keep"];
        article(
            "storage-entry",
            vec![el(
                "storage-line",
                vec![
                    el(
                        "sensitive-text",
                        vec![
                            heading,
                            div_t("field-hint", s_field(row, &["path"]).to_string()),
                        ],
                    ),
                    el(
                        "",
                        vec![
                            strong_t(format!(
                                "{} · {}",
                                s_field(row, &["resolution"]),
                                size(row, "bytes")
                            )),
                            div_t(
                                "field-hint",
                                format!(
                                    "Keeps {} · {}",
                                    s_field(keep, &["resolution"]),
                                    size(keep, "bytes")
                                ),
                            ),
                        ],
                    ),
                    el(
                        "",
                        vec![
                            if ready {
                                span_t("badge ok", "Can be deleted".into())
                            } else {
                                span_t("badge warn", "Kept for now".into())
                            },
                            div_t("field-hint sensitive-text", note),
                        ],
                    ),
                ],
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
                        body.push(div_t("dup-note", "Privacy mask is on. Turn it off to check these files before deleting them.".into()));
                        empty()
                    } else {
                        self.plan.with(|plan| self.plan_view(plan, &mut body))
                    };
                    vec![el("modal-body", body), el("modal-foot", vec![foot])].into_any()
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
        let px = number(plan, "target_resolution");
        let torrents = arr_field(plan, &["torrents"]);
        let skipped: Vec<_> = arr_field(plan, &["skipped"]).iter().collect();
        if count == 0 {
            body.push(strong_t("None of these files can be deleted now.".into()));
        } else {
            body.push(strong_t(format!(
                "{} · {} will be permanently deleted",
                files(count),
                size(plan, "bytes")
            )));
            let own = number(plan, "subtitles");
            if own > 0 {
                body.push(p_t(
                    "field-hint",
                    format!(
                        "{} saved for them will be deleted too. Each {px}p copy has subtitles in the same languages.",
                        subtitles(own)
                    ),
                ));
            }
            body.push(p_t("field-hint", format!("The verified {px}p copies stay. Monarr checks both files again before each deletion and waits while anything is playing. Snapshots may delay the space you regain.")));
        }
        if !torrents.is_empty() {
            let word = if torrents.len() == 1 {
                "torrent stops"
            } else {
                "torrents stop"
            };
            body.push(h3_t("", format!("{} {word} seeding", torrents.len())));
            body.push(p_t(
                "field-hint",
                "Each one has met its seeding goals and has enough other seeders.".into(),
            ));
            body.extend(torrents.iter().map(torrent));
        }
        if !skipped.is_empty() {
            body.push(h3_t("", format!("{} will be kept", files(skipped.len()))));
            body.push(reason_list(&skipped));
        }
        if count == 0 {
            return empty();
        }
        let kept: BTreeSet<_> = skipped.iter().map(|r| s_field(r, &["id"])).collect();
        let paths = self.selected.with_untracked(|s| {
            self.report.with_untracked(|v| {
                listed(arr_field(v, &["files"]), "ready", "", "title")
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
            text_s(format!("Show {}", files(count + number(plan, "subtitles")))),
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
                        format!("Permanently delete {}", files(count))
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
            format!(
                "{} · {} deleted · {}",
                s_field(seed, &["tracker_domain"]),
                files(number(row, "files")),
                size(row, "bytes")
            ),
        ),
    ];
    if !staying.is_empty() {
        body.push(details_box(
            "cleanup-details",
            "",
            text_s(format!(
                "{} from this torrent {} in your library without seeding",
                files(staying.len()),
                if staying.len() == 1 { "stays" } else { "stay" }
            )),
            staying
                .iter()
                .map(|f| {
                    div_t(
                        "field-hint sensitive-text",
                        format!("{} · {}", name(f), s_field(f, &["resolution"])),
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
    fn files_can_be_found_and_sorted_without_offering_held_ones() {
        let rows = [
            json!({"id":"a","title":"Beta","episode":"S01E02","bytes":10,"age_days":5,"ready":true}),
            json!({"id":"b","title":"Alpha","episode":"S01E01","bytes":30,"age_days":1,"ready":true,"path":"/tv/One"}),
            json!({"id":"c","title":"Alpha","episode":"S01E02","bytes":90,"age_days":9,"ready":false,"reason":"Seeding"}),
            json!({"id":"d","title":"Gamma","bytes":1,"ready":false,"reason":"Not verified"}),
            json!({"id":"e","title":"Gamma","bytes":1,"ready":false,"reason":"Seeding"}),
        ];
        let ids = |show, search, sort| {
            listed(&rows, show, search, sort)
                .iter()
                .map(|r| s_field(r, &["id"]))
                .collect::<String>()
        };
        assert_eq!(ids("ready", "", ""), "ba");
        assert_eq!(ids("ready", "", "age"), "ab");
        assert_eq!(ids("all", "", "title"), "bcade");
        assert_eq!(ids("all", "s01e02", ""), "ca");
        assert_eq!(ids("ready", "/tv/one", ""), "b");
        assert_eq!(
            reasons(&listed(&rows, "held", "", "")),
            [("Seeding".into(), 2), ("Not verified".into(), 1)]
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
