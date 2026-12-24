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
            super::cleanup::panel(app),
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

pub(super) fn size(row: &Value, key: &str) -> String {
    row[key]
        .as_u64()
        .map(fmt_bytes)
        .unwrap_or_else(|| "—".into())
}

fn target_resolution(policy: &Value) -> u64 {
    policy["target_resolution"].as_u64().unwrap_or(720)
}

fn replacement_minimum(policy: &Value) -> u64 {
    policy["minimum_other_seeders"].as_u64().unwrap_or(5)
}

fn replacement_seeding(policy: &Value) -> String {
    let minimum = replacement_minimum(policy);
    let bonus = if b_field(policy, &["ignore_bonus_points"]) {
        "Only resolution replacements may ignore bonus points after all other checks pass."
    } else {
        "Guardian’s bonus protections apply."
    };
    format!("Resolution replacements require at least {minimum} other seeders per tracker. Stricter tracker rules take priority. Unknown counts block cleanup. {bonus}")
}

// Changes in available space can include unrelated writes or releases.
fn replacement_history(space: &Value) -> String {
    let removed = match (
        space["files"].as_u64(),
        space["logical_removed_bytes"].as_u64(),
    ) {
        (Some(0), Some(0)) => "No recorded removals.".to_string(),
        (Some(n), Some(bytes)) if n > 0 && bytes > 0 => {
            let unit = if n == 1 { "original" } else { "originals" };
            format!("{n} {unit} removed ({}).", fmt_bytes(bytes))
        }
        _ => "Removal history unavailable.".to_string(),
    };
    let available = space["available_bytes"]
        .as_u64()
        .map(|bytes| format!(" {} available now.", fmt_bytes(bytes)))
        .unwrap_or_default();
    let reason = if b_field(space, &["zfs"]) {
        "ZFS snapshots can retain removed files until the last snapshot containing them expires. Monarr keeps these restore points intact."
    } else {
        "Snapshots and other links can retain file data after removal."
    };
    format!("{removed}{available} Disk space recovered is unverified. {reason}")
}

