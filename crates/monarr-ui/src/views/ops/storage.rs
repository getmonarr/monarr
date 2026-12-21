//! On-demand Library workspace for storage policy and torrent stewardship.
use super::{parse_opt_f64, parse_opt_u64};
use crate::api::{
    arr_field, b_field, fmt_bytes, fmt_trimmed2, i_field, s_field, spawn_req_res, str_list,
};
use crate::components::dom::*;
use crate::json_lite::{json, Value};
use crate::state::{AppState, DangerConfirmReq, FetchSeq};
use leptos::prelude::*;
use std::collections::BTreeSet;

const ENDPOINT: &str = "/api/v1/library/storage";
const PAGE_SIZE: usize = 50;

pub(in crate::views) fn workspace(app: AppState) -> AnyView {
    let current = sig_null();
    let error = sig_str("");
    let seq = FetchSeq::new();
    Effect::new(move |_| {
        app.refresh_tick.track();
        let id = seq.next();
        current.set(Value::Null);
        error.set(String::new());
        spawn_req_res(
            "GET",
            ENDPOINT.into(),
            None,
            Box::new(move |result| {
                if seq.is_current(id) {
                    match result {
                        Ok(v) if v["policy"]["rules"].is_array() => current.set(v),
                        Ok(_) => error.set("The storage report is incomplete.".into()),
                        Err(e) => error.set(e.to_string()),
                    }
                }
            }),
        );
    });
    el(
        "page-wrap library-storage",
        vec![
            h2_cls("workspace-title", vec![text("Storage & seeding")]),
            dyn_v(move || {
                if !error.get().is_empty() {
                    return el_role(
                        "banner danger",
                        "alert",
                        String::new(),
                        false,
                        vec![
                            span_t("sensitive-text", error.get()),
                            btn("btn", "Retry", move || app.trigger_refresh()),
                        ],
                    );
                }
                current.with(|data| {
                    if data.is_null() {
                        return el_role(
                            "card",
                            "status",
                            String::new(),
                            false,
                            vec![text("Checking files and seeding rules…")],
                        );
                    }
                    let preview = sig_null();
                    let report = Signal::derive(move || {
                        if preview.with(Value::is_null) {
                            current
                        } else {
                            preview
                        }
                    });
                    vec![
                        dyn_v(move || {
                            report
                                .get()
                                .with(|v| metrics(v, !preview.with(Value::is_null)))
                        }),
                        policy_form(app, data, preview),
                        inventory(report),
                    ]
                    .into_any()
                })
            }),
        ],
    )
}

fn size(row: &Value, key: &str) -> String {
    row[key]
        .as_u64()
        .map(fmt_bytes)
        .unwrap_or_else(|| "—".into())
}

fn metrics(data: &Value, preview: bool) -> AnyView {
    let mut body = vec![el(
        "storage-totals",
        [
            ("library_bytes", "Library size"),
            ("potential_bytes", "Potential savings"),
            ("ready_bytes", "Ready to recycle"),
            ("waiting_bytes", "Waiting on seeds"),
            ("awaiting_bytes", "Awaiting 720p"),
        ]
        .into_iter()
        .map(|(key, label)| el("", vec![text(label), strong_t(size(data, key))]))
        .collect(),
    )];
    body.push(div_t("field-hint", "Ready files move to recovery. Space is released after purge. Awaiting 720p shows the full size of the originals. Some duplicates need manual review.".into()));
    if preview {
        body.push(div_t(
            "banner info",
            "Preview only. Review the proposed changes below before saving.".into(),
        ));
    }
    body.extend(
        str_list(data, "warnings")
            .into_iter()
            .map(|w| div_t("banner warn sensitive-text", w)),
    );
    el("stack", body)
}

#[derive(Clone, Copy)]
struct Rule {
    domain: RwSignal<String>,
    mode: RwSignal<String>,
    hours: RwSignal<String>,
    ratio: RwSignal<String>,
    bonus: RwSignal<String>,
    protect: RwSignal<String>,
}

