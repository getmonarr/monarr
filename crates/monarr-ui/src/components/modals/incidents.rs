//! Manual review for Home reports. Repository actions belong to the optional
//! helper. A local diagnosis has no pull request or deployment capability.
use super::*;

pub(crate) fn incident_status(report: &Value) -> &'static str {
    match s_field(report, &["status"]) {
        "remediated"
            if !incident_has_pr(report).2 && !incident_str(report, "branch").is_empty() =>
        {
            "Fix saved on a local branch"
        }
        "queued" => "Waiting for investigation",
        "researching" => "Investigating",
        "diagnosed" => "Diagnosis ready",
        "remediating" => "Preparing a fix",
        "pr_open" | "remediated" => "Fix proposed",
        "verifying" => "Checking the proposed fix",
        "verified_pass" => "Checks passed",
        "verified_fail" => "Checks failed",
        "pr_merged" => "Merged · deployment unconfirmed",
        "needs_repo_auth" => "GitHub sign-in needed",
        "failed" => "Investigation failed",
        _ => "Review this report",
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Dismiss,
    Retry,
    Merge,
}

fn expected(report: &Value, number: i64) -> Value {
    let status = s_field(report, &["status"]);
    if report["native_incident"].as_bool() == Some(true) {
        json!({"status":status,"pr_number":0,"head_sha":"","updated_at":report["updated_at"]})
    } else {
        json!({"status":status,"pr_number":number,"head_sha":incident_str(report,"head_sha"),"pr_url":incident_str(report,"pr_url")})
    }
}

// Match the helper's canonical URL shape, including GitHub Enterprise hosts.
// The helper checks the URL, number and commit again against the live checkout.
fn reviewed_url(report: &Value, number: i64) -> Option<&str> {
    let href = incident_str(report, "pr_url");
    let mut parts = href.strip_prefix("https://")?.split('/');
    for extra in [".-", "-", "_.-"] {
        let part = parts.next()?;
        if part.is_empty()
            || matches!(part, "." | "..")
            || !part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
        {
            return None;
        }
    }
    (number > 0
        && parts.next()? == "pull"
        && parts.next()? == number.to_string()
        && parts.next().is_none())
    .then_some(href)
}

fn retry_closes_pr(report: &Value) -> bool {
    report["status"].as_str() == Some("verified_fail") && incident_has_pr(report).2
}

fn target_known(report: &Value, number: i64) -> bool {
    reviewed_url(report, number).is_some() && !incident_str(report, "head_sha").trim().is_empty()
}

fn merge_allowed(report: &Value, allowed: bool, number: i64) -> bool {
    let sha = incident_str(report, "head_sha");
    allowed
        && target_known(report, number)
        && report["native_incident"].as_bool() != Some(true)
        && report["status"].as_str() == Some("verified_pass")
        && report["verification"]["status"].as_str() == Some("pass")
        && report["verification"]["head_sha"].as_str() == Some(sha)
}

fn outcome(action: Action, response: &Value, number: i64) -> Option<&'static str> {
    if response["ok"].as_bool() != Some(true) {
        return None;
    }
    match action {
        Action::Dismiss if response["dismissed"].as_bool() == Some(true) => {
            Some("Report dismissed")
        }
        Action::Retry if response["queued"].as_bool() == Some(true) => Some("Investigation queued"),
        Action::Merge
            if response["merged"].as_bool() == Some(true)
                && response["pr_number"].as_i64() == Some(number) =>
        {
            Some("Pull request merged. Deployment is separate.")
        }
        _ => None,
    }
}

