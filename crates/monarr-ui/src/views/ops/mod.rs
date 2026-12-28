mod automation;
pub(super) mod cleanup;
mod guardian;
mod plex;
mod rule;
pub(super) mod storage;

use crate::api::{b_field, s_field};
use crate::components::dom;
use crate::components::modals::ui_kit as k;
use crate::json_lite::{json, Map, Value};
use crate::state::{
    canonical_mod_id, parse_module_status, AppState, LiveTvSubTab, ModuleStatus, OpsTab, Route,
    SettingsTab,
};
use automation::automation_workspace;
use guardian::guardian_workspace;
use leptos::prelude::*;
use plex::plex_workspace;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_CTRL_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_ctrl_id(prefix: &str) -> String {
    let n = NEXT_CTRL_ID.fetch_add(1, Ordering::Relaxed);
    crate::api::sbuf!(prefix, "-", n)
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

pub(crate) fn transcode_job_eligible(job: &Value) -> bool {
    s_field(job, &["job_kind"]) == "transcode"
        && matches!(s_field(job, &["status"]), "queued" | "pending" | "ready")
}

pub(crate) fn plex_is_direct_stream(decision: &str) -> bool {
    matches!(
        decision.trim().to_ascii_lowercase().as_str(),
        "copy" | "directstream" | "direct stream" | "direct_stream"
    )
}

pub(crate) fn parent_dir_for_plex_scan(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let sep = if trimmed.contains('\\') && !trimmed.contains('/') {
        '\\'
    } else {
        '/'
    };
    let clean = trimmed.trim_end_matches(sep);
    if clean.is_empty() {
        return trimmed.to_string();
    }
    match clean.rsplit_once(sep) {
        Some(("", _)) => sep.to_string(),
        Some((dir, _)) => dir.to_string(),
        None => String::new(),
    }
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
    // A successful preview request can report an unsafe handoff or skip
    // unsupported selections. Neither result authorizes the live operation.
    let Some(verdict) = out.pointer("/writer_fence/verdict") else {
        return false;
    };
    let returned = crate::api::arr_field(out, &["domains"]);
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
            returned.iter().any(|d| {
                d.as_str()
                    .is_some_and(|v| super::transition::normalize_domain(v) == *name)
            })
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
        dom::progress_bar_i(tone, now)
    } else {
        dom::progress_bar(clamped, track_cls, tone, now, max)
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

#[cfg(test)]
mod ops_helper_tests {
    use super::*;

    #[test]
    fn redaction_detection_catches_partial_and_full() {
        assert!(url_has_redaction("[REDACTED_URL]"));
        assert!(url_has_redaction(
            "https://tracker.tld/api?apikey=[REDACTED]"
        ));
        assert!(url_has_redaction("https://[REDACTED]@tracker.tld/api"));
        assert!(!url_has_redaction("https://tracker.tld/api?t=search"));
    }

    #[test]
    fn qbit_fleet_patch_keeps_the_selected_download_backend() {
        let empty = qbit_fleet_patch(&[]);
        assert!(empty["clients"].get("default_backend").is_none());
        assert!(empty["clients"]["qbittorrent"].is_null());
        assert_eq!(
            empty["clients"]["qbittorrent_instances"]
                .as_array()
                .unwrap()
                .len(),
            0
        );

        let one = qbit_fleet_patch(&[json!({"id": "primary"})]);
        assert!(one["clients"].get("default_backend").is_none());
        assert_eq!(
            one["clients"]["qbittorrent"]["id"].as_str(),
            Some("primary")
        );
    }

    #[test]
    fn numeric_parsers_reject_invalid_instead_of_null() {
        assert_eq!(parse_opt_u64("", "Max QPH", false), Ok(None));
        assert_eq!(parse_opt_u64("150", "Max QPH", false), Ok(Some(150)));
        assert!(parse_opt_u64("15o", "Max QPH", false).is_err());
        assert!(parse_opt_u64("0", "Max QPH", false).is_err());
        assert_eq!(parse_opt_u64("0", "Reserve", true), Ok(Some(0)));
        assert!(parse_opt_f64("-1.5", "Min Ratio", true).is_err());
        assert!(parse_opt_f64("NaN", "Min Ratio", true).is_err());
        assert_eq!(parse_opt_f64("1.5", "Min Ratio", true), Ok(Some(1.5)));
        assert!(parse_req_http_url("ftp://example.invalid", "URL").is_err());
        assert!(parse_req_http_url("https://example.invalid", "URL").is_ok());
    }

    #[test]
    fn transcode_job_filter_requires_kind_and_eligible_status() {
        assert!(!transcode_job_eligible(
            &json!({"job_kind": "transcode", "status": "succeeded"})
        ));
        assert!(!transcode_job_eligible(
            &json!({"job_kind": "media_transcode", "status": "queued"})
        ));
        assert!(!transcode_job_eligible(
            &json!({"job_kind": "transcode", "status": "cancelled"})
        ));
        assert!(transcode_job_eligible(
            &json!({"job_kind": "transcode", "status": "queued"})
        ));
        assert!(transcode_job_eligible(
            &json!({"job_kind": "transcode", "status": "pending"})
        ));
        assert!(transcode_job_eligible(
            &json!({"job_kind": "transcode", "status": "ready"})
        ));
    }

    #[test]
    fn plex_direct_stream_and_parent_dir_helpers() {
        assert!(plex_is_direct_stream("Direct Stream"));
        assert!(plex_is_direct_stream("directstream"));
        assert!(plex_is_direct_stream("direct_stream"));
        assert!(plex_is_direct_stream("copy"));
        assert!(!plex_is_direct_stream("Direct Play"));
        assert_eq!(
            parent_dir_for_plex_scan("/media/Movies/Foo/Foo.mkv"),
            "/media/Movies/Foo"
        );
        assert_eq!(
            parent_dir_for_plex_scan("C:\\Media\\Show\\ep.mkv"),
            "C:\\Media\\Show"
        );
        assert_eq!(parent_dir_for_plex_scan("/top.mkv"), "/");
    }

    #[test]
    fn trash_and_transition_preview_guards() {
        assert!(!trash_preview_ready(&Value::Null, "b1"));
        assert!(!trash_preview_ready(
            &json!({"bundle_id": "b1", "dry_run": true}),
            "b1"
        ));
        assert!(!trash_preview_ready(
            &json!({"bundle_id": "b2", "dry_run": true, "review_id": "r1"}),
            "b1"
        ));
        assert!(trash_preview_ready(
            &json!({"bundle_id": "b1", "dry_run": true, "review_id": "r1"}),
            "b1"
        ));
        let d_a = vec!["tv".to_string()];
        let d_ab = vec!["tv".to_string(), "movies".to_string()];
        assert!(!transition_cutover_preview_ok(&Value::Null, &d_a, &d_a));
        assert!(!transition_cutover_preview_ok(
            &json!({"dry_run": true}),
            &d_ab,
            &d_a
        ));
        assert!(!transition_cutover_preview_ok(
            &json!({"dry_run":true}),
            &d_a,
            &d_a
        ));
        let mut result = json!({"dry_run":true,"domains":["tv"],"writer_fence":{"next_generation":1,"plan_digest":"abc","verdict":{"allowed":true,"blockers":[]}}});
        assert!(transition_cutover_preview_ok(&result, &d_a, &d_a));
        assert!(!transition_cutover_preview_ok(&result, &d_ab, &d_ab));
        result["writer_fence"]["verdict"]["allowed"] = json!(false);
        assert!(!transition_cutover_preview_ok(&result, &d_a, &d_a));
        result["writer_fence"]["verdict"]["allowed"] = json!(true);
        result["writer_fence"]["verdict"]["blockers"] = json!(["Missing access"]);
        assert!(!transition_cutover_preview_ok(&result, &d_a, &d_a));
        assert!(!transition_rollback_preview_ok(&Value::Null, "s1", "s1"));
        assert!(!transition_rollback_preview_ok(
            &json!({"dry_run": true}),
            "s2",
            "s1"
        ));
        assert!(!transition_rollback_preview_ok(
            &json!({"dry_run":true,"snapshot_id":"s2"}),
            "s1",
            "s1"
        ));
        assert!(transition_rollback_preview_ok(
            &json!({"dry_run":true,"snapshot_id":"s1"}),
            "s1",
            "s1"
        ));
    }
}

fn tab_btn_kids(
    selected: Box<dyn Fn() -> bool + Send + Sync>,
    on_click: Box<dyn Fn()>,
    kids: Vec<AnyView>,
) -> AnyView {
    let sel = std::sync::Arc::new(selected);
    let s1 = sel.clone();
    view! {
        <button
            class=move || if sel() { "seg-btn active if-c g-6" } else { "seg-btn if-c g-6" }
            type="button"
            role="tab"
            aria-selected=move || if s1() { "true" } else { "false" }
            on:click=move |_| on_click()
        >{kids}</button>
    }
    .into_any()
}

fn btn_expanded_kids(
    cls: Box<dyn Fn() -> &'static str + Send + Sync>,
    expanded: Box<dyn Fn() -> bool + Send + Sync>,
    on_click: Box<dyn Fn()>,
    kids: Vec<AnyView>,
) -> AnyView {
    view! {
        <button
            class=cls
            type="button"
            aria-expanded=move || if expanded() { "true" } else { "false" }
            on:click=move |_| on_click()
        >{kids}</button>
    }
    .into_any()
}

pub(super) fn manage_nav(app: AppState) -> AnyView {
    let has_tv = Memo::new(move |_| {
        app.is_module_compiled("live-tv")
            || matches!(app.route.get(), Route::Ops(OpsTab::LiveTv(_)))
    });
    dom::dyn_v(move || {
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
                dom::subnav_tab(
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
        dom::el2(
            "subnav-bar",
            picker,
            dom::el_role(
                "subnav-tabs",
                "navigation",
                "Manage sections".into(),
                false,
                buttons,
            ),
        )
    })
}

/// Distinguish an unavailable feature from one the user can enable in Setup.
fn inactive_feature(
    app: AppState,
    id: &'static str,
    name: &'static str,
    purpose: &'static str,
    action: &'static str,
) -> AnyView {
    let (loading, status) = app.modules.with(|rows| {
        let row = rows
            .iter()
            .find(|row| canonical_mod_id(s_field(row, &["id", "name"])).eq_ignore_ascii_case(id));
        (rows.is_empty(), row.map(parse_module_status))
    });
    let (label, detail) = match status {
        None if loading => (
            "Checking",
            "Waiting for the server to report available features.",
        ),
        None => (
            "Status unavailable",
            "The server did not report this feature. Refresh to check again.",
        ),
        Some(ModuleStatus::NotCompiled) => (
            "Not included",
            "You need a version of Monarr with this feature installed.",
        ),
        Some(ModuleStatus::Disabled) => ("Off", purpose),
        Some(ModuleStatus::Starting) => ("Starting", "Wait for startup to finish, then refresh."),
        Some(ModuleStatus::Stopping) => (
            "Stopping",
            "Wait for shutdown to finish before changing settings.",
        ),
        Some(ModuleStatus::Failed) => (
            "Failed to start",
            "Open Setup to see what prevented this feature from starting.",
        ),
        _ => (
            "Blocked",
            "Check the requirements in Setup. Another service needs attention.",
        ),
    };
    let next = match status {
        Some(ModuleStatus::NotCompiled) => dom::empty(),
        None | Some(ModuleStatus::Starting | ModuleStatus::Stopping) => {
            dom::btn("btn", "Refresh", move || app.trigger_refresh())
        }
        _ => dom::btn("btn primary", action, move || app.open_modules(id)),
    };
    dom::el3(
        "card workspace-empty",
        dom::h3_t("", format!("{name} · {label}")),
        dom::p_s("workspace-description", detail),
        next,
    )
}

#[component]
pub fn OpsView(tab: Signal<OpsTab>) -> impl IntoView {
    let app = expect_context::<AppState>();
    let live_tv = Memo::new(move |_| app.module_active("live-tv"));
    let body =
        k::dyn_v(Box::new(move || match tab.get() {
            OpsTab::Guardian => guardian_workspace(),
            OpsTab::Automation => automation_workspace(),
            OpsTab::Plex => plex_workspace(),
            OpsTab::LiveTv(sub) => {
                if !live_tv.get() {
                    let notice = inactive_feature(
                    app, "live-tv", "Live TV",
                    "Turn on Live TV to add a provider, browse channels and schedule recordings.",
                    "Open Live TV setup",
                );
                    return k::div("page-wrap", vec![notice]);
                }
                let sub_sig = Signal::derive(move || match tab.get() {
                    OpsTab::LiveTv(cur) => cur,
                    _ => sub,
                });
                view! { <crate::views::livetv::LiveTvWorkspace sub=sub_sig /> }.into_any()
            }
        }));

    k::div("", vec![manage_nav(app), body])
}