impl Rule {
    fn new(domain: &str, rule: &Value) -> Self {
        let number = |k: &str| {
            RwSignal::new(if rule[k].as_f64().is_some_and(|n| n > 0.0) {
                rule[k].to_string()
            } else {
                String::new()
            })
        };
        Self {
            domain: sig_str(domain),
            mode: sig_str(s_field(rule, &["mode"])),
            hours: number("min_seed_hours"),
            ratio: number("min_ratio"),
            bonus: number("bonus_multiplier"),
            protect: number("protect_below"),
        }
    }

    fn row(self) -> AnyView {
        let domain = self.domain.get_untracked();
        let tracker = if domain.is_empty() {
            el(
                "field",
                vec![
                    span_t("field-label", "Add a tracker".into()),
                    input_aria(
                        "text",
                        "sensitive-text",
                        "seed.example",
                        "Additional tracker domain",
                        self.domain,
                        None,
                    ),
                ],
            )
        } else {
            strong_cls("sensitive-text", domain)
        };
        let mode = field_select(
            "Requirement",
            self.mode,
            &[
                ("", "Guardian only"),
                ("both", "Time and ratio"),
                ("either", "Time or ratio"),
                ("time", "Time only"),
                ("ratio", "Ratio only"),
            ],
        );
        el(
            "storage-rule",
            vec![
                tracker,
                mode,
                show_if(
                    move || !self.mode.get().is_empty(),
                    move || {
                        vec![
                            show_if(
                                move || self.mode.get() != "ratio",
                                move || rule_input("Seed hours", "72", self.hours),
                            ),
                            show_if(
                                move || self.mode.get() != "time",
                                move || rule_input("Seed ratio", "1.0", self.ratio),
                            ),
                            rule_input("Keep if seeds ≤", "Optional", self.protect),
                            rule_input("Solo bonus ×", "Optional", self.bonus),
                        ]
                        .into_any()
                    },
                ),
            ],
        )
    }

    fn value(self) -> Result<Option<Value>, String> {
        let mode = self.mode.get_untracked();
        let domain = self.domain.get_untracked().trim().to_ascii_lowercase();
        if mode.is_empty() {
            return Ok(None);
        }
        if domain.is_empty() || domain.contains(['/', ':', '@']) {
            return Err("Enter only the tracker domain, without a URL or passkey.".into());
        }
        let required = |input: RwSignal<String>, label: &str| {
            parse_opt_f64(&input.get_untracked(), label, false)?
                .ok_or_else(|| format!("Enter {label} for {domain}."))
        };
        let hours = if mode == "ratio" {
            0.
        } else {
            required(self.hours, "seed hours")?
        };
        let ratio = if mode == "time" {
            0.
        } else {
            required(self.ratio, "seed ratio")?
        };
        let protect = parse_opt_u64(
            &self.protect.get_untracked(),
            "Protected seeder count",
            false,
        )?;
        let bonus = parse_opt_f64(&self.bonus.get_untracked(), "Bonus multiplier", false)?;
        if bonus.is_some_and(|n| n < 1.) {
            return Err("Bonus multipliers must be at least 1.".into());
        }
        Ok(Some(json!({
            "tracker_domain": domain, "mode": mode, "min_seed_hours": hours,
            "min_ratio": ratio, "protect_below": protect, "bonus_multiplier": bonus
        })))
    }
}

fn rule_input(label: &'static str, hint: &'static str, signal: RwSignal<String>) -> AnyView {
    // Use text input so an invalid optional number cannot quietly become an empty field.
    view! {
        <label class="field">
            {label}
            <input type="text" inputmode="decimal" placeholder=hint prop:value=move || signal.get()
                on:input=move |ev| signal.set(event_target_value(&ev)) />
        </label>
    }
    .into_any()
}

