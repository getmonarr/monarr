use super::*;
use crate::state::DangerConfirmReq;

pub(super) fn running(status: &Value) -> bool {
    status
        .get("runtime")
        .is_some_and(|rt| b_field(rt, &["search_running"]))
}

// An error invalidates the snapshot. Keep old responses from overriding a retry.
pub(super) fn watch(
    app: AppState,
    status: RwSignal<Value>,
    config: RwSignal<Value>,
    diag: RwSignal<Value>,
    busy: RwSignal<bool>,
) {
    let revision = crate::components::dom::sig_u64(0);
    let poll = move || {
        let n = revision.get_untracked().wrapping_add(1);
        revision.set(n);
        spawn_req_res(
            "GET",
            "/api/v1/crossseed/status".into(),
            None,
            Box::new(move |r| {
                if revision.try_get_untracked() == Some(n) {
                    let _ = status.try_set(r.unwrap_or(Value::Null));
                }
            }),
        );
    };
    let generation = crate::components::dom::sig_u64(0);
    Effect::new(move |_| {
        let _ = app.refresh_tick.get();
        let n = generation.get_untracked().wrapping_add(1);
        generation.set(n);
        poll();
        for (signal, path) in [(config, "config"), (diag, "link-diagnostics")] {
            spawn_req_res(
                "GET",
                format!("/api/v1/crossseed/{path}"),
                None,
                Box::new(move |v| {
                    if generation.try_get_untracked() == Some(n) {
                        let _ = signal.try_set(v.unwrap_or(Value::Null));
                    }
                }),
            );
        }
    });
    let ticks = RwSignal::new(0u32);
    let cb = StoredValue::new_local(Closure::<dyn FnMut()>::new(move || {
        if !document_is_visible() {
            return;
        }
        ticks.update(|t| *t = t.wrapping_add(1));
        if busy.get_untracked()
            || status.with_untracked(running)
            || ticks.get_untracked().is_multiple_of(6)
            || app.danger_confirm.get_untracked().is_some()
        {
            poll();
        }
    }));
    let id = cb
        .with_value(|c| {
            window().set_interval_with_callback_and_timeout_and_arguments_0(
                c.as_ref().unchecked_ref(),
                5000,
            )
        })
        .ok();
    on_cleanup(move || {
        if let Some(id) = id {
            window().clear_interval_with_handle(id);
        }
        cb.dispose();
    });
}

pub(super) fn disabled(
    status: RwSignal<Value>,
    cfg: RwSignal<Value>,
    busy: RwSignal<bool>,
    live: bool,
) -> bool {
    busy.get()
        || status.with(|v| v.get("runtime").is_none() || running(v))
        || cfg.with(|v| {
            v.get("dry_run")
                .and_then(Value::as_bool)
                .is_none_or(|dry| live && dry)
        })
}

pub(super) fn cost(
    app: AppState,
    config: RwSignal<Value>,
    status: RwSignal<Value>,
    diag: RwSignal<Value>,
) -> AnyView {
    d::dyn_v(move || {
        let cfg = config.get();
        if cfg.get("dry_run").is_none() || status.with(|s| s.get("runtime").is_none()) {
            return crate::components::dom::el2(
                "banner warn",
                d::text(
                    "Search status or policy unavailable. Wait for loading to finish or retry.",
                ),
                d::btn("btn sm", "Retry", move || app.trigger_refresh()),
            );
        }
        let cap = i_field(&cfg, &["max_searches_per_cycle"]).clamp(1, 250);
        let gap = i_field(&cfg, &["search_cadence_secs"]).max(15);
        let cooldown = fmt_duration(i_field(&cfg, &["exclude_recent_search_secs"]));
        let age = cfg
            .get("exclude_older_secs")
            .and_then(Value::as_i64)
            .map(fmt_duration)
            .unwrap_or("no limit".into());
        let preview_only = b_field(&cfg, &["dry_run"]);
        let mut rows = vec![
            d::strong_s(if preview_only {
                "Preview only · No file links or client changes"
            } else {
                "Preview checks files. A live search can link them and add verified torrents."
            }),
            d::p_s(
                "field-hint",
                "Searches use provider quota and may download torrent metadata.",
            ),
        ];
        if !preview_only {
            rows.push(d::p_s(
                "field-hint",
                "A live search starts over. Recheck an individual preview to reuse that result.",
            ));
            if !diag.with(|d| b_field(d, &["all_hardlink_safe", "ok", "safe"])) {
                rows.push(d::div_s(
                    "banner warn",
                    "Hardlink safety is unconfirmed. Review storage checks before adding matches.",
                ));
            }
        }
        rows.push(d::details_box("", "field-label", d::text("Search limits and timing"),
            vec![d::div_t("overview-detail", format!("Up to {cap} targets with {gap}s between them. A full batch waits {} in total, plus network and file checks. Age limit · {age}. Successful checks wait {cooldown} before searching again. Previews have a separate cooldown. Requests per target vary.", fmt_duration((cap-1)*gap)))]));
        d::el("subbox stack g-6", rows)
    })
}

