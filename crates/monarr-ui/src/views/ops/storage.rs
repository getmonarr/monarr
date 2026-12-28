//! On-demand Library workspace for storage policy and torrent stewardship.
use super::{parse_opt_f64, parse_opt_u64};
use crate::api::{
    arr_field, b_field, fmt_bytes, fmt_trimmed2, i_field, s_field, spawn_req_res, str_list,
};
use crate::components::dom::*;
use crate::json_lite::{json, Value};
use crate::state::{AppState, DangerConfirmReq, FetchSeq, LibraryTab, Route};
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
                        Ok(v)
                            if v["policy"]["rules"].is_array()
                                && v["files"].is_array()
                                && v["seeds"].is_array() =>
                        {
                            current.set(v)
                        }
                        Ok(_) => error.set("The storage report is incomplete.".into()),
                        Err(e) => error.set(e.to_string()),
                    }
                }
            }),
        );
    });
    el2(
        "page-wrap library-storage",
        el2(
            "workspace-heading",
            h2_cls("workspace-title", vec![text("Storage & seeding")]),
            btn("btn sm", "Open duplicate cleanup", move || {
                app.navigate(Route::Library(LibraryTab::Duplicates))
            }),
        ),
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
                            .with(|v| metrics(app, v, !preview.with(Value::is_null)))
                    }),
                    policy_form(app, data, preview),
                    show_if(
                        move || report.get().with(has_inventory) || !preview.with(Value::is_null),
                        move || inventory(report),
                    ),
                ]
                .into_any()
            })
        }),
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
    crate::api::sbuf!(
        "Resolution replacements require at least ",
        minimum,
        " other seeders per tracker. Stricter tracker rules take priority. Unknown counts block cleanup. ",
        bonus
    )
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
            crate::api::sbuf!(n, " ", unit, " removed (", fmt_bytes(bytes), ").")
        }
        _ => "Removal history unavailable.".to_string(),
    };
    let available = space["available_bytes"]
        .as_u64()
        .map(|bytes| crate::api::fmt_wrap(" ", &fmt_bytes(bytes), " available now."))
        .unwrap_or_default();
    let reason = if b_field(space, &["zfs"]) {
        "ZFS snapshots can retain removed files until the last snapshot containing them expires. Monarr keeps these restore points intact."
    } else {
        "Snapshots and other links can retain file data after removal."
    };
    crate::api::sbuf!(
        removed,
        available,
        " Disk space recovered is unverified. ",
        reason
    )
}

fn has_inventory(data: &Value) -> bool {
    !arr_field(data, &["files"]).is_empty() || !arr_field(data, &["seeds"]).is_empty()
}