fn policy_form(app: AppState, data: &Value, preview: RwSignal<Value>) -> AnyView {
    let enabled = sig_bool(b_field(&data["policy"], &["enabled"]));
    let rules = arr_field(&data["policy"], &["rules"]);
    let mut domains: BTreeSet<_> = str_list(data, "trackers").into_iter().collect();
    domains.extend(
        rules
            .iter()
            .map(|r| s_field(r, &["tracker_domain"]).to_string()),
    );
    let mut drafts: Vec<_> = domains
        .iter()
        .map(|domain| {
            let saved = rules
                .iter()
                .find(|r| s_field(r, &["tracker_domain"]) == domain)
                .unwrap_or(&Value::Null);
            Rule::new(domain, saved)
        })
        .collect();
    drafts.push(Rule::new("", &Value::Null));
    let rows = drafts.iter().map(|draft| draft.row()).collect::<Vec<_>>();
    let busy = sig_bool(false);
    let error = sig_str("");
    let show_preview = move || !preview.with(Value::is_null);
    let dry_run = move || {
        if busy.get_untracked() {
            return;
        }
        error.set(String::new());
        let mut rules = vec![];
        for draft in &drafts {
            match draft.value() {
                Ok(Some(rule)) => rules.push(rule),
                Ok(None) => {}
                Err(e) => return error.set(e),
            }
        }
        busy.set(true);
        let payload = json!({"policy": {"enabled": enabled.get_untracked(), "rules": rules}});
        spawn_req_res(
            "POST",
            ENDPOINT.into(),
            Some(payload),
            Box::new(move |result| {
                if busy.try_set(false).is_some() {
                    return;
                }
                match result {
                    Ok(v)
                        if !s_field(&v, &["review_digest"]).is_empty()
                            && v["policy"]["rules"].is_array() =>
                    {
                        preview.set(v)
                    }
                    Ok(_) => {
                        error.set("Missing preview receipt. Refresh before trying again.".into())
                    }
                    Err(e) => error.set(e.to_string()),
                }
            }),
        );
    };
    let header = if enabled.get_untracked() { "on" } else { "off" };
    details_box("card storage-policy", "", text_s(format!("Tracker rules · 720p automation {header}")), vec![
        view! {
            <fieldset class="stack" disabled=move || busy.get() || show_preview()
                on:input=move |_| error.set(String::new())>
                {checkbox_row("check-row", "Automatically download 720p releases and recycle eligible duplicates", enabled)}
                <div class="field-hint">"Monarr searches for eligible monitored titles with a profile that allows 720p. It keeps originals until all seeding rules are met, the source is verified and ffprobe checks the replacement. No transcoding or permanent purge."</div>
                {rows}
                <div class="field-hint">"Use the tracker’s domain. Guardian protections always apply. Unknown requirements block cleanup. A protection limit of 3 keeps files with three or fewer reported seeds. Enter 5 for a 5× sole-seeder bonus. Bonuses are estimates."</div>
            </fieldset>
        }.into_any(),
        dyn_v(move || {
            if !error.get().is_empty() {
                el_role("banner danger sensitive-text", "alert", String::new(), false, vec![text_s(error.get())])
            } else {empty()}
        }),
        dyn_v(move || if show_preview() {
            el("flex wrap", vec![
                btn("btn", "Edit rules", move || preview.set(Value::Null)),
                btn("btn primary", "Review & save", move || preview.with_untracked(|p| confirm(app, p))),
            ])
        } else {
            btn_busy_lbl("btn primary", "Preview changes", "Checking…", Box::new(move || busy.get()), Box::new(dry_run.clone()))
        }),
    ])
}

fn confirm(app: AppState, preview: &Value) {
    let digest = s_field(preview, &["review_digest"]);
    if digest.is_empty() {
        return;
    }
    let policy = &preview["policy"];
    let enabled = b_field(policy, &["enabled"]);
    let summary = if enabled {
        format!("Monarr will keep looking for existing 720p releases and automatically recycle eligible originals. {} is ready for recovery in this preview.", size(preview, "ready_bytes"))
    } else {
        "Save these tracker rules and leave automated downloads and cleanup off.".to_string()
    };
    app.danger_confirm.set(Some(DangerConfirmReq {
        title: if enabled {
            "Enable 720p automation?"
        } else {
            "Save seeding rules?"
        }
        .into(),
        subtitle: format!(
            "{} tracker rules · Eligible monitored movies and episodes",
            arr_field(policy, &["rules"]).len()
        ),
        blast_summary: summary,
        confirm_label: if enabled {
            "Save and enable"
        } else {
            "Save with automation off"
        }
        .into(),
        ack_label: Some("I reviewed the file list and tracker requirements.".into()),
        endpoint: ENDPOINT.into(),
        method: "POST".into(),
        payload: json!({"policy": policy, "review_digest": digest}),
        on_done_msg: "Storage policy saved".into(),
    }));
}

