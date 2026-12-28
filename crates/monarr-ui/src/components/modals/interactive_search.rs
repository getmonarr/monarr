use super::*;
use crate::api::format_indexer_badge;
use std::sync::Arc;

#[derive(Clone, Copy)]
struct Search {
    app: AppState,
    item: StoredValue<String>,
    node: StoredValue<Option<String>>,
    query: RwSignal<String>,
    submitted: RwSignal<Option<String>>,
    changed: Memo<bool>,
    source: RwSignal<String>,
    loading: RwSignal<bool>,
    report: RwSignal<Arc<Value>>,
    requests: FetchSeq,
    youtube_target: YouTubeTarget,
    downloading: RwSignal<bool>,
}

impl Search {
    fn endpoint(self, path: &str) -> String {
        crate::api::fmt_wrap(
            "/api/v1/library/",
            &url_encode(&self.item.get_value()),
            path,
        )
    }

    fn run(self, standalone: bool) {
        if self.loading.get_untracked() {
            return;
        }
        let (source, query) = if standalone {
            ("special_title".to_string(), String::new())
        } else {
            (self.source.get_untracked(), self.query.get_untracked())
        };
        let mut payload = isearch_payload(query.trim(), self.node.get_value(), source == "youtube");
        let uses_youtube = matches!(source.as_str(), "youtube" | "both");
        payload["source"] = json!(source);
        let token = self.requests.next();
        // A standalone lookup uses the special's title, independent of the optional terms.
        self.submitted
            .set((!standalone).then(|| query.trim().to_owned()));
        self.loading.set(true);
        self.report.set(Arc::new(Value::Null));
        spawn_req_res(
            "POST",
            self.endpoint("/interactive-search"),
            Some(payload),
            Box::new(move |response| {
                if self.requests.is_current(token) {
                    // A lookup can populate the open title's channel even when no videos match.
                    if uses_youtube
                        && response.is_ok()
                        && self.app.detail_target.with_untracked(|target| {
                            target
                                .as_ref()
                                .is_some_and(|t| t.item_id == self.item.get_value())
                        })
                    {
                        self.app.detail_target.notify();
                    }
                    let mut data = response.unwrap_or_else(|e| {
                        let retryable = matches!(e.status, 0 | 408 | 500..=599);
                        json!({"failure":e.to_string(), "retryable":retryable, "standalone":standalone})
                    });
                    if let Some(obj) = data.as_object_mut() {
                        obj.insert("checked_local".into(), json!(super::search_time()));
                    }
                    self.report.set(Arc::new(data));
                    self.loading.set(false);
                }
            }),
        );
    }

    fn change_source(self, source: String) {
        self.requests.invalidate();
        self.submitted.set(None);
        self.source.set(source);
        self.loading.set(false);
        self.report.set(Arc::new(Value::Null));
    }
}

fn terms_changed(submitted: RwSignal<Option<String>>, query: RwSignal<String>) -> Memo<bool> {
    Memo::new(move |_| {
        submitted.with(|terms| {
            terms
                .as_deref()
                .is_some_and(|old| query.with(|now| now.trim() != old))
        })
    })
}