fn metrics(app: AppState, data: &Value, preview: bool) -> AnyView {
    let policy = &data["policy"];
    let px = target_resolution(policy);
    let enabled = b_field(policy, &["enabled"]);
    let permanent = enabled && b_field(policy, &["permanent_delete"]);
    if !preview && !has_inventory(data) {
        let mut rows = vec![empty_state_actions(
            "No videos or transfers to review",
            "Import your media folders to see file sizes here. Connect a torrent client to track how long files need to stay available.",
            vec![btn("btn primary","Open Library",move || app.navigate(Route::Library(LibraryTab::All))),
                btn("btn","Open Setup",move || app.navigate(Route::Settings(crate::state::SettingsTab::Setup)))],
        )];
        let history = &data["replacement_space"];
        if history["files"].as_u64().is_some_and(|n| n > 0) {
            rows.push(div_t("field-hint", replacement_history(history)));
        }
        let warnings = str_list(data, "warnings");
        let mut checks = vec![div_t("field-hint", replacement_seeding(policy))];
        for warning in warnings {
            if enabled
                || b_field(policy, &["cleanup_replaced"])
                || warning.contains("unavailable")
                || warning.contains("locked")
            {
                rows.push(div_t("banner warn sensitive-text", warning));
            } else {
                checks.push(div_t("field-hint sensitive-text", warning));
            }
        }
        rows.push(details_box(
            "card stack",
            "",
            text("What would prevent cleanup?"),
            checks,
        ));
        return el("stack", rows);
    }
    let mut totals = vec![crate::components::dom::el2(
        "",
        text_s(crate::api::fmt_wrap("Files outside ", &px, "p")),
        strong_t(
            data["off_target_count"]
                .as_u64()
                .map_or_else(|| "—".into(), |n| n.to_string()),
        ),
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
        .map(|(key, label)| {
            crate::components::dom::el2("", text(label), strong_t(size(data, key)))
        }),
    );
    let mut body = vec![el("storage-totals", totals)];
    body.push(crate::components::dom::div_s(
        "field-hint",
        "Totals show file sizes. Eligible originals still need final checks.",
    ));
    body.push(crate::components::dom::el2(
        "banner info",
        crate::components::dom::strong_s("Replacement history"),
        div_t("", replacement_history(&data["replacement_space"])),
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
            crate::components::dom::el2(
                "field",
                crate::components::dom::span_s("field-label", "Add a tracker"),
                input_aria(
                    "text",
                    "sensitive-text",
                    "seed.example",
                    "Additional tracker domain",
                    self.domain,
                    None,
                ),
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
        crate::components::dom::el3(
            "storage-rule",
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
                .ok_or_else(|| crate::api::sbuf!("Enter ", label, " for ", domain, "."))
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
            return Err(crate::api::fmt_wrap(
                "For ",
                &domain,
                ", leave the minimum blank or enter a valid count of at least 5 other seeders.",
            ));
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
            crate::api::sbuf!(
                "Resolution & tracker rules · ",
                px,
                "p automation ",
                state,
                " · Local cleanup ",
                local
            )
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
                {show_if(move || permanent.get(), || crate::components::dom::div_s("banner danger", "Permanent deletion cannot be undone. This applies to current and future matches. Files already in recovery stay there."))}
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
            crate::components::dom::el2("flex wrap", btn("btn", "Edit settings", move || preview.set(Value::Null)), btn("btn primary", "Review & save", move || preview.with_untracked(|p| confirm(app, p))))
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
        crate::api::sbuf!(
            "Monarr will keep checking for ",
            px,
            "p copies in the background. Replacements may use more space. ",
            action,
            " This preview shows ",
            size(preview, "ready_bytes"),
            " of eligible originals, pending final checks."
        )
    } else {
        crate::api::fmt_wrap(
            "Save the ",
            &px,
            "p target and tracker rules with automatic replacement off.",
        )
    };
    summary.push(' ');
    summary.push_str(&replacement_seeding(policy));
    if cleanup {
        summary.push_str(&crate::api::fmt_wrap(" Separately, permanently delete eligible superseded standalone files with no torrent history after Guardian checks. This preview identifies ", &size(preview, "cleanup_ready_bytes"), "."));
    }
    app.danger_confirm.set(Some(DangerConfirmReq {
        title: if cleanup && enabled {
            crate::api::fmt_wrap("Allow permanent cleanup and ", &px, "p automation?")
        } else if cleanup {
            "Allow permanent cleanup?".into()
        } else if permanent {
            crate::api::fmt_wrap("Enable permanent deletion for ", &px, "p replacements?")
        } else if enabled {
            crate::api::fmt_wrap("Enable ", &px, "p automation?")
        } else {
            "Save storage settings?".into()
        },
        subtitle: crate::api::fmt_wrap(
            "Tracker rules (",
            &arr_field(policy, &["rules"]).len(),
            ") · Eligible monitored movies and episodes",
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
    let tab = sig_str(
        if report.get_untracked().with_untracked(|v| {
            arr_field(v, &["files"]).is_empty() && !arr_field(v, &["seeds"]).is_empty()
        }) {
            "seeds"
        } else {
            "files"
        },
    );
    let query = sig_str("");
    let scope = sig_str("");
    let sort = sig_str("");
    let offset = crate::components::dom::sig_usize(0);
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
    crate::components::dom::el3(
        "stack",
        crate::components::dom::el3(
            "library-filters",
            segmented_cb(
                vec![("files", "Library files"), ("seeds", "Seeding & bonuses")],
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
        ),
        show_if(seeds, || {
            crate::components::dom::div_s("field-hint", "Each row shows one tracker and transfer. The client reports the seeder count and time. Check your tracker for actual bonus credit.")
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
                    crate::api::sort_slice_by_key(&mut rows, |r| priority(r, &order, seeds()));
                    if rows.is_empty() {
                        if !search.is_empty() || (!filter.is_empty() && filter != "cleanup_ready") {
                            return el2("card flex wrap", text("No results match these filters."), btn("btn sm", "Clear filters",move || {
                                scope.set(String::new());
                                query.set(String::new());
                            }));
                        }
                        return div_s("card",if filter == "cleanup_ready" {
                            "No originals qualify for permanent deletion. Select All files to review protections."
                        }else if seeds() {
                            "No transfer data available."
                        }else {
                            "No video files found."
                        });
                    }
                    let count = rows.len();
                    let start = offset.get().min((count - 1) / PAGE_SIZE * PAGE_SIZE);
                    let end = (start + PAGE_SIZE).min(count);
                    let mut views = vec![crate::components::dom::el2("workspace-heading", span_t("field-hint", crate::api::sbuf!(start + 1, "–", end, " of ", count)), if count > PAGE_SIZE {
                                crate::components::dom::el2("flex", btn_dis("btn", "Previous".into(), start == 0, move || {
                                            offset.set(start.saturating_sub(PAGE_SIZE))
                                        }), btn_dis("btn", "Next".into(), end == count, move || {
                                            offset.set(end)
                                        }))
                            } else {
                                empty()
                            })];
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
    crate::api::sbuf!(source, " ", days, "d ago")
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
        tags.push(crate::components::dom::span_s("badge warn", "Duplicate"));
    }
    let name = ["title", "episode", "edition"]
        .iter()
        .filter_map(|k| file[*k].as_str())
        .filter(|v| !v.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    let mut content = vec![crate::components::dom::el3(
        "storage-line",
        crate::components::dom::el2(
            "sensitive-text",
            strong_t(name),
            div_t("field-hint", s_field(file, &["path"]).to_string()),
        ),
        crate::components::dom::el2(
            "",
            strong_t(crate::api::sbuf!(
                s_field(file, &["resolution"]),
                " · ",
                size(file, "bytes")
            )),
            div_t("field-hint", age(file)),
        ),
        crate::components::dom::el2(
            "",
            el("flex wrap", tags),
            div_t(
                "field-hint sensitive-text",
                s_field(file, &["reason"]).into(),
            ),
        ),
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
        tags.push(crate::components::dom::span_s("badge warn", "Only seeder"));
    } else {
        let n = match seed["other_seeders"].as_u64() {
            Some(1) => "1 other seeder".into(),
            Some(n) => crate::api::fmt_suf(&n, " other seeders"),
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
            crate::api::fmt_wrap("≈", &decimal(seed, "bonus_multiplier"), "× bonus"),
        ));
    }
    if seed["bonus_per_day"].is_number() {
        tags.push(span_t(
            "badge violet",
            crate::api::fmt_wrap("≈", &decimal(seed, "bonus_per_day"), " pts/day"),
        ));
    }
    let hours = decimal(seed, "min_seed_hours");
    let ratio = decimal(seed, "min_ratio");
    let goal = match s_field(seed, &["mode"]) {
        "time" => crate::api::fmt_suf(&hours, "h"),
        "ratio" => crate::api::fmt_suf(&ratio, " ratio"),
        "both" => crate::api::sbuf!(hours, "h and ", ratio, " ratio"),
        _ => crate::api::sbuf!(hours, "h or ", ratio, " ratio"),
    };
    let active = if b_field(seed, &["seeding"]) {
        "Seeding"
    } else {
        "Inactive"
    };
    crate::components::dom::el3(
        "storage-line",
        crate::components::dom::el3(
            "",
            strong_cls(
                "sensitive-text",
                if domain.is_empty() {
                    "Unknown tracker"
                } else {
                    domain
                }
                .into(),
            ),
            div_t("field-hint", crate::api::sbuf!(active, " · ", age(seed))),
            el("flex wrap g-4", tags),
        ),
        crate::components::dom::el3(
            "",
            strong_t(crate::api::sbuf!(
                decimal(seed, "seed_hours"),
                "h seeded · ",
                decimal(seed, "ratio"),
                " ratio"
            )),
            div_t("field-hint", crate::api::fmt_pre("Goal ", &goal)),
            div_t(
                "field-hint",
                crate::api::fmt_wrap(
                    "At least ",
                    &seed["minimum_other_seeders"].as_u64().unwrap_or(5),
                    " other seeders",
                ),
            ),
        ),
        crate::components::dom::el2(
            "",
            if b_field(seed, &["satisfied"]) {
                crate::components::dom::span_s("badge ok", "Seed requirements met")
            } else {
                crate::components::dom::span_s("badge warn", "Protected")
            },
            div_t(
                "field-hint",
                if b_field(seed, &["satisfied"]) {
                    String::new()
                } else {
                    s_field(seed, &["reason"]).to_string()
                },
            ),
        ),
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
