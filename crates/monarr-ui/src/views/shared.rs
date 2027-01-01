use crate::api::{arr_field, b_field, i_field, s_field};
use crate::components::dom::{self as d, IconKind};
use crate::json_lite::{json, Map, Value};
use crate::state::{AppState, LiveTvSubTab, OpsTab, Route, SettingsTab};
use leptos::prelude::*;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_CTRL_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_ctrl_id(prefix: &str) -> String {
    let n = NEXT_CTRL_ID.fetch_add(1, Ordering::Relaxed);
    crate::api::sbuf!(prefix, "-", n)
}

pub(crate) fn normalize_domain(raw: &str) -> String {
    let t = raw.trim().to_ascii_lowercase();
    if t == "crossseed" || t == "cross-seed" {
        "cross_seed".to_string()
    } else {
        t
    }
}

pub(crate) fn span_safe_title(
    app: AppState,
    cls: &'static str,
    tip: String,
    text: String,
) -> AnyView {
    view! {
        <span
            class=cls
            title=move || if app.incognito.get() { String::new() } else { tip.clone() }
        >{text}</span>
    }
    .into_any()
}

pub(crate) fn div_safe_title(
    app: AppState,
    cls: &'static str,
    tip: String,
    text: String,
) -> AnyView {
    view! {
        <div
            class=cls
            title=move || if app.incognito.get() { String::new() } else { tip.clone() }
        >{text}</div>
    }
    .into_any()
}

pub(crate) fn url_has_redaction(raw: &str) -> bool {
    let t = raw.trim();
    t == "[REDACTED_URL]" || t.contains("[REDACTED]")
}

pub(crate) fn qbit_fleet_patch(list: &[Value]) -> Value {
    let mut clients_patch = Map::new();
    if let Some(first) = list.first() {
        clients_patch.insert("qbittorrent".into(), first.clone());
        clients_patch.insert(
            "qbittorrent_instances".into(),
            Value::Array(list.iter().skip(1).cloned().collect()),
        );
    } else {
        clients_patch.insert("qbittorrent".into(), Value::Null);
        clients_patch.insert("qbittorrent_instances".into(), Value::Array(Vec::new()));
    }
    json!({ "clients": Value::Object(clients_patch) })
}

pub(crate) fn parse_opt_u64(
    raw: &str,
    field: &str,
    allow_zero: bool,
) -> Result<Option<u64>, String> {
    let t = raw.trim();
    if t.is_empty() {
        return Ok(None);
    }
    let v = t
        .parse::<u64>()
        .map_err(|_| crate::api::fmt_suf(field, " must be a whole number"))?;
    if !allow_zero && v == 0 {
        return Err(crate::api::fmt_suf(field, " must be greater than 0"));
    }
    Ok(Some(v))
}

pub(crate) fn parse_opt_f64(
    raw: &str,
    field: &str,
    allow_zero: bool,
) -> Result<Option<f64>, String> {
    let t = raw.trim();
    if t.is_empty() {
        return Ok(None);
    }
    let v = t
        .parse::<f64>()
        .map_err(|_| crate::api::fmt_suf(field, " must be a valid number"))?;
    if !v.is_finite() || v < 0.0 || (!allow_zero && v == 0.0) {
        let cmp = if allow_zero {
            "0 or greater"
        } else {
            "greater than 0"
        };
        return Err(crate::api::sbuf!(field, " must be ", cmp));
    }
    Ok(Some(v))
}

pub(crate) fn parse_req_u64(
    raw: &str,
    field: &str,
    min: u64,
    max: Option<u64>,
) -> Result<u64, String> {
    let t = raw.trim();
    let v = t
        .parse::<u64>()
        .map_err(|_| crate::api::fmt_suf(field, " must be a whole number"))?;
    if v < min {
        return Err(crate::api::sbuf!(field, " must be at least ", min));
    }
    if let Some(hi) = max {
        if v > hi {
            return Err(crate::api::sbuf!(field, " must be at most ", hi));
        }
    }
    Ok(v)
}

pub(crate) fn parse_req_i64(
    raw: &str,
    field: &str,
    min: Option<i64>,
    max: Option<i64>,
) -> Result<i64, String> {
    let t = raw.trim();
    let v = t
        .parse::<i64>()
        .map_err(|_| crate::api::fmt_suf(field, " must be an integer"))?;
    if let Some(lo) = min {
        if v < lo {
            return Err(crate::api::sbuf!(field, " must be at least ", lo));
        }
    }
    if let Some(hi) = max {
        if v > hi {
            return Err(crate::api::sbuf!(field, " must be at most ", hi));
        }
    }
    Ok(v)
}

pub(crate) fn parse_req_http_url(raw: &str, field: &str) -> Result<String, String> {
    let t = raw.trim();
    if !(t.starts_with("http://") || t.starts_with("https://")) {
        return Err(crate::api::fmt_suf(
            field,
            " must start with http:// or https://",
        ));
    }
    Ok(t.to_string())
}