pub(super) fn modal(app: AppState) -> AnyView {
    // A fresh owner per target keeps late responses and drafts out of the next search.
    dom::dyn_v(move || {
        let Some(target) = app.isearch_target.get() else {
            return dom::empty();
        };
        let prefer_youtube = target.prefer_youtube;
        let submitted = RwSignal::new(None);
        let query = dom::sig_str(
            if target.node_id.is_none() && target.title != target.query {
                &target.query
            } else {
                ""
            },
        );
        let search = Search {
            app,
            item: StoredValue::new(target.item_id),
            node: StoredValue::new(target.node_id.clone()),
            query,
            submitted,
            changed: terms_changed(submitted, query),
            source: dom::sig_str(if prefer_youtube {
                "youtube"
            } else {
                "releases"
            }),
            loading: dom::sig_bool(false),
            report: RwSignal::new(Arc::new(Value::Null)),
            requests: FetchSeq::new(),
            youtube_target: target.youtube_target,
            downloading: dom::sig_bool(false),
        };

        let terms = dom::input_aria(
            "search",
            "sensitive-text",
            "Add search terms (optional)",
            "Search terms (optional)",
            search.query,
            Some(Box::new(move || search.run(false))),
        );
        let sources = dom::select_ex(
            "search-provider",
            "",
            "Search source",
            Box::new(move || search.source.get()),
            Box::new(move |s| search.change_source(s)),
            Box::new(move || {
                let feeds = app.module_active("media-feeds");
                let mut options = vec![("releases".into(), "Torrent / Usenet".into())];
                if feeds || prefer_youtube {
                    options.push(("youtube".into(), "YouTube only".into()));
                }
                if feeds {
                    options.push(("both".into(), "Both sources".into()));
                }
                options
            }),
        );
        let submit = dom::btn_icon_dis(
            "btn primary",
            IconKind::Search,
            16,
            Box::new(move || {
                if search.loading.get() {
                    "Searching…"
                } else {
                    "Search"
                }
                .into()
            }),
            Box::new(move || search.loading.get()),
            Box::new(move || search.run(false)),
        );
        let mut controls = vec![terms, sources, submit];
        if target.special_episode {
            controls.push(dom::show_if(
                move || search.source.get() != "youtube",
                move || k::btn_dis(
                    "btn sm", "Check standalone listings",
                    Box::new(move || search.loading.get()),
                    "Search movie indexers by the special’s title, ignoring extra terms. Review only.",
                    Box::new(move || search.run(true)),
                )
            ));
        }

        let heading = view! {
            <h3>
                <span>"Interactive Search"</span>
                {dom::icon(IconKind::ChevronRight, 16)}
                <span class="sensitive-text">{target.title}</span>
            </h3>
        }
        .into_any();
        let close = dom::btn_kids(
            "btn icon-btn ghost",
            "Close".into(),
            "Close".into(),
            Box::new(move || app.isearch_target.set(None)),
            vec![dom::icon(IconKind::Close, 18)],
        );
        modal_shell(
            "backdrop search-backdrop",
            "modal-card isearch",
            "Interactive Search",
            Box::new(move || app.isearch_target.set(None)),
            vec![heading, close],
            vec![
                k::div("isearch-form", controls),
                dom::show_if(
                    move || !search.loading.get() && search.changed.get(),
                    move || {
                        div_role(
                            "isearch-note flex wrap",
                            "status",
                            vec![
                                dom::text("Terms changed. Search again to update results."),
                                dom::btn("btn sm", "Restore terms", move || {
                                    if let Some(terms) = search.submitted.get_untracked() {
                                        search.query.set(terms);
                                    }
                                }),
                            ],
                        )
                    },
                ),
                div_role(
                    "sr-only",
                    "status",
                    vec![dom::span_dyn(
                        "",
                        Box::new(move || {
                            let rep = search.report.get();
                            if rep.is_null() || rep["failure"].is_string() || search.changed.get() {
                                return String::new();
                            }
                            if rep["source"].as_str() == Some("special_title") {
                                return format!(
                                    "Standalone listings found, {}",
                                    arr_field(&rep, &["possible"]).len()
                                );
                            }
                            let rows = release_rows(&rep);
                            format!(
                                "Releases found, {}. Approved, {}. YouTube videos, {}.",
                                rows.len(),
                                rows.iter()
                                    .filter(|r| decision(r) == Decision::Approved)
                                    .count(),
                                rep["youtube_candidates"].as_array().map_or(0, Vec::len)
                            )
                        }),
                    )],
                ),
                dom::dyn_v(move || {
                    if search.loading.get() {
                        return div_role(
                            "isearch-note",
                            "status",
                            vec![dom::text("Searching for matches…")],
                        );
                    }
                    let rep = search.report.get();
                    if rep.is_null() {
                        let hint = match search.source.get().as_str() {
                            "youtube" if search.youtube_target == YouTubeTarget::Series => "Browse official YouTube videos. To download an episode, search from its row.",
                            "youtube" => "Search official channels. Choose a video to download it.",
                            "both" => "Search indexers and official YouTube channels. Indexer searches use your allowance.",
                            _ => "Search uses your indexer allowance. Nothing downloads until you choose a release.",
                        };
                        return dom::div_t("isearch-note", hint.into());
                    }
                    if let Some(message) = rep["failure"].as_str() {
                        let standalone = b_field(&rep, &["standalone"]);
                        let retry_after = parse_retry_after_secs(message);
                        let mut notices = if let Some(seconds) = retry_after {
                            vec![rate_limit_warning(
                                search,
                                "Search delayed".into(),
                                seconds,
                                standalone,
                            )]
                        } else {
                            vec![warning(format!("Search failed. {message}"))]
                        };
                        if b_field(&rep, &["retryable"]) && retry_after.is_none() {
                            notices.push(dom::el(
                                "isearch-note",
                                vec![dom::btn("btn sm", "Retry search", move || {
                                    search.run(standalone)
                                })],
                            ));
                        }
                        return search_scroll(search, notices);
                    }
                    results(search, rep)
                }),
            ],
            None,
        )
    })
}

// Hide old actions together, including channel and override actions. Keeping the
// mounted rows preserves their queued state when the original terms are restored.
fn search_scroll(search: Search, body: Vec<AnyView>) -> AnyView {
    view! { <div class="isearch-scroll" hidden=move || search.changed.get()>{body}</div> }
        .into_any()
}

