use super::{
    format_time_badge, humanize_job_kind, job_filter_bucket, job_status_meta, open_confirm,
    JobCounts, WorkerState,
};
use crate::api::{arr_field, b_field, i_field, s_field, spawn_req_res, url_encode};
use crate::components::dom as d;
use crate::json_lite::{json, Value};
use crate::state::AppState;
use leptos::prelude::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

fn extract_job_target(job: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(d) = job.get("detail_json") {
        let primary = s_field(
            d,
            &[
                "title",
                "name",
                "file_name",
                "source_path",
                "file_path",
                "path",
                "artwork_url",
                "thumbnail_url",
                "fanart_url",
            ],
        );
        if !primary.is_empty() {
            parts.push(primary.to_string());
        }
        let ep_code = s_field(d, &["episode_code"]);
        if !ep_code.is_empty() {
            parts.push(ep_code.to_string());
        } else {
            let season = i_field(d, &["season"]);
            let episode = i_field(d, &["episode"]);
            if season > 0 || episode > 0 {
                parts.push(crate::api::sbuf!(
                    "S",
                    crate::api::PadVal(&season, 2),
                    "E",
                    crate::api::PadVal(&episode, 2)
                ));
            }
        }
        let lang = s_field(d, &["language", "lang"]);
        if !lang.is_empty() {
            parts.push(crate::api::fmt_pre("lang: ", &lang));
        } else {
            let langs: Vec<&str> = arr_field(d, &["missing_languages", "languages"])
                .iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .collect();
            if !langs.is_empty() {
                parts.push(crate::api::fmt_pre("langs: ", &langs.join(", ")));
            }
        }
        let target_codec = s_field(d, &["target_codec"]);
        if !target_codec.is_empty() {
            parts.push(crate::api::fmt_pre("codec: ", &target_codec));
        }
        if parts.is_empty() {
            let fallback = s_field(
                d,
                &["item_id", "catalog_item_id", "track_id", "detail", "reason"],
            );
            if !fallback.is_empty() {
                parts.push(fallback.to_string());
            }
        }
    }
    if parts.is_empty() {
        let cat_id = s_field(job, &["catalog_item_id"]);
        let mf_id = s_field(job, &["media_file_id"]);
        if !cat_id.is_empty() {
            parts.push(crate::api::fmt_pre("Item: ", &cat_id));
        }
        if !mf_id.is_empty() {
            parts.push(crate::api::fmt_pre("File: ", &mf_id));
        }
    }
    parts.join(" · ")
}

/// Formats `result_json` outcomes clearly so succeeded subtitle jobs explain why they finished.
pub(super) fn summarize_job_result(job: &Value) -> Option<(String, bool /* no_match */)> {
    let r = job.get("result_json")?;
    if r.is_null() {
        return None;
    }
    let dl = r
        .get("downloaded_count")
        .or_else(|| r.get("downloaded"))
        .and_then(|v| v.as_i64().or_else(|| v.as_array().map(|a| a.len() as i64)));
    if let Some(n) = dl.filter(|n| *n > 0) {
        return Some((crate::api::fmt_suf(&n, " downloaded"), false));
    }
    if b_field(r, &["already_present", "complete"]) {
        return Some(("All subtitles present".to_string(), false));
    }
    let skipped = s_field(r, &["skipped_reason", "skip_reason"]).trim();
    if !skipped.is_empty() {
        return Some((crate::api::fmt_pre("Skipped: ", skipped), false));
    }
    if b_field(r, &["no_match"])
        || r.get("matches")
            .and_then(Value::as_i64)
            .is_some_and(|m| m == 0)
        || (dl == Some(0) && s_field(job, &["job_kind", "kind"]) == "subtitle_fetch")
    {
        return Some(("No matches found".to_string(), true));
    }
    let summary = s_field(r, &["summary", "message", "reason"]).trim();
    if !summary.is_empty() {
        return Some((summary.to_string(), false));
    }
    None
}

fn is_bulk_retryable(job: &Value) -> bool {
    matches!(
        s_field(job, &["status"])
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "retry_wait" | "dead_letter" | "failed" | "error"
    )
}