pub(super) fn run_status(
    app: AppState,
    config: RwSignal<Value>,
    status: RwSignal<Value>,
    busy: RwSignal<bool>,
) -> AnyView {
    d::dyn_v(move || {
        let data = status.get();
        let Some(rt) = data.get("runtime") else {
            return d::empty();
        };
        let mut rows = vec![];
        if let Some(batch) = rt.get("latest_batch").filter(|v| !v.is_null()) {
            let total = i_field(batch, &["targets_selected"]);
            let checked = i_field(batch, &["targets_searched"]);
            let skipped = i_field(batch, &["targets_skipped"]);
            let held = i_field(batch, &["quota_deferred"]);
            let errors = arr_field(batch, &["errors"]);
            let mode = if b_field(batch, &["dry_run"]) {
                "Preview"
            } else {
                "Live"
            };
            let state = if !s_field(batch, &["finished_at"]).is_empty() {
                if b_field(batch, &["cancelled"]) {
                    "cancelled"
                } else if !errors.is_empty() {
                    "finished with errors"
                } else {
                    "finished"
                }
            } else if running(&data) {
                "running"
            } else {
                "interrupted"
            };
            let wait = s_field(batch, &["waiting_until"]);
            let start = js_sys::Date::parse(s_field(batch, &["started_at"]));
            let finished = js_sys::Date::parse(s_field(batch, &["finished_at"]));
            let end = if finished.is_finite() {
                finished
            } else {
                js_sys::Date::now()
            };
            let elapsed = fmt_duration(((end - start) / 1000.) as i64);
            rows.push(d::strong_t(format!(
                "{mode} batch · {state} · {elapsed} elapsed"
            )));
            rows.push(d::div_t("overview-detail",format!("{checked} of {total} processed · {} remaining · {skipped} excluded locally · {held} quota holds · {} errors · {} added",total-checked,errors.len(),i_field(batch,&["injected_count"]))));
            if !wait.is_empty() && running(&data) {
                rows.push(d::div_t(
                    "field-hint",
                    format!(
                        "Waiting for next target · {}",
                        format_local_time_parts(wait).1
                    ),
                ));
            }
            for e in errors.iter().take(3).filter_map(Value::as_str) {
                rows.push(d::div_t("field-hint sensitive-text", e.into()));
            }
        }
        let reviewed = arr_field(rt, &["reviewed"]);
        if !reviewed.is_empty() {
            rows.push(crate::components::dom::div_s("overview-detail", "Verified previews · retained for up to one hour, subject to space and restart. Rechecking uses the saved metadata and current file checks."));
        }
        for entry in reviewed {
            let id = s_field(entry, &["id"]).to_owned();
            let name = s_field(entry, &["name"]).to_owned();
            let tracker = s_field(entry, &["tracker"]);
            let kind = if b_field(entry, &["partial"]) {
                "Partial · missing data unverified"
            } else {
                "Full"
            };
            rows.push(crate::components::dom::el2("flex wrap", d::span_t("sensitive-text",format!("{name} · {tracker} · {kind}")), d::btn_dyn(||"btn sm",move ||disabled(status,config,busy,true),||"Recheck and add this match".into(),move ||{
                    app.danger_confirm.set(Some(DangerConfirmReq{
                        title:"Recheck and add one match".into(),
                        subtitle:"This uses saved torrent metadata without a new search.".into(),
                        blast_summary:"Monarr will revalidate this candidate, link matching data and add it to the client if still eligible. Partial additions stay paused.".into(),
                        confirm_label:"Recheck and add".into(),
                        ack_label:Some("I reviewed this match and the link policy.".into()),
                        endpoint:"/api/v1/crossseed/search".into(),method:"POST".into(),
                        payload:json!({"dry_run":false,"reviewed_candidate":id.clone()}),
                        on_done_msg:"Reviewed match added".into()
                    }));
                })));
        }
        if rows.is_empty() {
            return d::empty();
        }
        d::el("card stack", rows)
    })
}

pub(super) fn sources(status: RwSignal<Value>, config: RwSignal<Value>) -> AnyView {
    d::dyn_v(move || {
        let st = status.get();
        let cfg = config.get();
        let Some(rt) = st.get("runtime") else {
            return d::empty();
        };
        if cfg.get("dry_run").is_none() {
            return d::empty();
        }
        let when = |key: &str| {
            let t = s_field(rt, &[key]);
            if t.is_empty() {
                "No completed activity".into()
            } else {
                format_local_time_parts(t).0
            }
        };
        let rows = [
            (
                "Instant announcements",
                "enabled_on_announce",
                format!(
                    "{} evaluated · {} pre-skipped · {} errors · {}",
                    i_field(rt, &["announces_evaluated"]),
                    i_field(rt, &["announces_pre_fetch_skipped"]),
                    i_field(rt, &["announce_errors"]),
                    when("last_announce_at")
                ),
            ),
            (
                "Release feeds",
                "rss_enabled",
                format!(
                    "{} checks · {} errors in last check · {}",
                    i_field(rt, &["rss_sweeps"]),
                    i_field(rt, &["latest_rss_errors"]),
                    when("last_rss_sweep_at")
                ),
            ),
            (
                "Scheduled searches",
                "search_enabled",
                format!(
                    "Every {} · {} batches ended across all triggers · {}",
                    fmt_duration(i_field(&cfg, &["search_interval_secs"])),
                    i_field(rt, &["search_cycles"]),
                    when("last_search_at")
                ),
            ),
            (
                "Newly completed downloads",
                "enabled_on_complete",
                format!(
                    "{} transfers · {} search errors · {} · {}",
                    i_field(rt, &["completion_checks"]),
                    i_field(rt, &["completion_errors"]),
                    when("last_completion_at"),
                    if b_field(&cfg, &["search_enabled"]) {
                        "Index and search"
                    } else {
                        "Index only"
                    }
                ),
            ),
        ];
        let mut body = vec![d::card_head(
            "Where matches come from",
            "Configured sources · counters since startup",
            vec![],
        )];
        for (label, key, detail) in rows {
            body.push(crate::components::dom::el3(
                "flex wrap",
                d::strong_t(label.to_owned()),
                d::span_t(
                    "badge",
                    if b_field(&cfg, &[key]) {
                        "On".into()
                    } else {
                        "Off".into()
                    },
                ),
                d::span_t("overview-detail", detail),
            ));
        }
        d::el("card stack", body)
    })
}
