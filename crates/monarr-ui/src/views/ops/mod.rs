mod automation;
pub(super) mod cleanup;
mod guardian;
mod plex;
mod rule;
pub(super) mod storage;

use crate::api::s_field;
use crate::components::dom;
use crate::components::modals::ui_kit as k;
#[cfg(test)]
use crate::json_lite::json;
use crate::json_lite::Value;
use crate::state::{canonical_mod_id, parse_module_status, AppState, ModuleStatus, OpsTab};
pub(crate) use crate::views::shared::{
    div_safe_title, manage_nav, next_ctrl_id, parse_opt_f64, parse_opt_u64, parse_req_http_url,
    parse_req_i64, parse_req_u64, progress_bar_aria, qbit_fleet_patch, role_tabpanel,
    span_safe_title, transition_cutover_preview_ok, transition_rollback_preview_ok,
    trash_preview_ready, url_has_redaction,
};
use automation::automation_workspace;
use guardian::guardian_workspace;
use leptos::prelude::*;
use plex::plex_workspace;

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
