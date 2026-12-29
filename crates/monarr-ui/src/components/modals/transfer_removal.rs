//! Transfer removal review dialog. Enforces a single explicit phase machine
//! (`Checking`, `NeedsPause`, `Ready`, `Blocked`, `Unavailable`), preserves the
//! user's file policy across pause/recheck, auto-resolves `generation > 1`
//! attempt refs, and never renders a dead checkbox.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Checking,
    NeedsPause,
    Ready,
    Blocked,
    Unavailable,
}

#[derive(Clone, Copy)]
struct St {
    delete_policy: RwSignal<String>,
    last_target_key: RwSignal<String>,
    ever_ready: RwSignal<bool>,
    ack: RwSignal<bool>,
    busy: RwSignal<bool>,
    pausing: RwSignal<bool>,
    pause_sending: RwSignal<bool>,
    pause_retries: RwSignal<u8>,
    recheck_tick: RwSignal<u64>,
    preview_tick: RwSignal<u64>,
    audit_loading: RwSignal<bool>,
    audit_err: RwSignal<String>,
    audit_matches: RwSignal<Vec<Value>>,
    dry_run_preview: RwSignal<Value>,
    dry_run_err: RwSignal<String>,
    dry_run_busy: RwSignal<bool>,
    review_digest: RwSignal<String>,
    policy_digest: RwSignal<String>,
    resolved_attempt: RwSignal<Option<Value>>,
    attempt_tried: RwSignal<bool>,
    remove_blocked: RwSignal<bool>,
    audit_epoch: RwSignal<u64>,
    preview_epoch: RwSignal<u64>,
}

impl St {
    fn new() -> Self {
        Self {
            delete_policy: dom::sig_str("torrent_only"),
            last_target_key: dom::sig_str(""),
            ever_ready: dom::sig_bool(false),
            ack: dom::sig_bool(false),
            busy: dom::sig_bool(false),
            pausing: dom::sig_bool(false),
            pause_sending: dom::sig_bool(false),
            pause_retries: RwSignal::new(0u8),
            recheck_tick: dom::sig_u64(0),
            preview_tick: dom::sig_u64(0),
            audit_loading: dom::sig_bool(false),
            audit_err: dom::sig_str(""),
            audit_matches: dom::sig_vals(),
            dry_run_preview: dom::sig_null(),
            dry_run_err: dom::sig_str(""),
            dry_run_busy: dom::sig_bool(false),
            review_digest: dom::sig_str(""),
            policy_digest: dom::sig_str(""),
            resolved_attempt: dom::sig_opt_val(),
            attempt_tried: dom::sig_bool(false),
            remove_blocked: dom::sig_bool(true),
            audit_epoch: dom::sig_u64(0),
            preview_epoch: dom::sig_u64(0),
        }
    }

    fn locked(self) -> bool {
        self.busy.get() || self.pausing.get()
    }

    fn unavailable(self) -> bool {
        self.locked()
            || self.audit_loading.get()
            || self.dry_run_busy.get()
            || self.remove_blocked.get()
    }

    fn clear_preview(self) {
        let _ = self.dry_run_err.try_set(String::new());
        let _ = self.review_digest.try_set(String::new());
        let _ = self.policy_digest.try_set(String::new());
    }

    fn reset_target(self) {
        self.delete_policy.set("torrent_only".to_string());
        self.ever_ready.set(false);
        self.clear_pause();
        self.pause_sending.set(false);
        self.resolved_attempt.set(None);
        self.attempt_tried.set(false);
    }

    fn clear_pause(self) {
        let _ = self.pausing.try_set(false);
        let _ = self.pause_retries.try_set(0);
    }

    #[inline(never)]
    fn eval(
        self,
        hashes: &[String],
        is_private: bool,
    ) -> (Phase, TransferRemoveSafetyUi, Vec<Value>, Value, String) {
        let loading = self.audit_loading.get() || self.dry_run_busy.get();
        let is_pausing = self.pausing.get();
        let rows = self.audit_matches.get();
        let dr = self.dry_run_preview.get();
        let a_err = self.audit_err.get();
        let dr_err = self.dry_run_err.get();
        let pol = self.delete_policy.get();
        let safety = parse_transfer_remove_safety(&rows, &a_err, &dr, &dr_err, loading);
        let can_pause = can_pause_for_incomplete_review(hashes, is_private, &pol, &rows, &dr_err);
        let phase = if loading || is_pausing {
            Phase::Checking
        } else if !safety.remove_blocked {
            Phase::Ready
        } else if can_pause {
            Phase::NeedsPause
        } else if safety.kind == SafetyVerdictKind::Protected {
            Phase::Blocked
        } else {
            Phase::Unavailable
        };
        (phase, safety, rows, dr, pol)
    }