fn warning(text: String) -> AnyView {
    div_role(
        "banner warn sensitive-text",
        "alert",
        vec![dom::text_s(text)],
    )
}

fn format_provider_error_label(id: &str) -> String {
    if id.eq_ignore_ascii_case("policy") {
        "Search policy".to_string()
    } else {
        format_indexer_badge(id, "", "").0
    }
}

fn parse_retry_after_secs(msg: &str) -> Option<u64> {
    let lower = msg.to_ascii_lowercase();
    for marker in ["retry in ", "retry after "] {
        let Some(rest) = lower.split(marker).nth(1) else {
            continue;
        };
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            continue;
        }
        let Ok(value) = digits.parse::<u64>() else {
            continue;
        };
        let unit = rest[digits.len()..].trim_start();
        if unit.starts_with("ms") {
            return Some(value.div_ceil(1000).max(1));
        }
        if unit.starts_with('s') {
            return Some(value.max(1));
        }
    }
    None
}

fn format_provider_error_message(msg: &str, remaining_secs: Option<u64>) -> String {
    match remaining_secs {
        Some(0) => "You can retry now.".to_string(),
        Some(s) => crate::api::fmt_wrap("Try again in ", &s, "s."),
        None => msg.to_string(),
    }
}

fn rate_limit_warning(
    search: Search,
    label: String,
    initial_secs: u64,
    standalone: bool,
) -> AnyView {
    let secs = RwSignal::new(initial_secs);
    if initial_secs > 0 {
        if let Ok(timer) = set_interval_with_handle(
            move || {
                if let Some(remaining) = secs.try_get_untracked().filter(|&s| s > 0) {
                    secs.set(remaining - 1);
                }
            },
            std::time::Duration::from_secs(1),
        ) {
            on_cleanup(move || timer.clear());
        }
    }
    let text = dom::span_dyn(
        "",
        Box::new(move || {
            let mut out = String::with_capacity(label.len() + 40);
            out.push_str(&label);
            out.push_str(" · ");
            out.push_str(&format_provider_error_message("", Some(secs.get())));
            out
        }),
    );
    let retry_btn = dom::btn_dis_fn(
        "btn sm",
        "Retry search",
        Box::new(move || search.loading.get() || secs.get() != 0),
        "Retry this search once the rate limit clears.",
        Box::new(move || search.run(standalone)),
    );
    // Do not announce a new alert on every tick.
    dom::el(
        "banner warn sensitive-text flex wrap",
        vec![text, retry_btn],
    )
}

fn release_rows(report: &Value) -> &[Value] {
    arr_field(report, &["results", "candidates", "releases"])
}

fn initial_filter(youtube: bool, total: usize, approved: usize, videos: usize) -> &'static str {
    if youtube || (total == 0 && videos > 0) {
        "youtube"
    } else if approved > 0 && approved < total {
        "approved"
    } else {
        "all"
    }
}

fn no_indexers(app: AppState) -> AnyView {
    if !app.auth.with_untracked(|user| user.is_admin) {
        return warning(
            "No indexers are enabled. Ask an administrator to enable a search source.".into(),
        );
    }
    div_role(
        "banner warn flex wrap",
        "status",
        vec![
            dom::text("No indexers are enabled."),
            // Preserve the search and any unsaved edits in the title drawer.
            dom::ext_link(
                "btn sm",
                crate::state::Route::Settings(crate::state::SettingsTab::Indexers).to_path(),
                "Open search sources in a new tab",
            ),
        ],
    )
}