pub(crate) fn trash_preview_ready(prev: &Value, bundle_id: &str) -> bool {
    !bundle_id.is_empty()
        && s_field(prev, &["bundle_id"]) == bundle_id
        && b_field(prev, &["dry_run"])
        && !s_field(prev, &["review_id", "local_preview_revision"])
            .trim()
            .is_empty()
}

pub(crate) fn transition_cutover_preview_ok(
    out: &Value,
    domains: &[String],
    previewed_domains: &[String],
) -> bool {
    if !b_field(out, &["dry_run"]) || domains.is_empty() || domains != previewed_domains {
        return false;
    }
    let Some(verdict) = out.pointer("/writer_fence/verdict") else {
        return false;
    };
    let returned = arr_field(out, &["domains"]);
    b_field(verdict, &["allowed"])
        && out
            .pointer("/writer_fence/plan_digest")
            .and_then(Value::as_str)
            .is_some_and(|v| !v.is_empty())
        && out
            .pointer("/writer_fence/next_generation")
            .and_then(Value::as_u64)
            .is_some()
        && !b_field(verdict, &["must_hold_both_stopped"])
        && verdict
            .get("blockers")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
        && returned.len() == domains.len()
        && domains.iter().all(|name| {
            returned
                .iter()
                .any(|d| d.as_str().is_some_and(|v| normalize_domain(v) == *name))
        })
}

pub(crate) fn transition_rollback_preview_ok(
    out: &Value,
    snap: &str,
    previewed_snap: &str,
) -> bool {
    let cur = snap.trim();
    b_field(out, &["dry_run"])
        && !cur.is_empty()
        && cur == previewed_snap.trim()
        && s_field(out, &["snapshot_id"]) == cur
}

pub(crate) fn progress_bar_aria(
    pct: f64,
    track_cls: &'static str,
    tone: &'static str,
    now: i64,
    max: i64,
    label: &'static str,
) -> AnyView {
    let clamped = pct.clamp(0.0, 100.0);
    let fill = if max == 100 && track_cls == "progress-track" {
        d::progress_bar_i(tone, now)
    } else {
        d::progress_bar(clamped, track_cls, tone, now, max)
    };
    view! {
        <div
            role="progressbar"
            aria-label=label
            aria-valuemin="0"
            aria-valuemax=max.max(1).to_string()
            aria-valuenow=now.clamp(0, max.max(1)).to_string()
        >
            {fill}
        </div>
    }
    .into_any()
}

pub(crate) fn role_tabpanel(id: &'static str, labelledby: &'static str, child: AnyView) -> AnyView {
    view! {
        <div role="tabpanel" id=id aria-labelledby=labelledby>
            {child}
        </div>
    }
    .into_any()
}

pub(crate) fn manage_nav(app: AppState) -> AnyView {
    let has_tv = Memo::new(move |_| {
        app.is_module_compiled("live-tv")
            || matches!(app.route.get(), Route::Ops(OpsTab::LiveTv(_)))
    });
    d::dyn_v(move || {
        let mut items = vec![
            (Route::Settings(SettingsTab::Setup), "Settings"),
            (
                Route::Requests(crate::state::RequestsTab::Users),
                "Users & invites",
            ),
            (Route::Ops(OpsTab::Guardian), "Seeding protection"),
            (Route::Ops(OpsTab::Automation), "Automation"),
            (Route::Ops(OpsTab::Plex), "Plex"),
        ];
        if has_tv.get() {
            items.push((
                Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Dashboard)),
                "Live TV",
            ));
        }
        let picker = crate::shell::nav::section_picker(app, "Manage", &items);
        let buttons = items
            .into_iter()
            .map(|(target, label)| {
                let selected = target.clone();
                d::subnav_tab(
                    Box::new(move || match &selected {
                        Route::Settings(_) => matches!(app.route.get(), Route::Settings(_)),
                        Route::Ops(OpsTab::LiveTv(_)) => {
                            matches!(app.route.get(), Route::Ops(OpsTab::LiveTv(_)))
                        }
                        _ => app.route.get() == selected,
                    }),
                    label,
                    Box::new(move || app.navigate(target.clone())),
                )
            })
            .collect();
        d::el2(
            "subnav-bar",
            picker,
            d::el_role(
                "subnav-tabs",
                "navigation",
                "Manage sections".into(),
                false,
                buttons,
            ),
        )
    })
}

fn or_dash(s: &str) -> String {
    if s.is_empty() {
        "—".to_string()
    } else {
        s.to_string()
    }
}