fn metrics(data: &Value, preview: bool) -> AnyView {
    let policy = &data["policy"];
    let px = target_resolution(policy);
    let enabled = b_field(policy, &["enabled"]);
    let permanent = enabled && b_field(policy, &["permanent_delete"]);
    let mut totals = vec![el(
        "",
        vec![
            text_s(format!("Files outside {px}p")),
            strong_t(
                data["off_target_count"]
                    .as_u64()
                    .map_or_else(|| "—".into(), |n| n.to_string()),
            ),
        ],
    )];
    totals.extend(
        [
            ("library_bytes", "Library size"),
            ("potential_bytes", "Originals with a match"),
            ("cleanup_ready_bytes", "Replaced local originals"),
            ("ready_bytes", "Eligible originals"),
            ("waiting_bytes", "Waiting on seeds"),
            ("awaiting_bytes", "Awaiting replacement"),
        ]
        .into_iter()
        .map(|(key, label)| el("", vec![text(label), strong_t(size(data, key))])),
    );
    let mut body = vec![el("storage-totals", totals)];
    body.push(div_t(
        "field-hint",
        "Totals show file sizes. Eligible originals still need final checks.".into(),
    ));
    body.push(el(
        "banner info",
        vec![
            strong_t("Replacement history".into()),
            div_t("", replacement_history(&data["replacement_space"])),
        ],
    ));
    body.push(div_t("banner info", replacement_seeding(policy)));
    if preview {
        let cleanup = b_field(policy, &["cleanup_replaced"]);
        let action = if permanent {
            "Permanently delete eligible originals after replacement and seeding checks. This cannot be undone."
        } else if enabled {
            "Move eligible originals to recovery after replacement and seeding checks."
        } else {
            "Keep resolution automation off."
        };
        let local = if cleanup {
            " Permanently delete eligible superseded local originals after verification."
        } else {
            ""
        };
        body.push(div_t(
            if permanent || cleanup {
                "banner danger"
            } else {
                "banner info"
            },
            format!(
                "Preview only · {px}p target. {action}{local} Review the file list before saving."
            ),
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
                            rule_input("Min. other seeders", "5", self.protect),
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
        let protect = parse_opt_u64(&self.protect.get_untracked(), "Minimum other seeders", true)?;
        if protect.is_some_and(|n| !(5..=u64::from(u32::MAX)).contains(&n)) {
            return Err(format!("For {domain}, leave the minimum blank or enter a valid count of at least 5 other seeders."));
        }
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
    let saved_enabled = b_field(&data["policy"], &["enabled"]);
    let saved_delete = saved_enabled && b_field(&data["policy"], &["permanent_delete"]);
    let saved_cleanup = b_field(&data["policy"], &["cleanup_replaced"]);
    let cleanup = sig_bool(saved_cleanup);
    let enabled = sig_bool(saved_enabled);
    let permanent = sig_bool(saved_delete);
    let ignore_bonus = sig_bool(saved_delete && b_field(&data["policy"], &["ignore_bonus_points"]));
    let minimum = sig_str(&replacement_minimum(&data["policy"]).to_string());
    let saved_target = target_resolution(&data["policy"]);
    let target = sig_str(&saved_target.to_string());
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
        let Ok(px @ (720 | 1080 | 2160)) = target.get_untracked().parse::<u64>() else {
            return error.set("Select a target resolution.".into());
        };
        let Ok(minimum @ 5..=u32::MAX) = minimum.get_untracked().trim().parse::<u32>() else {
            return error.set("Enter at least 5 other seeders as a whole number.".into());
        };
        let mut rules = vec![];
        for draft in &drafts {
            match draft.value() {
                Ok(Some(rule)) => rules.push(rule),
                Ok(None) => {}
                Err(e) => return error.set(e),
            }
        }
        busy.set(true);
        let on = enabled.get_untracked();
        let delete = on && permanent.get_untracked();
        let local = cleanup.get_untracked();
        let requested = json!({
            "enabled": on, "target_resolution": px, "permanent_delete": delete,
            "minimum_other_seeders": minimum,
            "ignore_bonus_points": delete && ignore_bonus.get_untracked(),
            "cleanup_replaced": local, "rules": rules
        });
        spawn_req_res(
            "POST",
            ENDPOINT.into(),
            Some(json!({"policy": requested})),
            Box::new(move |result| {
                if busy.try_set(false).is_some() {
                    return;
                }
                match result {
                    Ok(v) if valid_preview(&v, &requested) => preview.set(v),
                    Ok(_) => {
                        error.set("Invalid storage preview. Refresh before trying again.".into())
                    }
                    Err(e) => error.set(e.to_string()),
                }
            }),
        );
    };
    let header = span_dyn(
        "",
        Box::new(move || {
            let (px, on, delete, local) = preview.with(|p| {
                if p.is_null() {
                    (saved_target, saved_enabled, saved_delete, saved_cleanup)
                } else {
                    (
                        target_resolution(&p["policy"]),
                        b_field(&p["policy"], &["enabled"]),
                        b_field(&p["policy"], &["permanent_delete"]),
                        b_field(&p["policy"], &["cleanup_replaced"]),
                    )
                }
            });
            let state = if delete {
                "on · permanent deletion"
            } else if on {
                "on · recovery"
            } else {
                "off"
            };
            let local = if local { "on" } else { "off" };
            format!("Resolution & tracker rules · {px}p automation {state} · Local cleanup {local}")
        }),
    );
    details_box("card storage-policy", "", header, vec![
        view! {
            <fieldset class="stack" disabled=move || busy.get() || show_preview()
                on:input=move |_| error.set(String::new())>
                {field_select("Target resolution", target, &[("720", "720p"), ("1080", "1080p"), ("2160", "2160p")])}
                {check_ex(
                    "Automatically replace other resolutions",
                    Box::new(move || enabled.get()),
                    Box::new(|| false),
                    Box::new(move |on| {
                        enabled.set(on);
                        if !on {
                            permanent.set(false);
                            ignore_bonus.set(false);
                        }
                    }),
                )}
                <div class="field-hint">"Monarr checks monitored movies and TV episodes in the background. Automatic downloads must match the target and the title’s quality profile. Replacements can be larger or smaller. By default, eligible originals move to recovery after verification and seeding checks."</div>
                {check_ex(
                    "Permanently delete eligible originals instead of moving them to recovery",
                    Box::new(move || permanent.get()),
                    Box::new(move || !enabled.get()),
                    Box::new(move |delete| {
                        let active = delete && enabled.get_untracked();
                        permanent.set(active);
                        if !active {
                            ignore_bonus.set(false);
                        }
                    }),
                )}
                {show_if(move || permanent.get(), || div_t("banner danger", "Permanent deletion cannot be undone. This applies to current and future matches. Files already in recovery stay there.".into()))}
                {rule_input("Minimum other seeders for resolution replacements", "5", minimum)}
                <div class="field-hint">"Enter 5 or more. Each tracker must meet this minimum or its own higher minimum. Your copy does not count."</div>
                {check_ex(
                    "Ignore bonus points for permanent resolution replacements",
                    Box::new(move || ignore_bonus.get()),
                    Box::new(move || !permanent.get()),
                    Box::new(move |ignore| ignore_bonus.set(ignore && permanent.get_untracked())),
                )}
                <div class="field-hint">"Requires automatic replacement and permanent deletion. Only resolution replacements may forgo future bonus points. Seeding time, ratio, seeder minimum and all other Guardian checks still apply."</div>
                {checkbox_row("check-row", "Permanently delete eligible local originals after replacement", cleanup)}
                <div class="field-hint">"This separate rule applies to superseded standalone files with no torrent history. Guardian verifies the replacement and file identity. It also works with resolution automation off and never starts downloads or stops seeding."</div>
                {rows}
                <div class="field-hint">"Leave a tracker minimum blank for the default of 5. The higher minimum applies to resolution replacements. Guardian still checks seeding time, ratio and other protections. Solo bonuses are estimates."</div>
            </fieldset>
        }.into_any(),
        dyn_v(move || {
            if !error.get().is_empty() {
                el_role("banner danger sensitive-text", "alert", String::new(), false, vec![text_s(error.get())])
            } else {empty()}
        }),
        dyn_v(move || if show_preview() {
            el("flex wrap", vec![
                btn("btn", "Edit settings", move || preview.set(Value::Null)),
                btn("btn primary", "Review & save", move || preview.with_untracked(|p| confirm(app, p))),
            ])
        } else {
            btn_busy_lbl("btn primary", "Preview changes", "Checking…", Box::new(move || busy.get()), Box::new(dry_run.clone()))
        }),
    ])
}

fn valid_preview(preview: &Value, requested: &Value) -> bool {
    let policy = &preview["policy"];
    let permanent = b_field(policy, &["permanent_delete"]);
    !s_field(preview, &["review_digest"]).is_empty()
        && policy["rules"].is_array()
        && [
            "enabled",
            "target_resolution",
            "permanent_delete",
            "cleanup_replaced",
            "minimum_other_seeders",
            "ignore_bonus_points",
        ]
        .iter()
        .all(|&key| !requested[key].is_null() && policy[key] == requested[key])
        && (!b_field(policy, &["ignore_bonus_points"]) || permanent)
        && (!permanent
            || (b_field(policy, &["enabled"]) && preview["ready_bytes"].as_u64().is_some()))
        && (!b_field(policy, &["cleanup_replaced"])
            || preview["cleanup_ready_bytes"].as_u64().is_some())
}

fn confirm(app: AppState, preview: &Value) {
    let digest = s_field(preview, &["review_digest"]);
    if digest.is_empty() {
        return;
    }
    let policy = &preview["policy"];
    let enabled = b_field(policy, &["enabled"]);
    let permanent = enabled && b_field(policy, &["permanent_delete"]);
    let px = target_resolution(policy);
    let cleanup = b_field(policy, &["cleanup_replaced"]);
    let mut summary = if enabled {
        let action = if permanent {
            "Monarr may permanently delete eligible originals after verifying the replacement and seeding requirements. Files already in recovery stay there."
        } else {
            "Monarr may move eligible originals to recovery after verifying the replacement and seeding requirements."
        };
        format!("Monarr will keep checking for {px}p copies in the background. Replacements may use more space. {action} This preview shows {} of eligible originals, pending final checks.", size(preview, "ready_bytes"))
    } else {
        format!("Save the {px}p target and tracker rules with automatic replacement off.")
    };
    summary.push(' ');
    summary.push_str(&replacement_seeding(policy));
    if cleanup {
        summary.push_str(&format!(" Separately, permanently delete eligible superseded standalone files with no torrent history after Guardian checks. This preview identifies {}.", size(preview, "cleanup_ready_bytes")));
    }
    app.danger_confirm.set(Some(DangerConfirmReq {
        title: if cleanup && enabled {
            format!("Allow permanent cleanup and {px}p automation?")
        } else if cleanup {
            "Allow permanent cleanup?".into()
        } else if permanent {
            format!("Enable permanent deletion for {px}p replacements?")
        } else if enabled {
            format!("Enable {px}p automation?")
        } else {
            "Save storage settings?".into()
        },
        subtitle: format!(
            "Tracker rules ({}) · Eligible monitored movies and episodes",
            arr_field(policy, &["rules"]).len()
        ),
        blast_summary: summary,
        confirm_label: if permanent {
            "Enable permanent deletion"
        } else if cleanup {
            "Allow permanent cleanup"
        } else if enabled {
            "Save and enable"
        } else {
            "Save with automation off"
        }
        .into(),
        ack_label: Some(if permanent || cleanup {
            "I understand that permanent deletion of current and future eligible originals cannot be undone."
        } else {
            "I reviewed the file list and tracker requirements."
        }.into()),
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
        report.get().with_untracked(|data| {
            if !s_field(data, &["review_digest"]).is_empty()
                && (b_field(&data["policy"], &["cleanup_replaced"])
                    || b_field(&data["policy"], &["permanent_delete"]))
            {
                tab.set("files".into());
                query.set(String::new());
                sort.set(String::new());
                scope.set(if b_field(&data["policy"], &["enabled"]) {
                    String::new()
                } else {
                    "cleanup_ready".into()
                });
            } else if scope.get_untracked() == "cleanup_ready" {
                scope.set(String::new());
            }
        });
    });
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
                                        ("rare", "Below seeder minimum"),
                                        ("unknown", "Unknown seeder count"),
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
                                        ("", "Fewest other seeders"),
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
                                        ("off_target", "Outside target"),
                                        ("duplicate", "Duplicates"),
                                        ("cleanup_ready", "Eligible for local deletion"),
                                        ("ready", "Eligible for resolution cleanup"),
                                        ("waiting", "Waiting on seeds"),
                                        ("awaiting", "Awaiting replacement"),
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
                div_t("field-hint", "Each row shows one tracker and transfer. The client reports the seeder count and time. Check your tracker for actual bonus credit.".into())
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
                            if search.is_empty() && filter == "cleanup_ready" {
                                "No originals qualify for permanent deletion. Select All files to review protections."
                            } else if search.is_empty() && filter.is_empty() {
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
        "unknown" => row["other_seeders"].as_u64().is_none(),
        "off_target" | "duplicate" | "rare" | "sole_seeder" => b_field(row, &[filter]),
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
        return row["other_seeders"].as_u64().unwrap_or(u64::MAX);
    }
    match s_field(row, &["status"]) {
        "cleanup_ready" => 0,
        "ready" => 1,
        "waiting" => 2,
        "awaiting" => 3,
        "review" => 4,
        _ => 5,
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
        "cleanup_ready" => ("badge warn", "Eligible for local deletion"),
        "ready" => ("badge ok", "Eligible for resolution cleanup"),
        "waiting" => ("badge warn", "Waiting on seeds"),
        "awaiting" => ("badge info", "Awaiting replacement"),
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
        let n = match seed["other_seeders"].as_u64() {
            Some(1) => "1 other seeder".into(),
            Some(n) => format!("{n} other seeders"),
            None => "Seeder count unknown".into(),
        };
        tags.push(span_t(
            if b_field(seed, &["rare"]) || !seed["other_seeders"].is_number() {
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
                    div_t(
                        "field-hint",
                        format!(
                            "At least {} other seeders",
                            seed["minimum_other_seeders"].as_u64().unwrap_or(5)
                        ),
                    ),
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
    fn storage_labels_separate_removed_files_from_space_recovered() {
        let space =
            json!({"files":1,"logical_removed_bytes":1048576,"zfs":true,"available_bytes":0});
        let line = replacement_history(&space);
        assert!(
            line.contains("1 original removed (1.00 MiB)")
                && line.contains("0 B available now")
                && line.contains("ZFS snapshots")
        );
        assert!(line.contains("recovered is unverified"));
        let missing = replacement_history(&Value::Null);
        assert!(missing.contains("unavailable") && !missing.contains("0 B"));
    }

    #[test]
    fn local_cleanup_preview_requires_matching_switches_and_explicit_scope() {
        let mut request = json!({
            "enabled": false, "cleanup_replaced": true, "rules": [],
            "target_resolution": 720, "permanent_delete": false,
            "minimum_other_seeders": 8, "ignore_bonus_points": false
        });
        let mut preview = json!({"review_digest": "review", "policy": request});
        assert!(!valid_preview(&preview, &request));
        preview["cleanup_ready_bytes"] = json!(0);
        assert!(valid_preview(&preview, &request));
        for (field, value) in [
            ("enabled", json!(true)),
            ("cleanup_replaced", json!(false)),
            ("target_resolution", json!(1080)),
            ("permanent_delete", json!(true)),
            ("minimum_other_seeders", json!(5)),
            ("ignore_bonus_points", json!(true)),
        ] {
            let mut changed = request.clone();
            changed[field] = value;
            assert!(!valid_preview(&preview, &changed), "{field}");
        }
        request["ignore_bonus_points"] = json!(true);
        preview["policy"] = request.clone();
        assert!(!valid_preview(&preview, &request));
        request["enabled"] = json!(true);
        request["permanent_delete"] = json!(true);
        preview["policy"] = request.clone();
        assert!(!valid_preview(&preview, &request));
        preview["ready_bytes"] = json!(100);
        assert!(valid_preview(&preview, &request));
        preview["policy"]["ignore_bonus_points"] = json!(false);
        assert!(!valid_preview(&preview, &request));
        let local = json!({"status": "cleanup_ready"});
        let protected = json!({"status": "waiting"});
        assert!(matches_row(&local, "cleanup_ready", ""));
        assert!(!matches_row(&protected, "cleanup_ready", ""));
        assert!(priority(&local, "", false) < priority(&protected, "", false));
    }

    #[test]
    fn unknown_swarm_is_distinct_from_rare_and_solo() {
        let rare = json!({"seeders": 5, "other_seeders": 4, "rare": true, "sole_seeder": false, "age_days": 365, "bonus_multiplier": null});
        let solo = json!({"seeders": 1, "other_seeders": 0, "rare": true, "sole_seeder": true, "bonus_multiplier": 5});
        let unknown =
            json!({"seeders": null, "other_seeders": null, "rare": false, "age_days": null});
        assert!(matches_row(&rare, "old", ""));
        assert!(matches_row(&rare, "rare", ""));
        assert!(!matches_row(&rare, "sole_seeder", ""));
        assert!(!matches_row(&unknown, "old", ""));
        assert!(!matches_row(&unknown, "rare", ""));
        assert!(matches_row(&unknown, "unknown", ""));
        assert!(!matches_row(&solo, "unknown", ""));
        assert!(matches_row(&solo, "bonus", ""));
        assert!(priority(&rare, "", true) < priority(&unknown, "", true));
        assert!(
            priority(&solo, "bonus_multiplier", true) < priority(&rare, "bonus_multiplier", true)
        );
    }
}
