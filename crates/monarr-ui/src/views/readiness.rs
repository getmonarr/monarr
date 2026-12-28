use crate::api::{api_get, arr_field, fmt_bytes, format_local_time_parts, i_field, s_field};
use crate::components::dom::*;
use crate::json_lite::Value;
use crate::state::{AppState, OpsTab, PipelineTab, Route, SettingsTab};
use leptos::prelude::*;

pub(super) fn resident(bytes: u64) -> String {
    format!("{:.1} MiB", (bytes as f64 / 1_048_576. * 10.).floor() / 10.)
}

fn bytes(v: &Value, field: &str) -> String {
    v.get(field)
        .and_then(Value::as_u64)
        .map(fmt_bytes)
        .unwrap_or_else(|| "Unavailable".into())
}

// Only the server can verify the protected set. A matching client inventory
// alone says nothing about other holds or the current writer.
fn completed(check: &Value) -> bool {
    s_field(check, &["id"]) == "pending_duties"
        && s_field(check, &["status"]) == "block"
        && s_field(check, &["current_handoff"]) == "complete"
}

fn check_badge(check: &Value, fb_rss: Option<u64>) -> (&'static str, &'static str, bool) {
    match s_field(check, &["status"]) {
        "block" if completed(check) => ("ok", "Handoff complete", false),
        "ok" | "pass" => ("ok", "Pass", false),
        "block" | "error" | "fail" => ("danger", "Handoff blocked", false),
        _ if fb_rss.is_some() => ("info", "Info", true),
        _ => ("warn", "Warning", false),
    }
}

fn ownership(report: &Value) -> AnyView {
    let mut rows = vec![div_t("overview-detail", "Holds preserve the current owner while seeding continues. Verify ownership, file selections and a rollback plan before any reassignment.".into())];
    for (key, label) in [
        ("acquisition_duties", "Acquisition"),
        ("subtitle_backlog", "Subtitles • separate queue"),
    ] {
        let summary = match report.get(key).filter(|v| !v.is_null()) {
            Some(v) => {
                let mut text = format!(
                    "{label} · {} active · {} held",
                    i_field(v, &["active"]),
                    i_field(v, &["held"])
                );
                if key == "acquisition_duties" {
                    text.push_str(&format!(
                        " · {} active conflicts",
                        i_field(v, &["blocking_active"])
                    ));
                }
                text
            }
            None => format!("{label} · Unavailable"),
        };
        rows.push(div_t("overview-detail", summary));
    }
    let evidence = report.get("retained_transfers").unwrap_or(&Value::Null);
    let info = match s_field(evidence,&["status"]) {
        "matched" | "review" => format!("{} · {} seeding · {} protected absences · {} discrepancies · {}",
            if s_field(evidence,&["status"]) == "matched" { "Retained inventory matches" } else { "Review inventory differences before handoff" },
            i_field(evidence,&["seeding"]),i_field(evidence,&["missing_protected"]),i_field(evidence,&["drift"]),
            if evidence.get("write_access").and_then(Value::as_bool) == Some(false) { "Writes protected" } else { "Write access unknown" }),
        _ => "Retained inventory unavailable or no retained plan configured. Verify the client and its latest sync before handoff.".to_owned(),
    };
    rows.push(div_t("overview-detail", info));
    details_box(
        "work-disclosure",
        "",
        text("Review protected transfers"),
        vec![el("stack", rows)],
    )
}

fn memory(report: &Value, history: &[u64], fallback_rss: Option<u64>) -> AnyView {
    let m = report.get("memory").unwrap_or(&Value::Null);
    let c = m.get("cgroup").unwrap_or(&Value::Null);
    let limit = if c.get("unlimited").and_then(Value::as_bool) == Some(true) {
        "No visible hard limit".into()
    } else {
        bytes(c, "limit_bytes")
    };
    let mut rows = vec![
        (
            "Monarr process",
            m.get("rss_bytes")
                .and_then(Value::as_u64)
                .or(fallback_rss)
                .map(resident)
                .unwrap_or_else(|| "Unavailable".into()),
            "kv-val",
        ),
        ("Peak RSS", bytes(m, "peak_rss_bytes"), "kv-val"),
        (
            "Cgroup working set",
            bytes(c, "working_set_bytes"),
            "kv-val",
        ),
        ("Cgroup including cache", bytes(c, "usage_bytes"), "kv-val"),
        ("Cgroup limit", limit, "kv-val"),
        ("Host used", bytes(m, "host_used_bytes"), "kv-val"),
        ("Host available", bytes(m, "host_available_bytes"), "kv-val"),
        ("Host total", bytes(m, "host_total_bytes"), "kv-val"),
    ];
    rows.retain(|(_, value, _)| value != "Unavailable");
    if history.len() > 1 {
        rows.push((
            "Recent process readings",
            history
                .iter()
                .copied()
                .map(resident)
                .collect::<Vec<_>>()
                .join(" → "),
            "kv-val",
        ));
    }
    if rows.is_empty() {
        return div_s("field-hint", "This host did not report memory usage.");
    }
    let mut body = vec![kv_grid(rows)];
    if c.get("working_set_bytes").and_then(Value::as_u64).is_some()
        || m.get("host_total_bytes").and_then(Value::as_u64).is_some()
    {
        body.push(div_s("field-hint","Process, container and host readings overlap. The container working set excludes inactive file cache."));
    }
    details_box("debug-raw", "", text("Memory readings"), body)
}