fn submit(app: AppState, busy: RwSignal<bool>, action: Action, phrase: &str) {
    if busy.get_untracked() || app.incognito.get_untracked() {
        return;
    }
    let Some(review) = app.pr_merge_target.get_untracked() else {
        return;
    };
    let report = &review.report;
    let id = s_field(report, &["id"]);
    let (_, number, _) = incident_has_pr(report);
    let may_close = action == Action::Retry && retry_closes_pr(report);
    if id.trim().is_empty()
        || (may_close && !target_known(report, number))
        || (action == Action::Merge && !merge_allowed(report, review.allow_ui_merge, number))
    {
        return;
    }
    let guard = expected(report, number);
    let (path, body) = match action {
        Action::Merge => {
            let mut body = json!({"head_sha":incident_str(report,"head_sha"),"expected":guard});
            if !phrase.is_empty() {
                body["confirm_phrase"] = json!(phrase);
            }
            (
                format!("/api/v1/assistant/incidents/{}/merge", url_encode(id)),
                body,
            )
        }
        Action::Dismiss | Action::Retry => {
            let op = if action == Action::Dismiss {
                "dismiss"
            } else {
                "retry"
            };
            (
                format!("/api/v1/assistant/incidents/{op}"),
                json!({"id":id,"expected":guard}),
            )
        }
    };
    busy.set(true);
    spawn_req_res(
        "POST",
        path,
        Some(body),
        Box::new(move |result| {
            if busy.try_set(false).is_none() {
                let _ = app.pr_merge_target.try_set(None);
            }
            let confirmed = result
                .as_ref()
                .ok()
                .and_then(|reply| outcome(action, reply, number));
            let (kind, message) = if let Some(message) = confirmed {
                ("ok", message)
            } else {
                let code = result.err().map(|error| error.status).unwrap_or_default();
                ("warn",match code {
                _ if may_close => "Retry unconfirmed. Check the pull request on GitHub and refresh this report.",
                409 | 412 => "The report or pull request changed. Review it again.",
                401 | 403 => "This action is unavailable. Check your access and the assistant settings.",
                _ if action==Action::Merge => "Merge unconfirmed. Check the pull request on GitHub before trying again.",
                _ => "Couldn’t confirm the change. Check the updated report before trying again.",
            })
            };
            app.toast(kind, message);
            app.trigger_refresh();
        }),
    );
}

fn retry_warning(report: &Value, number: i64) -> String {
    if report["native_incident"].as_bool() == Some(true) {
        "This clears the current diagnosis and asks the local assistant to investigate again."
            .into()
    } else if retry_closes_pr(report) {
        format!("This clears the checks and asks GitHub to close pull request #{number} with a comment. The previous request may close even if the new investigation cannot start.")
    } else {
        "This clears earlier checks and starts another investigation. Automatic repair settings still apply.".into()
    }
}

fn dismiss_warning(report: &Value) -> &'static str {
    if report["native_incident"].as_bool() == Some(true) {
        "This hides the report for everyone and discards any pending diagnosis. The underlying issue can still occur."
    } else {
        "This hides the report for everyone and clears its TV alerts. Work already underway can continue."
    }
}