fn results(search: Search, report: Arc<Value>) -> AnyView {
    let rows = release_rows(&report);
    let videos = report["youtube_candidates"].as_array().map_or(0, Vec::len);
    let standalone = report["source"].as_str() == Some("special_title");
    let youtube = report["source"].as_str() == Some("youtube");
    let both = !standalone && search.source.get_untracked() == "both";
    let mut notices = Vec::new();
    let mut stats = Vec::new();
    let indexers = report["queried_indexers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|id| format_indexer_badge(id, "", "").0)
        .collect::<Vec<_>>();
    let names = indexers.join(", ");
    let disabled = !youtube
        && indexers.is_empty()
        && rows.is_empty()
        && report["active_indexer_count"].as_u64() == Some(0);
    if disabled {
        notices.push(no_indexers(search.app));
    }
    if names.len() > 36 {
        stats.push(format!("{} indexers", indexers.len()));
    } else if !indexers.is_empty() {
        stats.push(names.clone());
    } else if !youtube {
        match report["active_indexer_count"].as_u64() {
            Some(n) if n > 0 => stats.push(format!(
                "{n} active indexer{}",
                if n == 1 { "" } else { "s" }
            )),
            _ => {}
        }
    }
    if let Some(time) = report["checked_local"].as_str() {
        stats.push(format!("Checked at {time}"));
    }
    if let Some(errors) = report["errors"].as_object() {
        for (name, msg) in errors.iter() {
            if let Some(message) = msg.as_str() {
                let label = format_provider_error_label(name);
                if let Some(retry_secs) = parse_retry_after_secs(message) {
                    notices.push(rate_limit_warning(search, label, retry_secs, standalone));
                } else {
                    notices.push(warning(format!(
                        "{label} · {}",
                        format_provider_error_message(message, None)
                    )));
                }
            }
        }
    }
    let incomplete = !notices.is_empty();
    if notices.len() > 1 && !disabled {
        let n = notices.len();
        notices = vec![dom::details_box_open(
            "isearch-note",
            "",
            rows.is_empty() && videos == 0 && arr_field(&report, &["possible"]).is_empty(),
            dom::text_s(format!(
                "{n} source issues · Check details and retry options"
            )),
            notices,
        )];
    }
    if names.len() > 36 {
        notices.push(dom::details_box(
            "isearch-note",
            "",
            dom::text("Searched indexers"),
            vec![dom::div_t("sensitive-text", names)],
        ));
    }
    let mut tools = Vec::new();
    let approved = rows
        .iter()
        .filter(|r| decision(r) == Decision::Approved)
        .count();
    let mode = dom::sig_str(initial_filter(youtube, rows.len(), approved, videos));
    let sort = dom::sig_str("rank");
    if !rows.is_empty() {
        let mut filters = vec![
            filter(mode, "all", "All releases", rows.len()),
            filter(mode, "approved", "Approved", approved),
            filter(mode, "skipped", "Skipped", rows.len() - approved),
        ];
        if both || videos > 0 {
            filters.push(filter(mode, "youtube", "YouTube", videos));
        }
        tools.push(dom::el_role(
            "isearch-filters",
            "group",
            "Filter results".into(),
            false,
            filters,
        ));
    }
    if !stats.is_empty() {
        tools.push(k::span("isearch-stats sensitive-text", stats.join(" · ")));
    }
    if !rows.is_empty() {
        tools.push(dom::show_if(
            move || mode.get() != "youtube",
            move || {
                dom::select_static(
                    "isearch-sort",
                    "Sort releases",
                    sort,
                    &[
                        ("rank", "Search order"),
                        ("score", "Highest score"),
                        ("size", "Smallest size"),
                        ("largest", "Largest size"),
                        ("seeders", "Most seeders"),
                    ],
                )
            },
        ));
    }
    let mut body = Vec::new();
    if !tools.is_empty() {
        body.push(
            view! {
                <div class="isearch-tools" hidden=move || search.changed.get()>{tools}</div>
            }
            .into_any(),
        );
    }
    if standalone {
        if !incomplete || !arr_field(&report, &["possible"]).is_empty() {
            notices.extend(standalone_listings(&report));
        }
    } else {
        if rows.is_empty() && !youtube && !incomplete {
            let hint = if videos > 0 {
                "No releases matched. Showing YouTube matches."
            } else if both {
                "No releases or YouTube videos matched. Try different search terms."
            } else {
                "No releases matched. Try different search terms."
            };
            notices.push(dom::div_t("isearch-note", hint.to_owned()));
        }
        if !rows.is_empty() && approved == 0 {
            notices.push(dom::show_if(
                move || mode.with(|m| m == "all" || m == "skipped"),
                move || {
                    dom::div_s(
                        "isearch-note",
                        "No release met your rules. Open a release to see why.",
                    )
                },
            ));
        }
        // Queue state belongs to the response, so changing sort or filter cannot enable a second grab.
        let jobs = StoredValue::new(
            (0..rows.len() + videos)
                .map(|_| Job::new())
                .collect::<Vec<_>>(),
        );
        k::effect(Box::new(move || {
            mode.track();
            sort.track();
            if let Some(scroll) = crate::api::window()
                .document()
                .and_then(|d| d.query_selector(".isearch-scroll").ok().flatten())
            {
                scroll.set_scroll_top(0);
            }
        }));
        notices.push(dom::dyn_v(move || {
            let selected = mode.get();
            let rows = release_rows(&report);
            jobs.with_value(|jobs| {
                if selected == "youtube" {
                    return youtube_results(search, &report, &jobs[rows.len()..]);
                }
                if rows.is_empty() {
                    return dom::empty();
                }
                let mut shown = rows
                    .iter()
                    .zip(jobs)
                    .filter(|(row, _)| {
                        selected == "all"
                            || (decision(row) == Decision::Approved) == (selected == "approved")
                    })
                    .collect::<Vec<_>>();
                if shown.is_empty() {
                    let note = if selected == "approved" {
                        "No releases met your rules. Select Skipped to review the reasons."
                    } else {
                        "All releases met your rules."
                    };
                    return div_role("isearch-note", "status", vec![dom::text(note)]);
                }
                let order = sort.get();
                if order != "rank" {
                    crate::api::sort_slice_by_key(&mut shown, |(row, _)| sort_key(row, &order));
                }
                let tv = report["item"]["kind"].as_str() == Some("tv");
                dom::table_wrap(
                    &[
                        "Release", "Quality", "Score", "Size", "Seeders", "Decision", "Action",
                    ],
                    "isearch-table",
                    shown
                        .into_iter()
                        .map(|(row, job)| release_row(search, row, tv, *job))
                        .collect(),
                )
            })
        }));
    }
    body.push(search_scroll(search, notices));
    body.into_any()
}

fn filter(mode: RwSignal<String>, key: &'static str, label: &'static str, count: usize) -> AnyView {
    view! {
        <button type="button" aria-pressed=move || if mode.get() == key { "true" } else { "false" }
            on:click=move |_| mode.set(key.into())>
            {label}<span>{count}</span>
        </button>
    }
    .into_any()
}

fn standalone_listings(rep: &Value) -> Vec<AnyView> {
    let possible = arr_field(rep, &["possible"]);
    if possible.is_empty() {
        return vec![dom::div_s(
            "isearch-note",
            "No standalone listings matched. Use Search to check TV releases for this special.",
        )];
    }
    let mut lines = vec![dom::div_t(
        "isearch-note sensitive-text",
        format!(
            "{} standalone matches for “{}” {}{}. Review only. Nothing was queued.",
            possible.len(),
            s_field(rep, &["query"]),
            rep["year"]
                .as_i64()
                .map(|y| y.to_string())
                .unwrap_or_else(|| s_field(rep, &["year"]).to_owned()),
            rep["runtime"]
                .as_u64()
                .map(|n| format!(" · {n} min"))
                .unwrap_or_default()
        ),
    )];
    for candidate in possible {
        lines.push(dom::div_t(
            "isearch-video sensitive-text",
            format!(
                "{} · {} · {}",
                s_field(candidate, &["title"]),
                s_field(candidate, &["indexer"]),
                fmt_bytes(i_field(candidate, &["size_bytes"]).max(0) as u64)
            ),
        ));
    }
    lines
}

#[derive(PartialEq, Eq, Debug, Clone, Copy)]
enum Decision {
    Approved,
    Review,
    Blocked,
}

fn decision(row: &Value) -> Decision {
    // Use one verdict for the visible decision, counts, filter and permitted action.
    let rejected = b_field(row, &["rejected"])
        || b_field(row, &["temporarily_rejected"])
        || !arr_field(row, &["rejections"]).is_empty();
    if !rejected
        && row["approved"]
            .as_bool()
            .unwrap_or(row["rejected"].as_bool() == Some(false))
    {
        Decision::Approved
    } else if b_field(row, &["can_override"]) {
        Decision::Review
    } else {
        Decision::Blocked
    }
}

fn candidate(row: &Value) -> &Value {
    row.get("candidate").unwrap_or(row)
}

fn score(row: &Value) -> Option<i64> {
    opt_i_field(row, &["custom_format_score", "score"])
}

fn size(row: &Value) -> Option<i64> {
    opt_i_field(candidate(row), &["size_bytes", "size"]).filter(|n| *n >= 0)
}

fn seeders(row: &Value) -> Option<i64> {
    opt_i_field(candidate(row), &["seeders"]).filter(|n| *n >= 0)
}

// Stable sort preserves the server's ranking on ties. Missing data sorts last, even below zero.
fn sort_key(row: &Value, order: &str) -> (bool, i64) {
    let metric = match order {
        "score" => score(row),
        "seeders" => seeders(row),
        _ => size(row),
    };
    let n = metric.unwrap_or_default();
    (
        metric.is_none(),
        if order == "size" {
            n
        } else {
            n.saturating_neg()
        },
    )
}

fn metadata<'a>(row: &'a Value, keys: &[&str]) -> &'a str {
    let value = s_field(candidate(row), keys);
    if value.is_empty() {
        s_field(row, keys)
    } else {
        value
    }
}