fn inventory(report: Signal<RwSignal<Value>>) -> AnyView {
    let tab = sig_str("files");
    let query = sig_str("");
    let scope = sig_str("");
    let sort = sig_str("");
    let offset = RwSignal::new(0usize);
    Effect::new(move |_| {
        query.track();
        scope.track();
        sort.track();
        report.track();
        offset.set(0);
    });
    let seeds = move || tab.get() == "seeds";
    el(
        "stack",
        vec![
            el(
                "library-filters",
                vec![
                    segmented_cb(
                        vec![("files", "Library files"), ("seeds", "Seeds & bonuses")],
                        tab,
                        move |key| {
                            tab.set(key.to_string());
                            scope.set(String::new());
                            sort.set(String::new());
                            query.set(String::new());
                        },
                    ),
                    input_aria(
                        "search",
                        "sensitive-text",
                        "Title, episode or tracker",
                        "Search files or seeds",
                        query,
                        None,
                    ),
                    dyn_v(move || {
                        if seeds() {
                            vec![
                                select_static(
                                    "",
                                    "Filter seeds",
                                    scope,
                                    &[
                                        ("", "All torrents"),
                                        ("sole_seeder", "Only seeder"),
                                        ("rare", "3 seeds or fewer"),
                                        ("old", "At least a year old"),
                                        ("bonus", "Bonus estimate"),
                                        ("hold", "Protected"),
                                    ],
                                ),
                                select_static(
                                    "",
                                    "Sort seeds",
                                    sort,
                                    &[
                                        ("", "Fewest seeds"),
                                        ("age_days", "Oldest first"),
                                        ("seed_hours", "Longest seeded"),
                                        ("bonus_per_day", "Most points per day"),
                                        ("bonus_multiplier", "Highest multiplier"),
                                    ],
                                ),
                            ]
                            .into_any()
                        } else {
                            vec![
                                select_static(
                                    "",
                                    "Filter files",
                                    scope,
                                    &[
                                        ("", "All files"),
                                        ("duplicate", "Duplicates"),
                                        ("ready", "Ready to recycle"),
                                        ("waiting", "Waiting on seeds"),
                                        ("awaiting", "Awaiting 720p"),
                                        ("review", "Needs review"),
                                        ("old", "Imported ≥ 1 year ago"),
                                        ("keep", "Keep"),
                                    ],
                                ),
                                select_static(
                                    "",
                                    "Sort files",
                                    sort,
                                    &[
                                        ("", "Ready first"),
                                        ("bytes", "Largest first"),
                                        ("age_days", "Oldest first"),
                                    ],
                                ),
                            ]
                            .into_any()
                        }
                    }),
                ],
            ),
            show_if(seeds, || {
                div_t("field-hint", "One row per tracker and transfer. Seed counts and time come from the client. Bonus points and multipliers are estimates. Check your tracker for actual credit.".into())
            }),
            dyn_v(move || {
                let key = tab.get();
                let search = query.get().trim().to_ascii_lowercase();
                let filter = scope.get();
                let order = sort.get();
                report.get().with(|data| {
                    let mut rows: Vec<_> = arr_field(data, &[&key])
                        .iter()
                        .filter(|r| matches_row(r, &filter, &search))
                        .collect();
                    rows.sort_by_cached_key(|r| priority(r, &order, seeds()));
                    if rows.is_empty() {
                        return div_t(
                            "card",
                            if search.is_empty() && filter.is_empty() {
                                if seeds() {
                                    "No transfer data available."
                                } else {
                                    "No video files found."
                                }
                            } else {
                                "No results match these filters."
                            }
                            .into(),
                        );
                    }
                    let count = rows.len();
                    let start = offset.get().min((count - 1) / PAGE_SIZE * PAGE_SIZE);
                    let end = (start + PAGE_SIZE).min(count);
                    let mut views = vec![el(
                        "workspace-heading",
                        vec![
                            span_t("field-hint", format!("{}–{end} of {count}", start + 1)),
                            if count > PAGE_SIZE {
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
                                )
                            } else {
                                empty()
                            },
                        ],
                    )];
                    views.extend(rows[start..end].iter().map(|row| {
                        if seeds() {
                            seed_row(row)
                        } else {
                            file_row(row)
                        }
                    }));
                    el("card storage-results", views)
                })
            }),
        ],
    )
}