    #[inline(never)]
    fn submit_pause(self, app: AppState, hashes: Vec<String>) {
        if !app.can_review_change() || self.pausing.get_untracked() || self.busy.get_untracked() {
            return;
        }
        let ep = self.preview_epoch.get_untracked();
        self.pausing.set(true);
        self.pause_sending.set(true);
        self.pause_retries.set(5);
        spawn_local(async move {
            let single = hashes.len() == 1;
            for h in hashes {
                let path = crate::api::fmt_wrap("/api/v1/transfers/", &url_encode(&h), "/control");
                let mut att = self.resolved_attempt.try_get_untracked().unwrap_or(None);
                loop {
                    if self.preview_epoch.try_get_untracked() != Some(ep) {
                        return;
                    }
                    let mut body = json!({ "action": "pause" });
                    attach_attempt(&mut body, single, &att);
                    match crate::api::api_req("POST", &path, Some(body)).await {
                        Ok(_) => break,
                        Err(e) => {
                            let msg = e.to_string();
                            if single
                                && needs_attempt_ref(&msg)
                                && self.attempt_tried.try_get_untracked() == Some(false)
                            {
                                let _ = self.attempt_tried.try_set(true);
                                if let Some(found) = fetch_single_attempt(&h).await {
                                    let _ = self.resolved_attempt.try_set(Some(found.clone()));
                                    att = Some(found);
                                    continue;
                                }
                            }
                            if self.preview_epoch.try_get_untracked() == Some(ep) {
                                let _ = self.pause_sending.try_set(false);
                                self.clear_pause();
                                app.toast(
                                    "danger",
                                    crate::api::fmt_pre(
                                        "Pause failed: ",
                                        &humanize_removal_error(&msg),
                                    ),
                                );
                            }
                            return;
                        }
                    }
                }
            }
            if self.preview_epoch.try_get_untracked() != Some(ep) {
                return;
            }
            let _ = self.pause_sending.try_set(false);
            set_timeout(
                move || {
                    if self.preview_epoch.try_get_untracked() == Some(ep) {
                        let _ = self.recheck_tick.try_update(|n| *n += 1);
                    }
                },
                std::time::Duration::from_millis(100),
            );
        });
    }

    #[inline(never)]
    fn submit_remove(self, app: AppState, list: Vec<String>) {
        if !app.can_review_change()
            || !self.ack.get_untracked()
            || untrack(move || self.unavailable())
        {
            return;
        }
        let epoch = self.preview_epoch.get_untracked();
        self.ack.set(false);
        let cnt = list.len();
        let expected = self
            .dry_run_preview
            .with_untracked(unshared_count)
            .unwrap_or(0);
        let pol = self.delete_policy.get_untracked();
        let rd = self.review_digest.get_untracked();
        let pd = self.policy_digest.get_untracked();
        if rd.is_empty() || pd.is_empty() {
            return;
        }
        let mut payload = json!({
            "hashes": list,
            "action": { "action": "remove", "delete_policy": pol },
            "dry_run": false,
            "review_digest": rd,
            "policy_digest": pd,
        });
        attach_attempt(
            &mut payload,
            cnt == 1,
            &self.resolved_attempt.get_untracked(),
        );
        spawn_req_cb(
            app,
            "POST",
            "/api/v1/transfers/batch".to_string(),
            Some(payload),
            Some(self.busy),
            "Remove failed",
            Box::new(move |result| {
                if self.preview_epoch.try_get_untracked() == Some(epoch) {
                    app.transfer_remove_target.set(None);
                    app.escape_tick.update(|n| *n += 1);
                }
                let (tone, message) = removal_notice(&result, cnt, expected);
                app.toast(tone, message);
                app.trigger_refresh();
            }),
        );
    }
}