pub fn render_whitelist_badges(caps: &Value) -> Vec<AnyView> {
    let av = s_field(caps, &["app_version"]);
    if av.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    if b_field(caps, &["is_prerelease"]) {
        out.push(d::badge_icon(
            "danger",
            "Prerelease Blocked".to_string(),
            IconKind::Alert,
        ));
    }
    let btn_ok = b_field(caps, &["btn_whitelisted"]);
    out.push(d::badge_icon(
        if btn_ok { "ok" } else { "warn" },
        if btn_ok {
            "BTN version compatible"
        } else {
            "BTN Check"
        }
        .to_string(),
        IconKind::Shield,
    ));
    if caps.get("ptp_whitelisted").is_some() {
        let ptp_ok = b_field(caps, &["ptp_whitelisted"]);
        out.push(d::badge_icon(
            if ptp_ok { "ok" } else { "warn" },
            if ptp_ok {
                "PTP version compatible"
            } else {
                "PTP Check"
            }
            .to_string(),
            IconKind::Shield,
        ));
    }
    out
}

pub fn render_ip_audit_card(audit: &Value, on_refresh: Box<dyn Fn()>) -> AnyView {
    let ips = arr_field(audit, &["distinct_ips"]);
    let max_ip = i_field(audit, &["max_allowed"]).max(3) as usize;
    let exceeded = !audit.is_null() && (b_field(audit, &["exceeded"]) || ips.len() > max_ip);
    let tone = if audit.is_null() || ips.is_empty() {
        "info"
    } else if exceeded {
        "danger"
    } else {
        "ok"
    };
    let badge_lbl = if audit.is_null() {
        "Audit Pending".to_string()
    } else if exceeded {
        crate::api::sbuf!(ips.len(), "/", max_ip, " IPs — EXCEEDED")
    } else {
        crate::api::sbuf!(ips.len(), "/", max_ip, " IPs OK")
    };
    let mut kids = vec![d::el2(
        "row",
        d::el2(
            "flex wrap g-6 ai-c",
            d::strong_s("3-IP Fleet Egress Audit (BTN / PTP)"),
            d::badge_icon(
                tone,
                badge_lbl,
                if exceeded {
                    IconKind::Alert
                } else {
                    IconKind::Shield
                },
            ),
        ),
        d::btn_boxed("btn xs", "Refresh Audit".to_string(), false, on_refresh),
    )];
    if exceeded {
        kids.push(d::div_t(
            "banner danger fs-12",
            crate::api::sbuf!(
                "Fleet reports ",
                ips.len(),
                " distinct external IPs (BTN/PTP allow max ",
                max_ip,
                " simultaneous seeding IPs)."
            ),
        ));
    }
    if !ips.is_empty() {
        let chips: Vec<AnyView> = ips
            .iter()
            .filter_map(Value::as_str)
            .map(|ip| d::span_t("badge mono sensitive-text", ip.to_string()))
            .collect();
        kids.push(d::el("flex wrap g-4", chips));
    }
    for w in arr_field(audit, &["warnings"]) {
        if let Some(ws) = w.as_str() {
            kids.push(d::div_t("banner warn fs-12 sensitive-text", ws.to_string()));
        }
    }
    let per = arr_field(audit, &["per_instance"]);
    if !per.is_empty() {
        let rows: Vec<AnyView> = per
            .iter()
            .map(|e| {
                let nm = s_field(e, &["display_name", "instance_id"]);
                let v4 = s_field(e, &["external_ipv4"]);
                let v6 = s_field(e, &["external_ipv6"]);
                let cnt = i_field(e, &["strict_tracker_torrents"]).max(0);
                let trks = arr_field(e, &["strict_trackers"])
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ");
                d::tr_cells(vec![
                    d::td_t("fw-600", nm.to_string()),
                    d::td_t("mono sensitive-text fs-12", or_dash(v4)),
                    d::td_t("mono sensitive-text fs-12", or_dash(v6)),
                    d::td_t("mono", cnt.to_string()),
                    d::td_t("fs-12 field-hint sensitive-text", or_dash(&trks)),
                ])
            })
            .collect();
        kids.push(d::table_wrap(
            &["Instance", "IPv4", "IPv6", "Strict #", "Trackers"],
            "scroll-xs",
            rows,
        ));
    } else if !audit.is_null() {
        kids.push(d::div_s(
            "field-hint",
            "No external seeding IPs detected yet across reachable instances.",
        ));
    }
    d::el("subbox stack g-6", kids)
}