fn release_summary(
    row: &Value,
    title: String,
    reasons: &[String],
    tv: bool,
    verdict: Decision,
) -> AnyView {
    let id = metadata(row, &["indexer_id"]);
    let name = metadata(row, &["indexer_name", "indexer"]);
    let source = format_indexer_badge(id, "", "").0;
    let short = if name.is_empty() || (!id.is_empty() && source != id) {
        &source
    } else {
        name
    };
    let mut info = vec![short.to_owned()];
    let covered = arr_field(row, &["target_node_ids"]).len();
    if tv && covered > 1 {
        info.push(format!("{covered} episodes"));
    }
    if b_field(candidate(row), &["is_freeleech"]) {
        info.push("Freeleech".into());
    }
    if let Some(first) = reasons.first() {
        info.push(if reasons.len() > 1 {
            format!("{first} · +{} more", reasons.len() - 1)
        } else {
            first.to_owned()
        });
    } else if verdict != Decision::Approved {
        info.push("No reason supplied. Review the release rules before proceeding.".into());
    }

    let mut detail = vec![];
    let protocol = metadata(row, &["protocol"]);
    let full = if name.is_empty() { short } else { name };
    detail.push(dom::div_t(
        "isearch-origin",
        if protocol.is_empty() {
            full.to_owned()
        } else {
            format!("{full} · {protocol}")
        },
    ));
    let mut messages = Vec::new();
    for entry in arr_field(row, &["rejections"]) {
        let message = s_field(entry, &["message"]).trim();
        if !message.is_empty()
            && !messages.contains(&message)
            && !reasons.iter().any(|s| s == message)
        {
            messages.push(message);
        }
    }
    if reasons.len() > 1 {
        detail.extend(reasons.iter().map(|r| dom::div_t("", r.clone())));
    }
    detail.extend(messages.into_iter().map(|s| dom::div_t("", s.to_owned())));
    let formats = arr_field(row, &["matched_custom_formats"])
        .iter()
        .filter_map(|pair| {
            let fields = pair.as_array()?;
            Some(format!(
                "{} {:+}",
                fields.first()?.as_str()?,
                fields.get(1)?.as_i64()?
            ))
        })
        .collect::<Vec<_>>();
    if !formats.is_empty() {
        detail.push(dom::div_t(
            "isearch-formats",
            format!("Custom formats · {}", formats.join(" · ")),
        ));
    }
    if verdict == Decision::Blocked {
        detail.push(dom::div_t("", "These rules cannot be overridden.".into()));
    }
    dom::details_box(
        "isearch-release",
        "",
        k::div(
            "sensitive-text",
            vec![
                dom::div_t("isearch-name", title),
                dom::div_t("isearch-info", info.join(" · ")),
            ],
        ),
        vec![k::div("isearch-detail sensitive-text", detail)],
    )
}