fn removal_notice(result: &Value, count: usize, expected: i64) -> (&'static str, String) {
    if !b_field(result, &["ok"])
        || b_field(result, &["dry_run"])
        || !arr_field(result, &["holds"]).is_empty()
        || result
            .get("affected_transfers")
            .is_some_and(|v| v.as_u64() != Some(count as u64))
    {
        return (
            "warn",
            "Removal incomplete. Review the transfer and remaining files.".into(),
        );
    }

    // The legacy deleted_files count also includes reversible moves. Only
    // the individual file outcomes distinguish those from permanent deletion.
    let files = arr_field(result, &["file_results"]);
    let mut moved = 0i64;
    let mut deleted = 0i64;
    for file in files {
        match s_field(file, &["action"]) {
            "staged" => moved += 1,
            "deleted" | "unlinked" => deleted += 1,
            _ => {}
        }
    }
    if files.is_empty() {
        moved = arr_field(result, &["staging_receipts"])
            .iter()
            .filter(|r| s_field(r, &["state"]) == "staged")
            .count() as i64;
    }
    let mut message = format!("Removed {count} {}.", noun(count));
    if moved > 0 {
        let unit = if moved == 1 { "file" } else { "files" };
        message.push_str(&format!(" Moved {moved} {unit} to .RecycleBin."));
    }
    if deleted > 0 {
        let unit = if deleted == 1 { "file" } else { "files" };
        message.push_str(&format!(" Permanently deleted {deleted} {unit}."));
    }
    if moved + deleted != expected || result["deleted_files"].as_i64() != Some(expected) {
        message.push_str(" Check the files and .RecycleBin to confirm what changed.");
        return ("warn", message);
    }
    if expected == 0 {
        message.push_str(" All files kept.");
    }
    (if deleted > 0 { "warn" } else { "ok" }, message)
}

#[test]
fn removal_reports_only_confirmed_file_outcomes() {
    let mut result = json!({"ok":true,"affected_transfers":1,"deleted_files":1});
    let (tone, message) = removal_notice(&result, 1, 1);
    assert_eq!(tone, "warn");
    assert!(!message.contains("deleted"));
    result["file_results"] = json!([{"action":"staged"}]);
    let (tone, message) = removal_notice(&result, 1, 1);
    assert_eq!(tone, "ok");
    assert!(message.contains("Moved 1 file to .RecycleBin") && !message.contains("deleted"));
    result["file_results"] = json!([{"action":"deleted"}]);
    let (tone, message) = removal_notice(&result, 1, 1);
    assert_eq!(tone, "warn");
    assert!(message.contains("Permanently deleted 1 file"));
    result["holds"] = json!([{"scope":"local_recheck"}]);
    assert!(removal_notice(&result, 1, 1).1.contains("incomplete"));
}

fn target_key(hashes: &[String]) -> String {
    hashes.join(",").to_ascii_lowercase()
}

fn unshared_count(dr: &Value) -> Option<i64> {
    opt_i_field(
        dr,
        &[
            "unshared_files_to_delete",
            "unshared_files",
            "files_to_delete",
        ],
    )
}

fn noun(count: usize) -> &'static str {
    if count == 1 {
        "transfer"
    } else {
        "transfers"
    }
}

fn needs_attempt_ref(err: &str) -> bool {
    err.to_ascii_lowercase()
        .contains("current attempt reference")
}

fn attach_attempt(payload: &mut Value, single: bool, attempt: &Option<Value>) {
    if single {
        if let (Some(att), Some(obj)) = (attempt.as_ref(), payload.as_object_mut()) {
            obj.insert("attempt".to_string(), att.clone());
        }
    }
}

async fn fetch_single_attempt(hash: &str) -> Option<Value> {
    let path = crate::api::fmt_wrap("/api/v1/transfers/", &url_encode(hash), "/attempts");
    let v = crate::api::api_req("GET", &path, None).await.ok()?;
    match arr_field(&v, &["attempts"]) {
        [only] if only.is_object() && s_field(only, &["info_hash"]).eq_ignore_ascii_case(hash) => {
            Some(only.clone())
        }
        _ => None,
    }
}

#[inline(never)]
fn policy_choice(st: St, val: &'static str, title: &'static str, desc: &'static str) -> AnyView {
    view! {
        <label class="remove-choice">
            <input
                type="radio"
                name="transfer_remove_policy"
                value=val
                prop:checked=move || st.delete_policy.get() == val
                disabled=move || st.locked()
                on:change=move |_| {
                    if !untrack(move || st.locked()) {
                        st.delete_policy.set(val.to_string());
                    }
                }
            />
            <span><strong>{title}</strong><span class="remove-note">{desc}</span></span>
        </label>
    }
    .into_any()
}