pub fn render_path_verify_report(rep: &Value) -> AnyView {
    if rep.is_null() {
        return d::empty();
    }
    let all_ok = b_field(rep, &["all_ok"]);
    let tested = !arr_field(rep, &["items"]).is_empty()
        && arr_field(rep, &["items"])
            .iter()
            .all(|i| i["hardlink_ok"].as_bool() == Some(true));
    let def_sp = s_field(rep, &["default_save_path"]).to_string();
    let items = arr_field(rep, &["items"]);
    let mut kids = vec![d::el2(
        "row",
        d::badge_icon(
            if all_ok && tested { "ok" } else { "warn" },
            if all_ok && tested {
                "All tested paths and hardlinks passed".to_string()
            } else {
                "Some path or hardlink checks failed or were skipped".to_string()
            },
            if all_ok && tested {
                IconKind::Check
            } else {
                IconKind::Alert
            },
        ),
        if def_sp.is_empty() {
            d::empty()
        } else {
            d::span_t(
                "field-hint mono sensitive-text",
                crate::api::fmt_pre("default: ", &(def_sp)),
            )
        },
    )];
    if !items.is_empty() {
        let rows: Vec<AnyView> = items
            .iter()
            .map(|it| {
                let lbl = s_field(it, &["label"]).to_string();
                let rem = s_field(it, &["remote_path"]).to_string();
                let loc = s_field(it, &["mapped_local_path"]).to_string();
                let exists = b_field(it, &["exists"]);
                let rw = b_field(it, &["readable"]) && b_field(it, &["writable"]);
                let hl = it.get("hardlink_ok").and_then(Value::as_bool);
                let same_fs = it.get("same_device_as_media").and_then(Value::as_bool);
                let err = s_field(it, &["error"]).to_string();
                let (hl_tone, hl_lbl) = match (hl, same_fs) {
                    (Some(true), _) => ("ok", "Hardlink OK"),
                    (Some(false), Some(false)) => ("danger", "EXDEV (Cross-FS)"),
                    (Some(false), _) => ("danger", "Hardlink Fail"),
                    (None, Some(true)) => ("info", "Same FS · Link untested"),
                    (None, Some(false)) => ("warn", "Different FS"),
                    _ => ("info", "N/A"),
                };
                d::tr_cells(vec![
                    d::td_t("fw-600", lbl),
                    d::td_t(
                        "mono sensitive-text fs-12",
                        crate::api::sbuf!(rem, " → ", loc),
                    ),
                    d::td_v(
                        "",
                        d::status_badge(
                            if exists && rw { "ok" } else { "danger" },
                            if exists && rw {
                                "R/W OK"
                            } else if exists {
                                "No Write"
                            } else {
                                "Missing"
                            }
                            .to_string(),
                        ),
                    ),
                    d::td_v("", d::status_badge(hl_tone, hl_lbl.to_string())),
                    d::td_t("field-hint sensitive-text", err),
                ])
            })
            .collect();
        kids.push(d::table_wrap(
            &[
                "Path",
                "Remote → Local",
                "Access",
                "Hardlink / FS",
                "Detail",
            ],
            "scroll-md",
            rows,
        ));
    }
    d::el("subbox stack g-8", kids)
}

pub fn render_instance_diag(diag: &Value) -> AnyView {
    if diag.is_null() {
        return d::empty();
    }
    let st = s_field(diag, &["status"]);
    let tone = match st {
        "healthy" | "ok" => "ok",
        "critical" | "error" => "danger",
        _ => "warn",
    };
    let issues = arr_field(diag, &["issues"]);
    let mut kids = vec![d::el2(
        "row",
        d::badge_icon(
            tone,
            crate::api::fmt_pre(
                "Instance Health: ",
                &(if st.is_empty() { "checked" } else { st }),
            ),
            if tone == "ok" {
                IconKind::Check
            } else {
                IconKind::Alert
            },
        ),
        d::span_t(
            "badge mono",
            crate::api::fmt_suf(&(issues.len()), " diagnostic notice(s)"),
        ),
    )];
    if issues.is_empty() {
        kids.push(d::div_s(
            "field-hint",
            "No connectivity, VPN, disk, I/O overload, or whitelist issues detected.",
        ));
    } else {
        for iss in issues {
            let sev = s_field(iss, &["severity"]);
            let code = s_field(iss, &["code"]).to_string();
            let sum = s_field(iss, &["summary"]).to_string();
            let act = s_field(iss, &["suggested_action"]).to_string();
            let itone = if sev.eq_ignore_ascii_case("critical") || sev.eq_ignore_ascii_case("high")
            {
                "danger"
            } else if sev.eq_ignore_ascii_case("warning") || sev.eq_ignore_ascii_case("warn") {
                "warn"
            } else {
                "info"
            };
            let mut row_kids = vec![d::el2(
                "flex wrap g-6",
                d::status_badge(itone, code),
                d::strong_cls("sensitive-text", sum),
            )];
            if !act.is_empty() {
                row_kids.push(d::div_t(
                    "field-hint sensitive-text",
                    crate::api::fmt_pre("Recovery: ", &(act)),
                ));
            }
            kids.push(d::el("subbox stack g-4", row_kids));
        }
    }
    d::el("subbox stack g-8", kids)
}