pub(super) fn dialog(app: AppState) -> AnyView {
    dom::dyn_v(move || {
        let Some(review) = app.pr_merge_target.get() else {
            return dom::empty();
        };
        if app.incognito.get() {
            return dom::empty();
        }
        let busy = dom::sig_bool(false);
        let prompt = RwSignal::new(None::<Action>);
        dom::dyn_v(move || {
            let inc = &review.report;
            let (_, number, has_pr) = incident_has_pr(inc);
            let status = s_field(inc, &["status"]);
            let name = if has_pr {
                "Review proposed fix"
            } else {
                "Incident details"
            };
            let mut summary = vec![
                dom::strong_cls(
                    "sensitive-text brk-word",
                    s_field(inc, &["title", "summary", "error"]).to_string(),
                ),
                dom::div_s("field-hint", incident_status(inc)),
            ];
            let impact = incident_str(inc, "blast_radius");
            if has_pr {
                if number > 0 {
                    let suffix = match impact {
                        "high" => " · High impact",
                        "medium" => " · Medium impact",
                        "low" => " · Low impact",
                        _ => "",
                    };
                    summary.push(dom::div_t(
                        "field-hint",
                        format!("Pull request #{number}{suffix}"),
                    ));
                }
                if let Some(url) = reviewed_url(inc, number) {
                    summary.push(dom::ext_link(
                        "btn sm",
                        url.to_string(),
                        "Open pull request",
                    ));
                } else {
                    summary.push(dom::div_s("banner warn","This report has no verified pull request link. Check the repository on GitHub."));
                }
            } else if status == "remediated" {
                let branch = incident_str(inc, "branch");
                if !branch.trim().is_empty() {
                    summary.push(dom::div_t(
                        "sensitive-text brk-word",
                        format!("Branch {branch}. Review it in your repository before deploying."),
                    ));
                }
            }
            let mut body = vec![dom::el("stack g-8", summary)];
            let mut foot = Vec::new();
            if let Some(action) = prompt.get() {
                let (warning, label) = if action == Action::Dismiss {
                    (dismiss_warning(inc).to_string(), "Confirm dismissal")
                } else {
                    (retry_warning(inc, number), "Confirm retry")
                };
                body.push(dom::div_t("banner warn", warning));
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
                    Box::new(move || submit(app, busy, action, "")),
                ));
            } else {
                for (key, field) in [("verdict", "root_cause"), ("verification", "summary")] {
                    if let Some(message) = inc[key][field].as_str().filter(|s| !s.trim().is_empty())
                    {
                        body.push(dom::div_t("sensitive-text brk-word", message.to_string()));
                    }
                }
                if let Some(patch) = inc["repair"]["diff_preview"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                {
                    body.push(dom::details_box(
                        "work-disclosure",
                        "",
                        dom::text("Review changes"),
                        vec![
                            dom::div_s(
                                "field-hint",
                                "Preview only. Review the full changes in your repository.",
                            ),
                            dom::pre_code(patch.to_string()),
                        ],
                    ));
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
                    if retry_closes_pr(inc) && !target_known(inc, number) {
                        body.push(dom::div_s("field-hint", "Retry needs a verified pull request and commit because it can close the pull request."));
                    } else if matches!(
                        status,
                        "diagnosed" | "failed" | "verified_fail" | "needs_repo_auth"
                    ) {
                        foot.push(dom::btn_dis_fn(
                            "btn",
                            "Retry investigation",
                            Box::new(move || busy.get()),
                            "",
                            Box::new(move || prompt.set(Some(Action::Retry))),
                        ));
                    }
                    if merge_allowed(inc, review.allow_ui_merge, number) {
                        merge_controls(app, busy, number, impact, &mut body, &mut foot);
                    } else if status == "verified_pass" {
                        body.push(dom::div_s("banner info",if review.allow_ui_merge {
                            "The checks do not confirm this pull request’s current revision. Check the latest results on GitHub."
                        } else {
                            "Merging from Monarr is off. Review the pull request on GitHub."
                        }));
                    }
                }
            }
            let close = move || {
                if !busy.get_untracked() {
                    app.pr_merge_target.set(None);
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

fn merge_controls(
    app: AppState,
    busy: RwSignal<bool>,
    number: i64,
    impact: &str,
    body: &mut Vec<AnyView>,
    foot: &mut Vec<AnyView>,
) {
    let ack = dom::sig_bool(false);
    let phrase = dom::sig_str("");
    let required = if matches!(impact, "low" | "medium") {
        String::new()
    } else {
        format!("merge #{number}")
    };
    body.push(dom::div_s("banner warn","GitHub will combine the changes into one commit, merge it and delete the source branch. Deployment is separate."));
    body.push(k::check(
        "I reviewed the changes and the checks for this revision.",
        ack,
    ));
    if !required.is_empty() {
        let label = required.clone();
        body.push(view! {
            <label class="field">
                <span class="field-label">{format!("Type {label} to confirm")}</span>
                <input type="text" placeholder=label autocomplete="off" disabled=move || busy.get()
                    prop:value=move || phrase.get() on:input=move |ev| phrase.set(event_target_value(&ev))/>
            </label>
        }.into_any());
    }
    let confirm = required.clone();
    foot.push(dom::btn_dyn(
        || "btn primary",
        move || busy.get() || !ack.get() || phrase.get().trim() != required,
        move || {
            if busy.get() {
                "Merging…".to_string()
            } else {
                format!("Merge pull request #{number}")
            }
        },
        move || {
            if ack.get_untracked() && phrase.get_untracked().trim() == confirm {
                submit(app, busy, Action::Merge, &confirm);
            }
        },
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incident_merge_requires_current_checks_permission_and_confirmed_receipt() {
        let mut report = json!({"status":"verified_pass","pr_number":42,"head_sha":"abc","verification":{"status":"pass","head_sha":"abc"}});
        assert!(!merge_allowed(&report, true, 42));
        report["pr_url"] = json!("https://github.com/orchid/demo/pull/42");
        assert!(merge_allowed(&report, true, 42));
        assert_eq!(expected(&report, 42)["pr_url"], report["pr_url"]);
        assert!(!merge_allowed(&report, true, 41));
        assert!(!merge_allowed(&report, false, 42));
        assert!(!merge_allowed(&report, true, 0));
        report["verification"]["head_sha"] = json!("previous");
        assert!(!merge_allowed(&report, true, 42));
        assert!(outcome(
            Action::Merge,
            &json!({"ok":true,"merged":true,"pr_number":41}),
            42
        )
        .is_none());
        assert!(outcome(Action::Retry, &json!({"ok":false,"queued":true}), 42).is_none());
        assert!(outcome(Action::Dismiss, &json!({"ok":true}), 42).is_none());
    }
}