fn matches_row(row: &Value, filter: &str, search: &str) -> bool {
    let selected = match filter {
        "" => true,
        "old" => i_field(row, &["age_days"]) >= 365,
        "bonus" => row["bonus_per_day"].is_number() || row["bonus_multiplier"].is_number(),
        "hold" => !b_field(row, &["satisfied"]),
        "duplicate" | "rare" | "sole_seeder" => b_field(row, &[filter]),
        status => s_field(row, &["status"]) == status,
    };
    selected
        && (search.is_empty()
            || [
                "title",
                "name",
                "tracker_domain",
                "path",
                "episode",
                "edition",
            ]
            .iter()
            .any(|k| s_field(row, &[k]).to_ascii_lowercase().contains(search))
            || arr_field(row, &["seed"]).iter().any(|s| {
                s_field(s, &["tracker_domain"])
                    .to_ascii_lowercase()
                    .contains(search)
            }))
}

fn priority(row: &Value, order: &str, seeds: bool) -> u64 {
    if !order.is_empty() {
        return row[order]
            .as_f64()
            .map_or(u64::MAX, |n| !n.max(0.).to_bits());
    }
    if seeds {
        return row["seeders"].as_u64().unwrap_or(u64::MAX);
    }
    match s_field(row, &["status"]) {
        "ready" => 0,
        "waiting" => 1,
        "awaiting" => 2,
        "review" => 3,
        _ => 4,
    }
}

fn age(row: &Value) -> String {
    let Some(days) = row["age_days"].as_u64() else {
        return "Age unknown".into();
    };
    let source = match s_field(row, &["age_source"]) {
        "created" => "Created",
        "added" => "Added",
        _ => "Imported",
    };
    format!("{source} {days}d ago")
}

