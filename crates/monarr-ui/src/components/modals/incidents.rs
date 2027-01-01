//! Manual review for Home incident reports. Local diagnosis is read-only and
//! has no repository, pull request, or deployment capability.
use super::*;

pub(crate) fn incident_status(report: &Value) -> &'static str {
    match s_field(report, &["status"]) {
        "queued" => "Waiting for investigation",
        "researching" => "Investigating",
        "diagnosed" => "Diagnosis ready",
        "failed" => "Investigation failed",
        _ => "Review this report",
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Dismiss,
    Retry,
}

fn expected(report: &Value) -> Value {
    json!({
        "status": s_field(report, &["status"]),
        "pr_number": 0,
        "head_sha": "",
        "updated_at": report["updated_at"],
    })
}

fn outcome(action: Action, response: &Value) -> Option<&'static str> {
    if response["ok"].as_bool() != Some(true) {
        return None;
    }
    match action {
        Action::Dismiss if response["dismissed"].as_bool() == Some(true) => {
            Some("Report dismissed")
        }
        Action::Retry if response["queued"].as_bool() == Some(true) => Some("Investigation queued"),
        _ => None,
    }
}

fn submit(app: AppState, busy: RwSignal<bool>, action: Action) {
    if busy.get_untracked() || app.incognito.get_untracked() {
        return;
    }
    let Some(review) = app.incident_target.get_untracked() else {
        return;
    };
    let report = &review.report;
    let id = s_field(report, &["id"]);
    if id.trim().is_empty() {
        return;
    }
    let guard = expected(report);
    let op = if action == Action::Dismiss {
        "dismiss"
    } else {
        "retry"
    };
    let path = format!("/api/v1/assistant/incidents/{op}");
    let body = json!({ "id": id, "expected": guard });
    busy.set(true);
    spawn_req_res(
        "POST",
        path,
        Some(body),
        Box::new(move |result| {
            if busy.try_set(false).is_none() {
                let _ = app.incident_target.try_set(None);
            }
            let confirmed = result
                .as_ref()
                .ok()
                .and_then(|reply| outcome(action, reply));
            let (kind, message) = if let Some(message) = confirmed {
                ("ok", message)
            } else {
                let code = result.err().map(|error| error.status).unwrap_or_default();
                (
                    "warn",
                    match code {
                        409 | 412 => "The report changed. Review it again.",
                        401 | 403 => {
                            "This action is unavailable. Check your access and diagnosis settings."
                        }
                        _ => {
                            "Couldn’t confirm the change. Check the updated report before trying again."
                        }
                    },
                )
            };
            app.toast(kind, message);
            app.trigger_refresh();
        }),
    );
}

pub(super) fn dialog(app: AppState) -> AnyView {
    dom::dyn_v(move || {
        let Some(review) = app.incident_target.get() else {
            return dom::empty();
        };
        if app.incognito.get() {
            return dom::empty();
        }
        let busy = dom::sig_bool(false);
        let prompt = RwSignal::new(None::<Action>);
        dom::dyn_v(move || {
            let inc = &review.report;
            let status = s_field(inc, &["status"]);
            let name = "Incident details";
            let summary = vec![
                dom::strong_cls(
                    "sensitive-text brk-word",
                    s_field(inc, &["title", "summary", "error"]).to_string(),
                ),
                dom::div_s("field-hint", incident_status(inc)),
            ];
            let mut body = vec![dom::el("stack g-8", summary)];
            let mut foot = Vec::new();
            if let Some(action) = prompt.get() {
                let (warning, label) = if action == Action::Dismiss {
                    (
                        "This hides the report for everyone and discards any pending diagnosis. The underlying issue can still occur.",
                        "Confirm dismissal",
                    )
                } else {
                    (
                        "This clears the current diagnosis and asks local diagnosis to investigate again.",
                        "Confirm retry",
                    )
                };
                body.push(dom::div_s("banner warn", warning));
                foot.push(dom::btn_dis_fn(
                    "btn",
                    "Back",
                    Box::new(move || busy.get()),
                    "",
                    Box::new(move || prompt.set(None)),
                ));
                foot.push(dom::btn_busy_lbl(
                    "btn danger",
                    label,
                    "Working…",
                    Box::new(move || busy.get()),
                    Box::new(move || submit(app, busy, action)),
                ));
            } else {
                for (key, field) in [("verdict", "root_cause"), ("verification", "summary")] {
                    if let Some(message) = inc[key][field].as_str().filter(|s| !s.trim().is_empty())
                    {
                        body.push(dom::div_t("sensitive-text brk-word", message.to_string()));
                    }
                }
                body.push(dom::details_box(
                    "work-disclosure",
                    "",
                    dom::text("Technical details"),
                    vec![sk::structured(inc.clone(), "", true)],
                ));
                if !s_field(inc, &["id"]).is_empty() {
                    foot.push(dom::btn_dis_fn(
                        "btn",
                        "Dismiss report",
                        Box::new(move || busy.get()),
                        "",
                        Box::new(move || prompt.set(Some(Action::Dismiss))),
                    ));
                    if matches!(status, "diagnosed" | "failed") {
                        foot.push(dom::btn_dis_fn(
                            "btn",
                            "Retry investigation",
                            Box::new(move || busy.get()),
                            "",
                            Box::new(move || prompt.set(Some(Action::Retry))),
                        ));
                    }
                }
            }
            let close = move || {
                if !busy.get_untracked() {
                    app.incident_target.set(None);
                }
            };
            modal_shell(
                "backdrop confirm-layer",
                "modal-card narrow",
                name,
                Box::new(close),
                vec![
                    h3_el("", name.to_string()),
                    dom::btn_dis_fn(
                        "btn sm",
                        "Close",
                        Box::new(move || busy.get()),
                        "",
                        Box::new(close),
                    ),
                ],
                body,
                Some(foot),
            )
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_incident_actions_require_confirmed_receipt() {
        let report = json!({"status":"diagnosed","updated_at":"2026-01-01T00:00:00Z"});
        let guard = expected(&report);
        assert_eq!(guard["status"], json!("diagnosed"));
        assert_eq!(guard["updated_at"], json!("2026-01-01T00:00:00Z"));
        assert_eq!(
            outcome(Action::Dismiss, &json!({"ok":true,"dismissed":true})),
            Some("Report dismissed")
        );
        assert_eq!(
            outcome(Action::Retry, &json!({"ok":true,"queued":true})),
            Some("Investigation queued")
        );
        assert!(outcome(Action::Retry, &json!({"ok":false,"queued":true})).is_none());
        assert!(outcome(Action::Dismiss, &json!({"ok":true})).is_none());
    }
}