#[inline(never)]
fn render_ready(safety: &TransferRemoveSafetyUi, dr: &Value, pol: &str) -> AnyView {
    let moving = pol == "safe_hardlink";
    let unshared = unshared_count(dr).unwrap_or(0).max(0);
    let preserved = i_field(
        dr,
        &["hardlinks_preserved", "preserved_files", "shared_hardlinks"],
    )
    .max(0);
    let (tone, impact) = if moving && unshared > 0 {
        (
            "banner warn",
            crate::api::sbuf!(
                unshared,
                " unshared ",
                if unshared == 1 { "file" } else { "files" },
                " to move · ",
                preserved,
                " shared files kept"
            ),
        )
    } else if moving && preserved > 0 {
        (
            "banner info",
            crate::api::fmt_wrap(
                "No unshared files to move · ",
                &preserved,
                " shared files kept",
            ),
        )
    } else if moving {
        (
            "banner info",
            "No unshared files to move. All files stay in place.".into(),
        )
    } else if b_field(dr, &["verified_empty_queue"]) {
        (
            "banner info",
            "This paused transfer has no data. Only the queue entry will be removed. All files stay on disk.".into(),
        )
    } else {
        (
            "banner info",
            "All files stay on disk. Seeding stops and the transfer entry is removed.".into(),
        )
    };
    let mut kids = vec![div_role(tone, "status", vec![k::strong(impact)])];
    if safety.hardlink_files > 0 || safety.hl_torrents > 0 {
        kids.push(div_role(
            "banner warn",
            "status",
            vec![
                sk::status_badge(
                    "warn",
                    crate::api::fmt_wrap("Shared files (", &safety.hardlink_files, ")"),
                ),
                k::span(
                    "",
                    "Shared files remain on disk for your library and other transfers.".into(),
                ),
            ],
        ));
    }
    let names = arr_field(dr, &["files_to_remove"]);
    if moving && !names.is_empty() {
        kids.push(dom::details_box(
            "remove-details",
            "",
            dom::text("Review files to move"),
            names
                .iter()
                .filter_map(Value::as_str)
                .map(|name| k::div_text("sensitive-text remove-path", name.into()))
                .collect(),
        ));
    }
    if !safety.review_digest.is_empty() {
        let mut txt = crate::api::fmt_pre("review: ", &safety.review_digest);
        if !safety.policy_digest.is_empty() {
            txt.push_str(" · policy: ");
            txt.push_str(&safety.policy_digest);
        }
        kids.push(dom::details_box(
            "remove-details",
            "",
            dom::text("Verification receipt"),
            vec![k::div_text("mono field-hint", txt)],
        ));
    }
    dom::el("stack g-8", kids)
}

#[inline(never)]
fn render_blocked(safety: &TransferRemoveSafetyUi, mut rows: Vec<Value>) -> AnyView {
    if safety.hold_count == 0 {
        return div_role(
            "banner danger",
            "alert",
            vec![
                sk::status_badge("danger", "Safety: Protected".into()),
                k::span(
                    "sensitive-text",
                    humanize_removal_error(&safety.unknown_reason),
                ),
            ],
        );
    }
    let mut kids = Vec::new();
    for (hold, badge_lbl, reason) in [
        (
            RemovalHold::Seeding,
            "Seeding protected",
            "Keep seeding until the tracker’s hit-and-run (HnR) requirements are met.",
        ),
        (
            RemovalHold::Tag,
            "Tag protection",
            "A protected tag or category blocks removal.",
        ),
        (
            RemovalHold::Bonus,
            "Bonus points protected",
            "The tracker’s bonus-point retention rule keeps this transfer seeding.",
        ),
    ] {
        let matches = rows
            .iter()
            .filter(|r| removal_hold(r) == Some(hold))
            .count();
        if matches > 0 {
            kids.push(div_role(
                "banner danger",
                "alert",
                vec![
                    sk::status_badge("danger", crate::api::sbuf!(badge_lbl, " (", matches, ")")),
                    k::span("", reason.into()),
                ],
            ));
        }
    }
    rows.retain(|r| removal_hold(r).is_some());
    let mut held = Vec::new();
    for r in rows.into_iter().take(6) {
        let Some(h) = removal_hold(&r) else { continue };
        let lbl = match h {
            RemovalHold::Seeding => "Seeding required",
            RemovalHold::Tag => "Protected tag or category",
            RemovalHold::Bonus => "Bonus point retention",
        };
        held.push(dom::el(
            "row fs-12",
            vec![
                dom::div_t("sensitive-text trunc f-1", s_field(&r, &["name"]).into()),
                dom::status_badge("danger", lbl.into()),
            ],
        ));
        let reason = s_field(&r, &["reason"]);
        if !reason.is_empty() {
            held.push(k::div_text("field-hint sensitive-text", reason.into()));
        }
    }
    if !held.is_empty() {
        kids.push(dom::el("subbox stack g-4", held));
    }
    dom::el("stack g-8", kids)
}