fn filter_jobs(all_jobs: &[Value], cur_filter: &str, q: &str) -> Vec<Value> {
    all_jobs
        .iter()
        .filter(|j| {
            let bucket = job_filter_bucket(s_field(j, &["status"]));
            let ok = match cur_filter {
                "all" => true,
                "attn" => matches!(bucket, "retry_wait" | "failed"),
                other => bucket == other,
            };
            if !ok {
                return false;
            }
            if q.is_empty() {
                return true;
            }
            let kind = s_field(j, &["job_kind", "kind", "job_type"]).to_ascii_lowercase();
            let hkind = humanize_job_kind(&kind).to_ascii_lowercase();
            let mod_id = s_field(j, &["module_id"]).to_ascii_lowercase();
            let target = extract_job_target(j).to_ascii_lowercase();
            let err = s_field(j, &["last_error"]).to_ascii_lowercase();
            let res_txt = summarize_job_result(j)
                .map(|(s, _)| s.to_ascii_lowercase())
                .unwrap_or_default();
            kind.contains(q)
                || hkind.contains(q)
                || mod_id.contains(q)
                || target.contains(q)
                || err.contains(q)
                || res_txt.contains(q)
        })
        .cloned()
        .collect()
}

pub(super) fn open_transcode_confirm(app: AppState, mut job_payload: Value) {
    let src = s_field(&job_payload, &["source_path"]).to_string();
    let codec = s_field(&job_payload, &["target_codec"]).to_string();
    let jid = s_field(&job_payload, &["job_id", "id"]).to_string();
    if let Some(obj) = job_payload.as_object_mut() {
        obj.insert("dry_run".to_string(), json!(false));
    }
    let target_desc = if !src.is_empty() {
        crate::api::sbuf!(
            src,
            " → ",
            if codec.is_empty() {
                "target codec"
            } else {
                &codec
            }
        )
    } else {
        crate::api::fmt_pre("job ", &jid)
    };
    open_confirm(
        app,
        (
            "Convert this file?",
            &target_desc,
            "Monarr converts this file now. Shared files and files protected by seeding requirements need a separate copy.",
            "Convert file",
        ),
        None,
        (
            "POST",
            "/api/v1/transcode/execute".to_string(),
            job_payload,
        ),
        "File converted",
    );
}