pub fn panel(
    app: AppState,
    system: bool,
    snapshot: RwSignal<Value>,
    fallback_rss: Option<Signal<Option<u64>>>,
) -> AnyView {
    let loading = sig_bool(true);
    let history = RwSignal::new(Vec::<u64>::new());
    let reviewed = RwSignal::new(Vec::<String>::new());
    let retry = RwSignal::new(0u64);
    let generation = RwSignal::new(0u64);
    Effect::new(move |_| {
        let _ = (app.refresh_tick.get(), retry.get());
        let next = generation.get_untracked().wrapping_add(1);
        generation.set(next);
        loading.set(true);
        leptos::task::spawn_local_scoped_with_cancellation(async move {
            let result = api_get("/api/v1/system/cutover-readiness").await;
            if generation.try_get_untracked() != Some(next) {
                return;
            }
            let v = result.unwrap_or_default();
            if let Some(b) = v
                .get("memory")
                .and_then(|m| m.get("rss_bytes"))
                .and_then(Value::as_u64)
            {
                history.update(|h| {
                    h.push(b);
                    if h.len() > 6 {
                        h.remove(0);
                    }
                });
            }
            reviewed.set(Vec::new());
            snapshot.set(v);
            loading.set(false);
        });
    });
    let recheck = move || retry.update(|r| *r += 1);
    el(
        "card readiness-report",
        vec![
            card_head(
                if system {
                    "Memory use"
                } else {
                    "Handoff status"
                },
                if system {
                    "Recheck to compare recent readings."
                } else {
                    "Current ownership and safeguards for future changes"
                },
                vec![btn_busy_lbl(
                    "btn sm",
                    "Recheck",
                    "Checking…",
                    Box::new(move || loading.get()),
                    Box::new(recheck),
                )],
            ),
            dyn_v(move || {
                if loading.get() {
                    return div_t("field-hint", "Checking local evidence…".into());
                }
                let rd = snapshot.get();
                let checks = arr_field(&rd, &["checks"]);
                if checks.is_empty() {
                    return div_t(
                        "banner warn",
                        "Readiness unavailable. Check your access and retry.".into(),
                    );
                }
                let proc_rss = rd.pointer("/memory/rss_bytes").and_then(Value::as_u64);
                let fallback_val = fallback_rss.and_then(|s| s.get());
                let fb_for = |c: &Value| {
                    if s_field(c, &["id"]) == "memory_headroom" && proc_rss.is_none() {
                        fallback_val
                    } else {
                        None
                    }
                };
                let passed = checks
                    .iter()
                    .filter(|c| matches!(s_field(c, &["status"]), "ok" | "pass"))
                    .count();
                let protected = checks.iter().filter(|c| completed(c)).count();
                let blocks = checks
                    .iter()
                    .filter(|c| matches!(s_field(c, &["status"]), "block" | "error" | "fail"))
                    .count()
                    - protected;
                let infos = checks
                    .iter()
                    .filter(|c| check_badge(c, fb_for(c)).0 == "info")
                    .count();
                let warnings = checks.len() - passed - blocks - protected - infos;
                let mut rows = vec![div_t(
                    "field-hint",
                    format!(
                        "Checked {}",
                        format_local_time_parts(s_field(&rd, &["checked_at"])).1
                    ),
                )];
                if !system {
                    rows.push(div_t(
                        if blocks > 0 {
                            "banner danger"
                        } else if warnings > 0 {
                            "banner warn"
                        } else {
                            "banner ok"
                        },
                        {
                            let mut summary = format!("{passed} passed");
                            if protected > 0 {
                                summary.push_str(" · Ownership protected");
                            }
                            if blocks > 0 {
                                summary.push_str(&format!(
                                    " · {blocks} handoff block{}",
                                    if blocks == 1 { "" } else { "s" }
                                ));
                            }
                            if warnings > 0 {
                                summary.push_str(&format!(
                                    " · {warnings} warning{}",
                                    if warnings == 1 { "" } else { "s" }
                                ));
                            }
                            summary
                        },
                    ));
                }
                for check in checks {
                    let key = s_field(check, &["id"]);
                    if system && key != "memory_headroom" {
                        continue;
                    }
                    let fb_rss = fb_for(check);
                    let (tone, verdict, use_fb_detail) = check_badge(check, fb_rss);
                    let detail = if use_fb_detail {
                        let b = fb_rss.unwrap_or(0);
                        format!(
                            "Monarr is using {}. This host only reports process memory.",
                            resident(b)
                        )
                    } else {
                        s_field(check, &["detail", "message"]).into()
                    };
                    let mut body = vec![
                        el(
                            "flex wrap",
                            vec![
                                status_badge(tone, verdict.to_owned()),
                                strong_t(s_field(check, &["label", "id"]).into()),
                            ],
                        ),
                        div_t("overview-detail", detail),
                    ];
                    if key == "pending_duties" {
                        body.push(ownership(&rd));
                    }
                    if system {
                        body.push(memory(&rd, &history.get(), fb_rss));
                    }
                    let (action, route) = match key {
                        "memory_headroom" => {
                            ("View memory use", Route::Settings(SettingsTab::System))
                        }
                        "pending_duties" => {
                            ("Inspect transfers", Route::Pipeline(PipelineTab::Transfers))
                        }
                        "plex_paths" => ("Review Plex paths", Route::Ops(OpsTab::Plex)),
                        "guardian" => ("Review cleanup rules", Route::Ops(OpsTab::Guardian)),
                        "shadow_lock" => (
                            "Review mutation policy",
                            Route::Settings(SettingsTab::System),
                        ),
                        _ => (
                            "Review configured clients",
                            Route::Settings(SettingsTab::Setup),
                        ),
                    };
                    let mut actions = vec![];
                    if !system && (tone != "ok" || key == "memory_headroom" || completed(check)) {
                        actions.push(btn("btn sm", action, move || {
                            super::overview::open_workspace(app, route.clone())
                        }));
                    }
                    if !system && tone != "ok" && tone != "info" {
                        let id = key.to_owned();
                        let done = reviewed.with(|ids| ids.contains(&id));
                        actions.push(btn_boxed(
                            "btn sm",
                            if done {
                                "Acknowledged".into()
                            } else {
                                "Acknowledge this check".into()
                            },
                            done,
                            Box::new(move || reviewed.update(|ids| ids.push(id.clone()))),
                        ));
                        actions.push(btn("btn sm", "Recheck now", recheck));
                    }
                    if !actions.is_empty() {
                        body.push(el("flex wrap", actions));
                    }
                    rows.push(el("subbox stack g-6", body));
                }
                el("stack", rows)
            }),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::check_badge;
    use crate::json_lite::json;

    #[test]
    fn fallback_rss_never_downgrades_blocking_statuses() {
        for status in ["block", "error", "fail"] {
            let check = json!({ "id": "memory_headroom", "status": status });
            assert_eq!(
                check_badge(&check, Some(128 * 1_048_576)),
                ("danger", "Handoff blocked", false),
                "status {status} must stay blocking even with fallback_rss"
            );
        }
        let completed_handoff = json!({
            "id": "pending_duties",
            "status": "block",
            "current_handoff": "complete"
        });
        assert_eq!(
            check_badge(&completed_handoff, Some(128 * 1_048_576)),
            ("ok", "Handoff complete", false)
        );
        for status in ["ok", "pass"] {
            let check = json!({ "id": "memory_headroom", "status": status });
            assert_eq!(
                check_badge(&check, Some(128 * 1_048_576)),
                ("ok", "Pass", false)
            );
        }
        let warn = json!({ "id": "memory_headroom", "status": "warn" });
        assert_eq!(
            check_badge(&warn, Some(128 * 1_048_576)),
            ("info", "Info", true)
        );
        assert_eq!(check_badge(&warn, None), ("warn", "Warning", false));
    }
}