fn file_row(file: &Value) -> AnyView {
    let (cls, status) = match s_field(file, &["status"]) {
        "ready" => ("badge ok", "Ready to recycle"),
        "waiting" => ("badge warn", "Waiting on seeds"),
        "awaiting" => ("badge info", "Awaiting 720p"),
        "keep" => ("badge", "Keep"),
        _ => ("badge warn", "Needs review"),
    };
    let mut tags = vec![span_t(cls, status.into())];
    if b_field(file, &["duplicate"]) {
        tags.push(span_t("badge warn", "Duplicate".into()));
    }
    let name = ["title", "episode", "edition"]
        .iter()
        .filter_map(|k| file[*k].as_str())
        .filter(|v| !v.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    let mut content = vec![el(
        "storage-line",
        vec![
            el(
                "sensitive-text",
                vec![
                    strong_t(name),
                    div_t("field-hint", s_field(file, &["path"]).to_string()),
                ],
            ),
            el(
                "",
                vec![
                    strong_t(format!(
                        "{} · {}",
                        s_field(file, &["resolution"]),
                        size(file, "bytes")
                    )),
                    div_t("field-hint", age(file)),
                ],
            ),
            el(
                "",
                vec![
                    el("flex wrap", tags),
                    div_t(
                        "field-hint sensitive-text",
                        s_field(file, &["reason"]).into(),
                    ),
                ],
            ),
        ],
    )];
    for seed in arr_field(file, &["seed"]) {
        content.push(seed_details(seed));
    }
    article("storage-entry", content)
}

fn seed_row(seed: &Value) -> AnyView {
    article(
        "storage-entry",
        vec![
            strong_cls("sensitive-text", s_field(seed, &["name"]).to_string()),
            seed_details(seed),
        ],
    )
}

fn decimal(row: &Value, key: &str) -> String {
    row[key]
        .as_f64()
        .filter(|n| *n >= 0.)
        .map(fmt_trimmed2)
        .unwrap_or_else(|| "—".into())
}

fn seed_details(seed: &Value) -> AnyView {
    let domain = s_field(seed, &["tracker_domain"]);
    let mut tags = vec![];
    if b_field(seed, &["sole_seeder"]) {
        tags.push(span_t("badge warn", "Only seeder".into()));
    } else {
        let n = match seed["seeders"].as_u64() {
            Some(1) => "1 seed".into(),
            Some(n) => format!("{n} seeds"),
            None => "Seeds unknown".into(),
        };
        tags.push(span_t(
            if b_field(seed, &["rare"]) {
                "badge warn"
            } else {
                "badge"
            },
            n,
        ));
    }
    if seed["bonus_multiplier"].is_number() {
        tags.push(span_t(
            "badge violet",
            format!("≈{}× bonus", decimal(seed, "bonus_multiplier")),
        ));
    }
    if seed["bonus_per_day"].is_number() {
        tags.push(span_t(
            "badge violet",
            format!("≈{} pts/day", decimal(seed, "bonus_per_day")),
        ));
    }
    let hours = decimal(seed, "min_seed_hours");
    let ratio = decimal(seed, "min_ratio");
    let goal = match s_field(seed, &["mode"]) {
        "time" => format!("{hours}h"),
        "ratio" => format!("{ratio} ratio"),
        "both" => format!("{hours}h and {ratio} ratio"),
        _ => format!("{hours}h or {ratio} ratio"),
    };
    let active = if b_field(seed, &["seeding"]) {
        "Seeding"
    } else {
        "Inactive"
    };
    el(
        "storage-line",
        vec![
            el(
                "",
                vec![
                    strong_cls(
                        "sensitive-text",
                        if domain.is_empty() {
                            "Unknown tracker"
                        } else {
                            domain
                        }
                        .into(),
                    ),
                    div_t("field-hint", format!("{active} · {}", age(seed))),
                    el("flex wrap g-4", tags),
                ],
            ),
            el(
                "",
                vec![
                    strong_t(format!(
                        "{}h seeded · {} ratio",
                        decimal(seed, "seed_hours"),
                        decimal(seed, "ratio")
                    )),
                    div_t("field-hint", format!("Goal {goal}")),
                ],
            ),
            el(
                "",
                vec![
                    if b_field(seed, &["satisfied"]) {
                        span_t("badge ok", "Seed requirements met".into())
                    } else {
                        span_t("badge warn", "Protected".into())
                    },
                    div_t(
                        "field-hint",
                        if b_field(seed, &["satisfied"]) {
                            String::new()
                        } else {
                            s_field(seed, &["reason"]).to_string()
                        },
                    ),
                ],
            ),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_swarm_is_distinct_from_rare_and_solo() {
        let rare = json!({"seeders": 1, "rare": true, "sole_seeder": false, "age_days": 365, "bonus_multiplier": null});
        let solo = json!({"seeders": 1, "rare": true, "sole_seeder": true, "bonus_multiplier": 5});
        let unknown = json!({"seeders": null, "rare": false, "age_days": null});
        assert!(matches_row(&rare, "old", ""));
        assert!(matches_row(&rare, "rare", ""));
        assert!(!matches_row(&rare, "sole_seeder", ""));
        assert!(!matches_row(&unknown, "old", ""));
        assert!(!matches_row(&unknown, "rare", ""));
        assert!(matches_row(&solo, "bonus", ""));
        assert!(priority(&rare, "", true) < priority(&unknown, "", true));
        assert!(
            priority(&solo, "bonus_multiplier", true) < priority(&rare, "bonus_multiplier", true)
        );
    }
}