fn release_row(search: Search, row: &Value, tv: bool, job: Job) -> AnyView {
    let verdict = decision(row);
    let title = metadata(row, &["title", "release_title"]);
    let title = if title.is_empty() {
        "Untitled release"
    } else {
        title
    };
    let reasons = search_reasons::reasons(row);
    let release = release_summary(row, title.to_owned(), &reasons, tv, verdict);
    let quality = s_field(row, &["quality_label", "quality_name", "quality"]);
    let quality = if quality.is_empty() {
        "Unknown"
    } else {
        quality
    };
    let value = |n: Option<i64>| n.map(|v| v.to_string()).unwrap_or_else(|| "—".into());
    let bytes = size(row)
        .map(|n| fmt_bytes(n as u64))
        .unwrap_or_else(|| "—".into());
    let status = if verdict == Decision::Approved {
        dom::status_badge("ok", "Approved".into())
    } else if b_field(row, &["temporarily_rejected"]) {
        dom::badge_icon("", "Delayed".into(), IconKind::Clock)
    } else {
        dom::badge_icon("", "Skipped".into(), IconKind::Alert)
    };
    let action = if verdict == Decision::Blocked {
        dom::span_kids(
            "isearch-locked",
            vec![dom::icon(IconKind::Lock, 13), dom::text("Locked")],
        )
    } else {
        let mut grab = json!({
            "candidate": candidate(row),
            "node_ids": arr_field(row, &["target_node_ids"]),
            "search_node_id": search.node.get_value(),
            "force": verdict == Decision::Review
        });
        if let Some(revision) = row.get("policy_revision") {
            grab["policy_revision"] = revision.clone();
        }
        let endpoint = search.endpoint("/grab");
        if verdict == Decision::Approved {
            job.button(search, endpoint, grab, false)
        } else {
            let title = title.to_owned();
            let mut summary =
                "This sends the release to your download client now and bypasses the listed rules."
                    .to_owned();
            let covered = arr_field(row, &["target_node_ids"]).len();
            if tv && covered > 1 {
                summary.push_str(&format!(" This release targets {covered} episodes."));
            }
            if !reasons.is_empty() {
                summary.push(' ');
                summary.push_str(&reasons.join(" · "));
            }
            k::btn(
                "btn sm warning",
                "Override…",
                Box::new(move || {
                    if search.changed.get_untracked() {
                        return;
                    }
                    search.app.danger_confirm.set(Some(DangerConfirmReq {
                        title: "Override release rules?".into(),
                        subtitle: title.clone(),
                        blast_summary: summary.clone(),
                        confirm_label: "Override and download".into(),
                        ack_label: Some(
                            "I reviewed the skipped rules and want to download this release."
                                .into(),
                        ),
                        endpoint: endpoint.clone(),
                        method: "POST".into(),
                        payload: grab.clone(),
                        on_done_msg: "Release sent to your download client".into(),
                    }));
                }),
            )
        }
    };
    dom::tr_cells(vec![
        dom::td_v("isearch-title", release),
        dom::td_t("isearch-quality", quality.into()),
        dom::td_t("isearch-score", value(score(row))),
        dom::td_t("isearch-size sensitive-text", bytes),
        dom::td_t("isearch-seeders sensitive-text", value(seeders(row))),
        dom::td_v("isearch-decision", status),
        dom::td_v("isearch-action", action),
    ])
}