pub(super) fn dialog(app: AppState) -> AnyView {
    let st = St::new();

    // Changing the target also cancels pause checks and invalidates pending results.
    k::effect(Box::new(move || {
        if app.incognito.get() && app.transfer_remove_target.with_untracked(Option::is_some) {
            st.ack.set(false);
            if !untrack(move || st.locked()) {
                app.transfer_remove_target.set(None);
            }
        }
    }));

    k::effect(Box::new(move || {
        let rows = st.audit_matches.get();
        let dr = st.dry_run_preview.get();
        let a_err = st.audit_err.get();
        let dr_err = st.dry_run_err.get();
        let loading = st.audit_loading.get() || st.dry_run_busy.get();
        let safety = parse_transfer_remove_safety(&rows, &a_err, &dr, &dr_err, loading);
        st.remove_blocked.set(safety.remove_blocked);
        if !loading && app.transfer_remove_target.get_untracked().is_some() {
            st.ever_ready.set(!safety.remove_blocked);
            if !safety.remove_blocked && !st.pause_sending.get_untracked() {
                st.clear_pause();
            }
        }
    }));

    k::effect(Box::new(move || {
        let _ = st.recheck_tick.get();
        st.audit_epoch.update(|n| *n = n.wrapping_add(1));
        let epoch = st.audit_epoch.get_untracked();
        let Some(target) = app.transfer_remove_target.get() else {
            st.last_target_key.set(String::new());
            st.reset_target();
            st.ack.set(false);
            st.audit_loading.set(false);
            st.audit_err.set(String::new());
            st.audit_matches.set(Vec::new());
            return;
        };
        let key = target_key(&target.hashes);
        if st.last_target_key.get_untracked() != key {
            st.last_target_key.set(key);
            st.reset_target();
        }
        st.ack.set(false);
        st.audit_err.set(String::new());
        st.clear_preview();
        st.audit_matches.set(Vec::new());
        st.audit_loading.set(true);
        let hashes = target.hashes.clone();
        spawn_req_res(
            "GET",
            "/api/v1/guardian/audit".to_string(),
            None,
            Box::new(move |res| {
                if st.audit_epoch.try_get_untracked() != Some(epoch) {
                    return;
                }
                let _ = st.audit_loading.try_set(false);
                match res {
                    Ok(v) => {
                        let _ = st.audit_err.try_set(String::new());
                        let matched = arr_field(&v, &["entries", "items", "transfers"])
                            .iter()
                            .filter(|e| {
                                let h = s_field(e, &["info_hash", "hash"]);
                                hashes.iter().any(|t| t.eq_ignore_ascii_case(h))
                            })
                            .cloned()
                            .collect();
                        let _ = st.audit_matches.try_set(matched);
                    }
                    Err(e) => {
                        let _ = st.audit_err.try_set(e.to_string());
                        let _ = st.audit_matches.try_set(Vec::new());
                    }
                }
            }),
        );
    }));

    k::effect(Box::new(move || {
        let _ = st.recheck_tick.get();
        let _ = st.preview_tick.get();
        st.preview_epoch.update(|n| *n = n.wrapping_add(1));
        let epoch = st.preview_epoch.get_untracked();
        st.ack.set(false);
        st.remove_blocked.set(true);
        st.dry_run_preview.set(Value::Null);
        let pol = st.delete_policy.get();
        let Some(target) = app.transfer_remove_target.get() else {
            st.dry_run_busy.set(false);
            st.clear_preview();
            return;
        };
        let hashes = target.hashes;
        let is_private = target.is_private;
        if hashes.is_empty() {
            st.dry_run_busy.set(false);
            st.dry_run_err
                .set("No target transfer hashes specified.".into());
            return;
        }
        st.dry_run_busy.set(true);
        st.clear_preview();
        let check_hashes = hashes.clone();
        let check_pol = pol.clone();
        let mut payload = json!({
            "hashes": hashes,
            "action": { "action": "remove", "delete_policy": pol },
            "dry_run": true
        });
        attach_attempt(
            &mut payload,
            check_hashes.len() == 1,
            &st.resolved_attempt.get_untracked(),
        );
        spawn_req_res(
            "POST",
            "/api/v1/transfers/batch".to_string(),
            Some(payload),
            Box::new(move |res| {
                if st.preview_epoch.try_get_untracked() != Some(epoch) {
                    return;
                }
                match res {
                    Ok(v) => {
                        let _ = st.dry_run_busy.try_set(false);
                        let deleting = pol == "safe_hardlink";
                        let files = v.get("unshared_files_to_delete").and_then(Value::as_u64);
                        let wrong_target = b_field(&v, &["verified_empty_queue"])
                            && !matches!(check_hashes.as_slice(), [h] if v.pointer("/hashes/0")
                                .and_then(Value::as_str).is_some_and(|x| x.eq_ignore_ascii_case(h)));
                        if st.pause_sending.try_get_untracked() != Some(true) {
                            st.clear_pause();
                        }
                        if wrong_target
                            || v.get("delete_policy")
                                .is_some_and(|p| p.as_str() != Some(pol.as_str()))
                            || v.get("dry_run").is_some_and(|p| p.as_bool() != Some(true))
                            || (deleting && files.is_none())
                            || (!deleting && files.unwrap_or(0) != 0)
                            || v.get("files_to_remove").is_some_and(|names| {
                                names.as_array().map(|a| a.len() as u64) != files
                            })
                        {
                            let _ = st.dry_run_err.try_set(
                                "File impact could not be verified. Try checking again.".into(),
                            );
                            return;
                        }
                        let _ = st.dry_run_err.try_set(String::new());
                        let _ = st
                            .review_digest
                            .try_set(s_field(&v, &["review_digest"]).trim().into());
                        let _ = st
                            .policy_digest
                            .try_set(s_field(&v, &["policy_digest"]).trim().into());
                        let _ = st.dry_run_preview.try_set(v);
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        if check_hashes.len() == 1
                            && needs_attempt_ref(&msg)
                            && st.attempt_tried.try_get_untracked() == Some(false)
                        {
                            let _ = st.attempt_tried.try_set(true);
                            let h = check_hashes[0].clone();
                            spawn_local(async move {
                                let att = fetch_single_attempt(&h).await;
                                if st.preview_epoch.try_get_untracked() != Some(epoch) {
                                    return;
                                }
                                if let Some(att) = att {
                                    let _ = st.resolved_attempt.try_set(Some(att));
                                    let _ = st.preview_tick.try_update(|n| *n += 1);
                                } else {
                                    let _ = st.dry_run_busy.try_set(false);
                                    let _ = st.dry_run_err.try_set(msg);
                                }
                            });
                            return;
                        }
                        let _ = st.dry_run_busy.try_set(false);
                        st.clear_preview();
                        let _ = st.dry_run_preview.try_set(Value::Null);
                        let _ = st.dry_run_err.try_set(msg.clone());
                        if st.pausing.try_get_untracked() == Some(true)
                            && st.pause_sending.try_get_untracked() != Some(true)
                        {
                            let rows = st.audit_matches.try_get_untracked().unwrap_or_default();
                            let needs_pause = can_pause_for_incomplete_review(
                                &check_hashes,
                                is_private,
                                &check_pol,
                                &rows,
                                &msg,
                            );
                            let left = st.pause_retries.try_get_untracked().unwrap_or(0);
                            if needs_pause && left > 0 {
                                let _ = st.pause_retries.try_set(left - 1);
                                let ms = 250 + u64::from(5 - left) * 200;
                                set_timeout(
                                    move || {
                                        if st.preview_epoch.try_get_untracked() == Some(epoch) {
                                            let _ = st.preview_tick.try_update(|n| *n += 1);
                                        }
                                    },
                                    std::time::Duration::from_millis(ms),
                                );
                            } else {
                                st.clear_pause();
                                if needs_pause {
                                    app.toast(
                                        "warn",
                                        "Transfer has not paused yet in your client. Wait a moment or try again.",
                                    );
                                }
                            }
                        }
                    }
                }
            }),
        );
    }));

    k::show_if(
        Box::new(move || !app.incognito.get() && app.transfer_remove_target.with(Option::is_some)),
        Box::new(move || {
            k::dyn_v(Box::new(move || {
                let Some(target) = app.transfer_remove_target.get() else {
                    return sk::empty();
                };
                let hashes = target.hashes.clone();
                let count = hashes.len();
                let is_private = target.is_private;
                let close = move || {
                    if !st.busy.get_untracked() && !st.pausing.get_untracked() {
                        app.transfer_remove_target.set(None);
                    }
                };
                let p_hashes = hashes.clone();
                let a_hashes = hashes.clone();
                let f_hashes = hashes;

                let phase_panel = k::dyn_v(Box::new(move || {
                    let (phase, safety, rows, dr, pol) = st.eval(&p_hashes, is_private);
                    match phase {
                        Phase::Checking => div_role(
                            "field-hint",
                            "status",
                            vec![k::span(
                                "",
                                if st.pausing.get_untracked() {
                                    "Pausing transfer and checking files…"
                                } else {
                                    "Checking seeding rules and files…"
                                }
                                .into(),
                            )],
                        ),
                        Phase::NeedsPause => div_role(
                            "banner warn",
                            "status",
                            vec![dom::el(
                                "f-1 mw-0 stack g-4",
                                vec![
                                    k::strong(if count == 1 {
                                        "Pause transfer to check files".into()
                                    } else {
                                        crate::api::fmt_wrap(
                                            "Pause ",
                                            &count,
                                            " transfers to check files",
                                        )
                                    }),
                                    k::div_text(
                                        "remove-note",
                                        if count == 1 {
                                            "This incomplete transfer is still active in your download client. Pause it first so Monarr can inspect partial files safely before removal."
                                        } else {
                                            "These incomplete transfers are still active in your download client. Pause them first so Monarr can inspect partial files safely before removal."
                                        }
                                        .into(),
                                    ),
                                ],
                            )],
                        ),
                        Phase::Ready => render_ready(&safety, &dr, &pol),
                        Phase::Blocked => render_blocked(&safety, rows),
                        Phase::Unavailable => div_role(
                            "banner warn",
                            "alert",
                            vec![
                                sk::status_badge("warn", "Safety: Unknown".into()),
                                k::span(
                                    "sensitive-text",
                                    humanize_removal_error(&safety.unknown_reason),
                                ),
                            ],
                        ),
                    }
                }));

                let phase2 = k::dyn_v(Box::new(move || {
                    let (phase, _, _, dr, pol) = st.eval(&a_hashes, is_private);
                    if phase != Phase::Ready
                        && !(phase == Phase::Checking
                            && st.ever_ready.get()
                            && !st.pausing.get_untracked())
                    {
                        return sk::empty();
                    }
                    let t = noun(count);
                    let text = if pol != "safe_hardlink" {
                        crate::api::sbuf!("Remove ", count, " ", t, " and keep all files on disk.")
                    } else if unshared_count(&dr) == Some(0) {
                        crate::api::sbuf!(
                            "Remove ",
                            count,
                            " ",
                            t,
                            " and leave all files in place."
                        )
                    } else {
                        crate::api::sbuf!(
                            "I reviewed which files will move to .RecycleBin when I remove ",
                            count,
                            " ",
                            t,
                            "."
                        )
                    };
                    view! {
                        <label class="remove-check remove-ack">
                            <input
                                type="checkbox"
                                disabled=move || st.unavailable()
                                prop:checked=move || st.ack.get()
                                on:change=move |ev| st.ack.set(event_target_checked(&ev))
                            />
                            <span>{text}</span>
                        </label>
                    }
                    .into_any()
                }));

                let foot_actions = k::dyn_v(Box::new(move || {
                    let (phase, safety, _, _, _) = st.eval(&f_hashes, is_private);
                    match phase {
                        Phase::NeedsPause => {
                            let list = f_hashes.clone();
                            k::btn_dis(
                                "btn remove-submit",
                                "Pause and continue",
                                Box::new(move || st.pausing.get()),
                                "",
                                Box::new(move || st.submit_pause(app, list.clone())),
                            )
                        }
                        Phase::Blocked => {
                            let mut btns = vec![k::btn(
                                "btn",
                                "Check again",
                                Box::new(move || st.recheck_tick.update(|n| *n += 1)),
                            )];
                            if safety.hold_count > 0
                                || mentions_seeding_policy(&safety.unknown_reason)
                            {
                                btns.push(k::btn(
                                    "btn remove-submit",
                                    "Review seeding rules",
                                    Box::new(move || {
                                        app.transfer_remove_target.set(None);
                                        app.escape_tick.update(|n| *n += 1);
                                        app.navigate(crate::state::Route::Ops(
                                            crate::state::OpsTab::Guardian,
                                        ));
                                    }),
                                ));
                            }
                            dom::el("flex wrap g-8", btns)
                        }
                        Phase::Unavailable => k::btn(
                            "btn",
                            "Try again",
                            Box::new(move || st.recheck_tick.update(|n| *n += 1)),
                        ),
                        Phase::Checking if st.pausing.get_untracked() || !st.ever_ready.get() => {
                            k::btn_dis(
                                "btn remove-submit",
                                if st.pausing.get_untracked() {
                                    "Pausing…"
                                } else {
                                    "Checking…"
                                },
                                Box::new(|| true),
                                "",
                                Box::new(|| {}),
                            )
                        }
                        Phase::Ready | Phase::Checking => {
                            let list = f_hashes.clone();
                            dom::btn_dyn_boxed(
                                Box::new(move || {
                                    let del = st.delete_policy.get() == "safe_hardlink";
                                    let zero = st.dry_run_preview.with(unshared_count) == Some(0);
                                    if del && !zero {
                                        "btn remove-submit danger"
                                    } else {
                                        "btn remove-submit"
                                    }
                                }),
                                Box::new(move || !st.ack.get() || st.unavailable()),
                                Box::new(move || {
                                    if st.busy.get() {
                                        "Removing…".into()
                                    } else if st.delete_policy.get() == "torrent_only" {
                                        "Remove and keep files".into()
                                    } else if let Some(n) = st.dry_run_preview.with(unshared_count)
                                    {
                                        if n == 0 {
                                            crate::api::fmt_pre("Remove ", noun(count))
                                        } else if n == 1 {
                                            "Remove and move 1 file".into()
                                        } else {
                                            crate::api::fmt_wrap("Remove and move ", &n, " files")
                                        }
                                    } else {
                                        "Remove and move unshared files".into()
                                    }
                                }),
                                Box::new(move || st.submit_remove(app, list.clone())),
                            )
                        }
                    }
                }));

                let policy_fieldset = dom::el(
                    "stack g-4",
                    vec![
                        k::strong("What should happen to the files?".into()),
                        policy_choice(
                            st,
                            "torrent_only",
                            "Keep all files on disk",
                            "Remove from your download client only. All files stay on disk.",
                        ),
                        policy_choice(
                            st,
                            "safe_hardlink",
                            "Move unshared files to .RecycleBin",
                            "Shared files stay in place. Files in .RecycleBin still use disk space.",
                        ),
                    ],
                );

                let heading = if count == 1 {
                    "Remove transfer".into()
                } else {
                    crate::api::fmt_wrap("Remove ", &count, " transfers")
                };
                let subtitle = crate::api::sbuf!(
                    count,
                    " ",
                    noun(count),
                    " · ",
                    target.tracker,
                    if is_private {
                        " · Private tracker"
                    } else {
                        ""
                    }
                );

                modal_shell(
                    "backdrop confirm-layer",
                    "modal-card library-removal",
                    "Remove Transfer Confirmation",
                    Box::new(close),
                    vec![
                        dom::el(
                            "mw-0",
                            vec![
                                h3_el("", heading),
                                k::div_text("remove-subject sensitive-text", target.label),
                                k::div_text("card-sub sensitive-text", subtitle),
                            ],
                        ),
                        k::btn_dis(
                            "btn sm",
                            "Close",
                            Box::new(move || st.locked()),
                            "",
                            Box::new(close),
                        ),
                    ],
                    vec![dom::el(
                        "remove-review",
                        vec![policy_fieldset, phase_panel, phase2],
                    )],
                    Some(vec![
                        k::btn_dis(
                            "btn",
                            "Cancel",
                            Box::new(move || st.locked()),
                            "",
                            Box::new(close),
                        ),
                        foot_actions,
                    ]),
                )
            }))
        }),
    )
}