pub(super) fn render(s: WorkerState) -> AnyView {
    let WorkerState {
        app,
        jobs,
        job_counts_val,
        job_status_filter,
        job_search,
        busy_job_id,
        retrying_bulk,
    } = s;

    d::dyn_v_boxed(Box::new(move || {
        if !app.has_postprocess_worker() {
            return d::empty_state_actions(
                "Background jobs are off",
                "Choose a feature such as subtitles or file checks to run jobs in the background.",
                vec![d::btn("btn primary", "Choose features", move || {
                    app.open_modules("")
                })],
            );
        }
        let empty = Memo::new(move |_| {
            job_status_filter.get() == "all"
                && job_search.get().is_empty()
                && jobs.with(Vec::is_empty)
                && JobCounts::from_response(&job_counts_val.get(), &[]).total == 0
        });
        let head = d::dyn_v_boxed(Box::new(move || {
            let all_jobs = jobs.get();
            let jc = JobCounts::from_response(&job_counts_val.get(), &all_jobs);
            let cur_filter = job_status_filter.get();
            let q = job_search.get().trim().to_ascii_lowercase();
            let filtered = filter_jobs(&all_jobs, &cur_filter, &q);
            let filtered_len = filtered.len();

            // Exclude "blocked" holds from bulk retry (they need operator resolution, not blind retry).
            let retryable_ids: Vec<String> = filtered
                .iter()
                .filter(|j| is_bulk_retryable(j))
                .filter_map(|j| {
                    let id = s_field(j, &["id"]).to_string();
                    (!id.is_empty()).then_some(id)
                })
                .collect();
            let retryable_cnt = retryable_ids.len();

            let scope_lbl = if jc.server_backed {
                crate::api::sbuf!("showing ", filtered_len, " of ", jc.total, " total")
            } else {
                crate::api::sbuf!(
                    "showing ",
                    filtered_len,
                    " of ",
                    jc.total,
                    " recent (up to 200)"
                )
            };
            let summary = if jc.failed > 0 || jc.retry_wait > 0 {
                crate::api::sbuf!(
                    jc.failed,
                    " attention (",
                    jc.blocked,
                    " blocked) · ",
                    jc.retry_wait,
                    " retrying · ",
                    jc.running,
                    " running · ",
                    jc.queued,
                    " queued · ",
                    scope_lbl
                )
            } else if jc.running > 0 || jc.queued > 0 {
                crate::api::sbuf!(
                    jc.running,
                    " running · ",
                    jc.queued,
                    " queued · ",
                    scope_lbl
                )
            } else {
                crate::api::fmt_pre("Queue clear · ", &scope_lbl)
            };

            let mut head_kids = vec![crate::components::dom::el2(
                "mw-0 f-1",
                crate::components::dom::h3_s("card-title", "Background jobs"),
                d::div_t("card-sub", summary),
            )];
            if retryable_cnt > 0 {
                head_kids.push(d::btn_dyn(
                    move || "btn sm primary",
                    move || retrying_bulk.get(),
                    move || {
                        if retrying_bulk.get() {
                            "Retrying…".to_string()
                        } else {
                            crate::api::fmt_wrap("Retry waiting/failed (", &retryable_cnt, ")")
                        }
                    },
                    move || {
                        let batch = retryable_ids.clone();
                        if batch.is_empty() {
                            return;
                        }
                        let _ = retrying_bulk.try_set(true);
                        let rem = Arc::new(AtomicUsize::new(batch.len()));
                        let ok = Arc::new(AtomicUsize::new(0));
                        let err_cnt = Arc::new(AtomicUsize::new(0));
                        for id in batch {
                            let rem_c = Arc::clone(&rem);
                            let ok_c = Arc::clone(&ok);
                            let err_c = Arc::clone(&err_cnt);
                            spawn_req_res(
                                "POST",
                                crate::api::fmt_wrap(
                                    "/api/v1/postprocess/jobs/",
                                    &url_encode(&id),
                                    "/retry",
                                ),
                                Some(json!({})),
                                Box::new(move |res| {
                                    if res.is_ok() {
                                        ok_c.fetch_add(1, Ordering::Relaxed);
                                    } else {
                                        err_c.fetch_add(1, Ordering::Relaxed);
                                    }
                                    if rem_c.fetch_sub(1, Ordering::AcqRel) == 1 {
                                        let _ = retrying_bulk.try_set(false);
                                        let o = ok_c.load(Ordering::Relaxed);
                                        let e = err_c.load(Ordering::Relaxed);
                                        if e == 0 {
                                            app.toast(
                                                "ok",
                                                crate::api::fmt_wrap(
                                                    "Requeued ",
                                                    &o,
                                                    " waiting/failed job(s)",
                                                ),
                                            );
                                        } else {
                                            app.toast(
                                                "warn",
                                                crate::api::sbuf!(
                                                    "Requeued ",
                                                    o,
                                                    " job(s); ",
                                                    e,
                                                    " failed"
                                                ),
                                            );
                                        }
                                        app.trigger_refresh();
                                    }
                                }),
                            );
                        }
                    },
                ));
            }
            d::el("auto-ledger-head", head_kids)
        }));

        let chips_view = d::dyn_v_boxed(Box::new(move || {
            let jc = JobCounts::from_response(&job_counts_val.get(), &jobs.get());
            let selected = job_status_filter.get();
            let chips = [
                ("all", "All", jc.total),
                ("attn", "Needs attention", jc.waiting_or_failed()),
                ("running", "Running", jc.running),
                ("queued", "Queued", jc.queued),
                ("retry_wait", "Waiting to retry", jc.retry_wait),
                ("failed", "Failed or blocked", jc.failed),
                ("done", "Done", jc.done),
            ]
            .into_iter()
            .filter(|(key, _, count)| *key == "all" || *key == selected || *count > 0)
            .map(|(key, label, count)| (key, crate::api::sbuf!(label, " (", count, ")")));
            let btns: Vec<AnyView> = chips
                .map(|(key, lbl)| {
                    d::chip_btn_dyn(
                        Box::new(move || job_status_filter.get() == key),
                        Box::new(move || lbl.clone()),
                        Box::new(move || job_status_filter.set(key.to_string())),
                    )
                })
                .collect();
            d::el("chip-bar", btns)
        }));

        let filter_bar = crate::components::dom::el2(
            "auto-filter-bar",
            chips_view,
            crate::components::dom::el2(
                "flex g-6 auto-search-wrap",
                d::input_aria(
                    "search",
                    "f-1 mw-0",
                    "Filter jobs, files, errors, modules…",
                    "Filter worker jobs",
                    job_search,
                    None,
                ),
                d::show_if_boxed(
                    Box::new(move || !job_search.get().is_empty()),
                    Box::new(move || {
                        d::btn("btn xs ghost", "Clear", move || {
                            job_search.set(String::new())
                        })
                    }),
                ),
            ),
        );

        let list = d::dyn_v_boxed(Box::new(move || {
            let all_jobs = jobs.get();
            let cur_filter = job_status_filter.get();
            let q = job_search.get().trim().to_ascii_lowercase();
            let filtered = filter_jobs(&all_jobs, &cur_filter, &q);

            if empty.get() {
                return d::empty_state(
                    "No background jobs yet",
                    "Subtitle downloads, file checks and other tasks will appear here as they run.",
                );
            }
            if filtered.is_empty() {
                return d::empty_state_actions(
                    "No jobs match these filters",
                    "Clear the search and status to see all recent jobs.",
                    vec![d::btn("btn", "Clear filters", move || {
                        job_search.set(String::new());
                        job_status_filter.set("all".into());
                    })],
                );
            }

            let rows: Vec<AnyView> = filtered
                .into_iter()
                .map(|j| {
                    let id = s_field(&j, &["id"]).to_string();
                    let kind = s_field(&j, &["job_kind", "kind", "job_type"]).to_string();
                    let mod_id = s_field(&j, &["module_id"]).to_string();
                    let st = s_field(&j, &["status"]).to_string();
                    let st_bucket = job_filter_bucket(&st);
                    let is_done = st_bucket == "done";
                    let is_fault = matches!(st_bucket, "failed" | "retry_wait");
                    let (st_tone, st_lbl) = job_status_meta(&st);
                    let dry_run = b_field(&j, &["dry_run"]);
                    let attempts = i_field(&j, &["attempts"]).max(0);
                    let max_attempts = i_field(&j, &["max_attempts"]).max(1);
                    let (next_lbl, next_tip) = format_time_badge(s_field(&j, &["next_run_at"]));
                    let (upd_lbl, upd_tip) = format_time_badge(s_field(&j, &["updated_at"]));
                    let last_error = s_field(&j, &["last_error"]).trim().to_string();
                    let result_info = summarize_job_result(&j);
                    let target_ctx = extract_job_target(&j);

                    let is_tc = super::super::transcode_job_eligible(&j)
                        && app.is_module_compiled("transcode");
                    let can_cancel = !is_done;
                    let show_next =
                        matches!(st_bucket, "retry_wait" | "queued") && !next_lbl.is_empty();

                    let mut left_items = vec![
                        d::strong_t(humanize_job_kind(&kind)),
                        d::status_badge(st_tone, st_lbl),
                    ];
                    if !mod_id.is_empty() {
                        left_items.push(d::span_t("mono field-hint", mod_id));
                    }
                    if dry_run {
                        left_items.push(crate::components::dom::span_s("auto-meta-tag", "Preview"));
                    }

                    let mut action_btns = Vec::new();
                    if !upd_lbl.is_empty() {
                        action_btns.push(super::super::span_safe_title(
                            app,
                            "mono field-hint auto-row-time",
                            upd_tip,
                            upd_lbl,
                        ));
                    }
                    if is_tc {
                        let jid_tc = id.clone();
                        action_btns.push(d::btn_dyn(
                            move || "btn xs danger",
                            move || !app.is_module_running("transcode"),
                            move || "Convert file".to_string(),
                            move || {
                                open_transcode_confirm(
                                    app,
                                    json!({ "job_id": jid_tc.clone(), "dry_run": false }),
                                );
                            },
                        ));
                    }

                    let id_retry_txt = id.clone();
                    let id_retry_dis = id.clone();
                    let id_retry_clk = id.clone();
                    action_btns.push(d::btn_busy_dis(
                        "btn xs",
                        if is_done { "Re-run" } else { "Retry" },
                        "Working…",
                        Box::new(move || {
                            busy_job_id.get().as_deref() == Some(id_retry_txt.as_str())
                        }),
                        Box::new(move || {
                            st_bucket == "running"
                                || busy_job_id.get().as_deref() == Some(id_retry_dis.as_str())
                        }),
                        Box::new(move || {
                            let jid = id_retry_clk.clone();
                            let _ = busy_job_id.try_set(Some(jid.clone()));
                            spawn_req_res(
                                "POST",
                                crate::api::fmt_wrap(
                                    "/api/v1/postprocess/jobs/",
                                    &url_encode(&jid),
                                    "/retry",
                                ),
                                Some(json!({})),
                                Box::new(move |res| {
                                    let _ = busy_job_id.try_set(None);
                                    match res {
                                        Ok(_) => {
                                            app.toast("ok", "Job requeued");
                                            app.trigger_refresh();
                                        }
                                        Err(e) => app.toast("danger", e.to_string()),
                                    }
                                }),
                            );
                        }),
                    ));

                    if can_cancel {
                        let id_cancel_clk = id;
                        let kind_cancel = kind.clone();
                        let st_cancel = st.clone();
                        action_btns.push(d::btn_aria_boxed(
                            "btn xs ghost",
                            "Cancel".to_string(),
                            crate::api::fmt_pre("Cancel job ", &id_cancel_clk),
                            String::new(),
                            busy_job_id.get_untracked().as_deref() == Some(id_cancel_clk.as_str()),
                            Box::new(move || {
                                let jid = id_cancel_clk.clone();
                                open_confirm(
                                    app,
                                    (
                                        "Cancel post-process job?",
                                        &crate::api::sbuf!(
                                            "Job ",
                                            jid,
                                            " (",
                                            kind_cancel,
                                            ") · status: ",
                                            st_cancel
                                        ),
                                        "Interrupts this queued or running background job.",
                                        "Cancel job",
                                    ),
                                    Some("I understand cancelling aborts this job."),
                                    (
                                        "POST",
                                        crate::api::fmt_wrap(
                                            "/api/v1/postprocess/jobs/",
                                            &url_encode(&jid),
                                            "/cancel",
                                        ),
                                        json!({}),
                                    ),
                                    "Job cancelled",
                                );
                            }),
                        ));
                    }

                    let mut row_kids = vec![crate::components::dom::el2(
                        "auto-row-top",
                        d::el("flex wrap g-6 mw-0 f-1", left_items),
                        d::el("auto-row-actions", action_btns),
                    )];
                    if !target_ctx.is_empty() {
                        row_kids.push(d::div_t("mono fs-12 sensitive-text auto-wrap", target_ctx));
                    }

                    let attempt_lbl = if is_done {
                        crate::api::fmt_pre("Finished on attempt ", &attempts.max(1))
                    } else {
                        crate::api::sbuf!("Attempt ", attempts, "/", max_attempts)
                    };
                    let mut meta_kids = vec![d::span_t("mono", attempt_lbl)];
                    if let Some((ref res_msg, no_match)) = result_info {
                        meta_kids.push(d::span_t("sensitive-text", res_msg.clone()));
                        if is_done && no_match && kind == "subtitle_fetch" {
                            meta_kids
                                .push(crate::components::dom::span_s("", "Auto-rechecks ≥24h"));
                        }
                    }
                    if show_next {
                        meta_kids.push(super::super::span_safe_title(
                            app,
                            "mono",
                            next_tip,
                            crate::api::fmt_pre("Next retry: ", &next_lbl),
                        ));
                    }
                    row_kids.push(d::el("auto-row-meta", meta_kids));

                    if !last_error.is_empty() {
                        row_kids.push(d::div_t(
                            "field-hint sensitive-text wrong-text",
                            crate::api::fmt_pre("Error: ", &last_error),
                        ));
                    }

                    d::el(
                        if is_fault {
                            "auto-job-row fault"
                        } else {
                            "auto-job-row"
                        },
                        row_kids,
                    )
                })
                .collect();

            d::el("auto-ledger-list", rows)
        }));

        d::el3(
            "card auto-ledger",
            d::hide_when(Box::new(move || empty.get()), head),
            d::hide_when(Box::new(move || empty.get()), filter_bar),
            list,
        )
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarize_job_result_explains_outcomes_and_bulk_excludes_blocked() {
        let no_match =
            json!({"job_kind": "subtitle_fetch", "result_json": {"downloaded_count": 0}});
        assert_eq!(
            summarize_job_result(&no_match),
            Some(("No matches found".to_string(), true))
        );
        let dl = json!({"job_kind": "subtitle_fetch", "result_json": {"downloaded_count": 2}});
        assert_eq!(
            summarize_job_result(&dl),
            Some(("2 downloaded".to_string(), false))
        );
        let present =
            json!({"job_kind": "subtitle_fetch", "result_json": {"already_present": true}});
        assert_eq!(
            summarize_job_result(&present),
            Some(("All subtitles present".to_string(), false))
        );

        assert!(!is_bulk_retryable(&json!({"status": "blocked"})));
        assert!(!is_bulk_retryable(&json!({"status": "succeeded"})));
        assert!(is_bulk_retryable(&json!({"status": "retry_wait"})));
        assert!(is_bulk_retryable(&json!({"status": "dead_letter"})));
    }
}