#[derive(Clone, Copy)]
struct Job {
    busy: RwSignal<bool>,
    queued: RwSignal<bool>,
}

impl Job {
    fn new() -> Self {
        Self {
            busy: dom::sig_bool(false),
            queued: dom::sig_bool(false),
        }
    }

    fn button(self, search: Search, endpoint: String, grab: Value, youtube: bool) -> AnyView {
        let episode = youtube && search.youtube_target == YouTubeTarget::Episode;
        let app = search.app;
        let disabled =
            move || self.busy.get() || self.queued.get() || (youtube && search.downloading.get());
        dom::btn_dyn(
            || "btn sm primary",
            disabled,
            move || {
                if self.queued.get() {
                    if episode {
                        "Downloaded"
                    } else {
                        "Queued"
                    }
                } else if self.busy.get() {
                    if episode {
                        "Downloading…"
                    } else {
                        "Queuing…"
                    }
                } else if episode {
                    "Download episode"
                } else if youtube {
                    "Download from YouTube"
                } else {
                    "Download now"
                }
                .into()
            },
            move || {
                if search.changed.get_untracked() || untrack(disabled) {
                    return;
                }
                if youtube {
                    search.downloading.set(true);
                }
                self.busy.set(true);
                let report = search.report.get_untracked();
                spawn_req_res(
                    "POST",
                    endpoint.clone(),
                    Some(grab.clone()),
                    Box::new(move |res| {
                        let _ = self.busy.try_set(false);
                        if youtube {
                            let _ = search.downloading.try_set(false);
                        }
                        if let Err(e) = res {
                            app.toast(
                                "danger",
                                crate::api::sbuf!(
                                    "Download unconfirmed. Check Transfers before retrying. ",
                                    e
                                ),
                            );
                            return;
                        }
                        let _ = self.queued.try_set(true);
                        if episode {
                            // A slow episode download must not close a newer search.
                            if search
                                .report
                                .try_get_untracked()
                                .is_some_and(|r| Arc::ptr_eq(&r, &report))
                            {
                                app.isearch_target.set(None);
                            }
                            app.toast("ok", "Episode downloaded to library");
                        } else if youtube {
                            app.toast("ok", "Queued for YouTube download");
                        } else {
                            app.toast("ok", "Release sent to your download client");
                        }
                        if youtube {
                            app.trigger_refresh();
                        }
                    }),
                );
            },
        )
    }
}

fn youtube_results(search: Search, rep: &Value, jobs: &[Job]) -> AnyView {
    let videos = arr_field(rep, &["youtube_candidates"]);
    if videos.is_empty() && rep["errors"]["YouTube"].is_string() {
        return dom::empty();
    }
    let query = s_field(rep, &["query"]);
    let mut items = vec![dom::div_t(
        "isearch-note sensitive-text",
        if query.is_empty() {
            "Official YouTube channels".into()
        } else {
            format!("Official YouTube channels · {query}")
        },
    )];
    if videos.is_empty() {
        items.push(dom::div_t(
            "isearch-note",
            "No matches from the official channels. Try different search terms.".into(),
        ));
    }
    if !videos.is_empty() && search.youtube_target == YouTubeTarget::Series {
        items.push(dom::div_t(
            "isearch-note",
            "To download a video for a specific episode, use Search on that episode’s row.".into(),
        ));
    }
    for (video, job) in videos.iter().zip(jobs) {
        let title = s_field(video, &["title"]);
        let channel = s_field(video, &["channel"]);
        let seconds = i_field(video, &["duration_secs"]);
        let mut info = vec![channel.to_owned(), channels::facts(video)];
        if seconds > 0 {
            info.push(fmt_duration(seconds));
        }
        info.retain(|s| !s.is_empty());
        let sub = info.join(" · ");
        let thumb = s_field(video, &["thumbnail_url"]);
        let thumb = if thumb.is_empty() {
            k::div(
                "poster-fallback yt-search-thumb",
                vec![dom::icon(IconKind::Youtube, 26)],
            )
        } else {
            dom::img(
                "yt-search-thumb sensitive-text",
                thumb.to_owned(),
                String::new(),
                true,
            )
        };
        let mut content = vec![
            thumb,
            k::div(
                "sensitive-text",
                vec![k::strong(title.to_owned()), dom::div_t("field-hint", sub)],
            ),
        ];
        if let Some((path, payload)) = youtube_grab_request(
            search.youtube_target,
            &search.item.get_value(),
            search.node.get_value().as_deref(),
            video,
        ) {
            content.push(job.button(search, path.to_owned(), payload, true));
        }
        if search.youtube_target == YouTubeTarget::Video {
            content.push(search_channel_button(search.app, video));
        }
        items.push(k::div("isearch-video", content));
    }
    items.into_any()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_terms_hide_old_results_until_restored() {
        Owner::new().with(|| {
            let submitted = RwSignal::new(None);
            let query = RwSignal::new("  pilot  ".to_owned());
            let changed = terms_changed(submitted, query);
            assert!(!changed.get_untracked());
            submitted.set(Some("pilot".to_owned()));
            assert!(!changed.get_untracked());
            query.set("finale".to_owned());
            assert!(changed.get_untracked());
            query.set("pilot".to_owned());
            assert!(!changed.get_untracked());
            submitted.set(Some(String::new()));
            assert!(changed.get_untracked());
            submitted.set(None);
            assert!(!changed.get_untracked());
        });
    }

    #[test]
    fn mixed_search_prioritizes_approved_without_hiding_skipped_only_results() {
        assert_eq!(initial_filter(false, 30, 2, 0), "approved");
        assert_eq!(initial_filter(false, 30, 0, 1), "all");
        assert_eq!(initial_filter(false, 0, 0, 2), "youtube");
        assert_eq!(initial_filter(true, 0, 0, 0), "youtube");
    }

    #[test]
    fn rule_conflicts_never_expose_an_ordinary_grab() {
        assert_eq!(
            decision(&json!({"approved":true, "rejections":[]})),
            Decision::Approved
        );
        assert_eq!(
            decision(
                &json!({"approved":true,"rejections":["better_quality_exists"],"can_override":true})
            ),
            Decision::Review
        );
        for row in [
            json!({"approved":false}),
            json!({"approved":true,"temporarily_rejected":true}),
            json!({"approved":true,"rejected":true}),
            json!({"rejections":[{}]}),
            json!({}),
        ] {
            assert_eq!(decision(&row), Decision::Blocked);
        }
    }

    #[test]
    fn sort_distinguishes_unknown_metrics_from_zero_and_negative_values() {
        let zero = json!({"candidate":{"seeders":0,"size_bytes":0},"custom_format_score":0});
        let unknown = json!({"candidate":{"seeders":null}});
        let known = json!({"seeders":22,"size":1024,"score":-10000});
        for order in ["size", "score", "seeders"] {
            assert!(sort_key(&known, order) < sort_key(&unknown, order));
            assert!(sort_key(&zero, order) < sort_key(&unknown, order));
        }
        assert!(sort_key(&zero, "score") < sort_key(&known, "score"));
        assert!(sort_key(&known, "seeders") < sort_key(&zero, "seeders"));
        assert!(sort_key(&zero, "size") < sort_key(&known, "size"));
    }

    #[test]
    fn provider_error_helpers_format_badges_and_retry_countdowns() {
        assert_eq!(format_provider_error_label("btn-rpc"), "BTN");
        assert_eq!(format_provider_error_label("policy"), "Search policy");
        assert_eq!(
            parse_retry_after_secs("rate limited (retry in 23017ms)"),
            Some(24)
        );
        assert_eq!(
            parse_retry_after_secs("rate limited: retry after 1000ms"),
            Some(1)
        );
        assert_eq!(parse_retry_after_secs("retry after 0ms"), Some(1));
        assert_eq!(parse_retry_after_secs("retry in 5s"), Some(5));
        assert_eq!(parse_retry_after_secs("upstream timeout"), None);
        assert_eq!(
            format_provider_error_message("raw", Some(24)),
            "Try again in 24s."
        );
        assert_eq!(
            format_provider_error_message("raw", Some(0)),
            "You can retry now."
        );
        assert_eq!(
            format_provider_error_message("upstream timeout", None),
            "upstream timeout"
        );
    }
}
