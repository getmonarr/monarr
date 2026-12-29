use crate::api::{arr_field, b_field, i_field, s_field, spawn_req_res, url_encode};
use crate::components::dom::{self, IconKind};
use crate::json_lite::Value;
use crate::state::{AppState, FetchSeq};
use leptos::prelude::*;

fn static_method(m: &str) -> &'static str {
    match m {
        "DELETE" => "DELETE",
        "PUT" => "PUT",
        "PATCH" => "PATCH",
        "GET" => "GET",
        _ => "POST",
    }
}

#[inline(never)]
fn check_str(sig: RwSignal<bool>, label: String) -> AnyView {
    view! {
        <label class="check-row">
            <input type="checkbox" prop:checked=move || sig.get() on:change=move |ev| sig.set(event_target_checked(&ev)) />
            <span>{label}</span>
        </label>
    }
    .into_any()
}

#[inline(never)]
fn ext_link_btn(href: String, label: &'static str) -> AnyView {
    dom::ext_link("btn xs", href, label)
}

#[inline(never)]
fn confirm_backdrop(on_close: Box<dyn Fn()>, body: Vec<AnyView>) -> AnyView {
    view! {
        <div class="backdrop confirm-layer" on:click=move |_| on_close()>
            <div class="modal-card narrow" role="dialog" aria-modal="true" on:click=move |ev| ev.stop_propagation()>
                {body}
            </div>
        </div>
    }
    .into_any()
}

#[inline(never)]
fn toast_card(cls: String, icon_kind: IconKind, msg: String, on_dismiss: Box<dyn Fn()>) -> AnyView {
    let msg_cls = if expect_context::<AppState>().incognito.get() {
        ""
    } else {
        "sensitive-text"
    };
    view! {
        <div class=cls role="status">
            <div class="flex ai-start">
                {dom::icon(icon_kind, 16)}
                <span class=msg_cls>{msg}</span>
            </div>
            <button class="btn xs ghost" type="button" aria-label="Dismiss notification" on:click=move |_| on_dismiss()>
                {dom::icon(IconKind::Close, 13)}
            </button>
        </div>
    }
    .into_any()
}

#[inline(never)]
pub fn toast_stack() -> AnyView {
    let app = expect_context::<AppState>();
    view! {
        <div class="toast-stack" aria-live="polite">
            {dom::dyn_v(move || {
                app.toasts
                    .get()
                    .into_iter()
                    .rev()
                    .map(|t| {
                        let cls = crate::api::fmt_pre("toast ", &(t.kind));
                        let id = t.id;
                        let icon = match t.kind.as_str() {
                            "ok" => IconKind::Check,
                            "warn" => IconKind::Warn,
                            "danger" => IconKind::Alert,
                            _ => IconKind::Info,
                        };
                        toast_card(
                            cls,
                            icon,
                            t.message,
                            Box::new(move || app.toasts.update(|list| list.retain(|x| x.id != id))),
                        )
                    })
                    .collect::<Vec<_>>()
                    .into_any()
            })}
        </div>
    }
    .into_any()
}

#[inline(never)]
fn requires_scoped_preview(endpoint: &str) -> bool {
    matches!(
        endpoint,
        "/api/v1/guardian/prune"
            | "/api/v1/guardian/orphans/stage"
            | "/api/v1/guardian/orphans/purge"
            | "/api/v1/retention/queue/execute"
            | "/api/v1/hygiene/execute"
            | "/api/v1/transcode/execute"
    )
}

#[inline(never)]
fn requires_digest_receipt(endpoint: &str) -> bool {
    matches!(
        endpoint,
        "/api/v1/guardian/prune"
            | "/api/v1/guardian/orphans/stage"
            | "/api/v1/guardian/orphans/purge"
            | "/api/v1/retention/queue/execute"
    )
}

fn prune_scope_badges(endpoint: &str, payload: &Value) -> Vec<(&'static str, String)> {
    if endpoint != "/api/v1/guardian/prune" {
        return Vec::new();
    }
    let mut badges = Vec::new();
    if let Some(n) = payload
        .get("info_hashes")
        .and_then(Value::as_array)
        .map(Vec::len)
    {
        badges.push((
            "badge accent mono",
            crate::api::fmt_wrap("Targets: ", &(n), " selected"),
        ));
    }
    if let Some(p) = payload.get("delete_policy").and_then(Value::as_str) {
        let (cls, label) = match p.trim().to_ascii_lowercase().as_str() {
            "force_delete" => ("badge danger", "Removal policy: Force Delete"),
            "torrent_only" => ("badge info", "Removal policy: Torrent Entry Only"),
            _ => ("badge warn", "Removal policy: Safe Hardlink"),
        };
        badges.push((cls, label.to_string()));
    }
    badges
}

/// Why the first chosen item was held back, and how many more were. The server
/// writes `item: reason`, and also lists every transfer nobody chose.
fn held_reason(payload: &Value, reply: &Value) -> Option<(String, usize)> {
    let chosen = arr_field(payload, &["info_hashes"]);
    let mut held = arr_field(reply, &["skipped"]).iter().filter_map(|row| {
        let (item, why) = row.as_str()?.split_once(": ")?;
        let ours = |h: &Value| h.as_str().is_some_and(|h| h.eq_ignore_ascii_case(item));
        (chosen.is_empty() || chosen.iter().any(ours)).then_some(why)
    });
    Some((held.next()?.to_string(), held.count()))
}

/// The toast after a live run. These endpoints answer 200 even when some or all
/// of the items were held back, so the counts decide what it says.
fn run_result(
    endpoint: &str,
    payload: &Value,
    reply: &Value,
    all_done: String,
) -> (&'static str, String) {
    let len = |v: &Value, key: &str| arr_field(v, &[key]).len();
    let num = |key: &str| i_field(reply, &[key]).max(0) as usize;
    if endpoint.starts_with("/api/v1/qbit/instances/") && endpoint.ends_with("/tuner") {
        if !b_field(reply, &["ok"]) {
            return (
                "warn",
                "The client did not confirm the change. Refresh the tuner status.".into(),
            );
        }
        if s_field(payload, &["action"]) == "rollback" && !b_field(reply, &["applied"]) {
            return (
                "warn",
                "No settings were restored. Check the current tuner mode and the saved rollback."
                    .into(),
            );
        }
        return ("ok", all_done);
    }
    if let Some(path) = endpoint.strip_prefix("/api/v1/subtitles/") {
        let confirmed = if let Some(id) = path.strip_prefix("blacklist/") {
            b_field(reply, &["unblocked"]) && url_encode(s_field(reply, &["block_id"])) == id
        } else if path.starts_with("tracks/") && path.ends_with("/blacklist") {
            let reviewed = &payload["expected"];
            ["provider", "provider_sub_id", "media_file_id"]
                .into_iter()
                .all(|key| {
                    reviewed[key]
                        .as_str()
                        .is_some_and(|s| !s.is_empty() && reply[key].as_str() == Some(s))
                })
        } else if let Some(id) = path.strip_prefix("tracks/") {
            if b_field(reply, &["deleted"]) && url_encode(s_field(reply, &["track_id"])) == id {
                if !b_field(reply, &["file_removed"]) {
                    return (
                        "warn",
                        "Track removed. Monarr did not confirm deleting the file.".into(),
                    );
                }
                true
            } else {
                false
            }
        } else {
            return ("ok", all_done);
        };
        return if confirmed {
            ("ok", all_done)
        } else {
            (
                "warn",
                "Couldn’t confirm the subtitle change. Check the refreshed list.".into(),
            )
        };
    }
    let (done, asked, verb) = match endpoint {
        "/api/v1/guardian/prune" => (len(reply, "pruned"), len(payload, "info_hashes"), "removed"),
        "/api/v1/guardian/orphans/stage" => (len(reply, "staged"), len(payload, "ids"), "moved"),
        "/api/v1/guardian/orphans/purge" => {
            let purged = len(reply, "purged");
            let req_n = len(payload, "ids");
            let asked = if req_n > 0 {
                req_n
            } else {
                purged + len(reply, "skipped")
            };
            (purged, asked, "deleted")
        }
        "/api/v1/retention/queue/execute" => (num("pruned"), num("evaluated"), "removed"),
        "/api/v1/hygiene/execute" => (
            num("removed_count") + num("quarantined_count"),
            num("flagged"),
            "removed or quarantined",
        ),
        "/api/v1/transcode/execute" => (usize::from(b_field(reply, &["executed"])), 1, "converted"),
        "/api/v1/secrets/extract-passkey" => {
            let changed = num("stored_count") + num("updated_count");
            (changed, changed, "imported")
        }
        _ => return ("ok", all_done),
    };
    // Current policy can turn a live request into a preview.
    let preview = b_field(reply, &["dry_run"]);
    let done = if preview { 0 } else { done };
    if done > 0 && done >= asked {
        return ("ok", all_done);
    }
    if asked == 0 {
        return ("warn", "Nothing was ready, so nothing changed.".into());
    }
    let mut text = crate::api::sbuf!(done, " of ", asked, " ", verb, ".");
    if preview {
        text.push_str(" Current policy only allows a preview.");
    } else if let Some((why, _)) = held_reason(payload, reply) {
        text.push_str(&crate::api::fmt_wrap(" Held back: ", &why, "."));
    } else {
        text.push_str(&crate::api::fmt_wrap(" ", &(asked - done), " held back."));
    }
    ("warn", text)
}

#[inline(never)]
fn parse_danger_preview_ex(
    payload: &Value,
    preview: &Value,
    preview_err: &str,
    loading: bool,
    needs_preview: bool,
    require_digests: bool,
) -> (bool, String, String, String) {
    if !needs_preview {
        return (false, String::new(), String::new(), String::new());
    }
    if loading {
        return (
            true,
            String::new(),
            String::new(),
            "Checking for changes…".into(),
        );
    }
    let err = preview_err.trim();
    if !err.is_empty() || preview.is_null() {
        let prefix = if !err.is_empty()
            && crate::api::classify_preview_error(err)
                == crate::api::PreviewErrorKind::PolicyProtected
        {
            "Safety: Protected — "
        } else {
            "Safety: Unknown — "
        };
        return (
            true,
            String::new(),
            String::new(),
            crate::api::fmt_pre(
                prefix,
                if err.is_empty() {
                    "preview unavailable"
                } else {
                    err
                },
            ),
        );
    }
    let rd = s_field(preview, &["review_digest"]).trim().to_string();
    let pd = s_field(preview, &["policy_digest"]).trim().to_string();
    let disp = s_field(preview, &["disposition", "verdict"]).trim();
    let note = s_field(preview, &["summary", "message", "error"]);
    let missing = require_digests && (rd.is_empty() || pd.is_empty());
    // Refresh safety on open, but never silently replace the selection that
    // the user has already reviewed with a newly returned selection.
    let prior_review = s_field(payload, &["review_digest"]).trim();
    let prior_policy = s_field(payload, &["policy_digest"]).trim();
    if (!prior_review.is_empty() && prior_review != rd)
        || (!prior_policy.is_empty() && prior_policy != pd)
    {
        return (
            true,
            String::new(),
            String::new(),
            "The selection or its protections changed. Close this dialog and preview again.".into(),
        );
    }
    if b_field(preview, &["deferred"]) || b_field(preview, &["hydration_degraded"]) {
        return (
            true,
            String::new(),
            String::new(),
            "This check could not finish. Preview again before continuing.".into(),
        );
    }
    let blocked = missing
        || crate::api::is_uncertain_text(disp)
        || crate::api::is_uncertain_text(note)
        || preview.get("safe_to_remove").and_then(Value::as_bool) == Some(false)
        || disp.eq_ignore_ascii_case("protected");
    let msg = if !blocked {
        if !rd.is_empty() && !pd.is_empty() {
            "Preview checked. The selection and its protections are current."
        } else if !note.is_empty() {
            note
        } else {
            "Preview complete. Nothing has changed yet."
        }
    } else if missing {
        "Monarr couldn’t verify this preview. Close the dialog and try again."
    } else if !note.is_empty() {
        note
    } else if let Some((why, more)) = held_reason(payload, preview) {
        let mut msg = crate::api::fmt_pre("Safety Blocked: ", &why);
        if more > 0 {
            msg.push_str(&crate::api::fmt_wrap(" (and ", &more, " more held back)"));
        }
        return (blocked, rd, pd, msg);
    } else {
        "This action is blocked by a safety check."
    };
    (blocked, rd, pd, msg.to_string())
}

#[cfg(test)]
fn parse_danger_preview(
    preview: &Value,
    preview_err: &str,
    loading: bool,
    needs_preview: bool,
) -> (bool, String, String, String) {
    parse_danger_preview_ex(
        &Value::Null,
        preview,
        preview_err,
        loading,
        needs_preview,
        true,
    )
}

#[inline(never)]
pub fn danger_confirm_modal() -> AnyView {
    let app = expect_context::<AppState>();
    let ack = dom::sig_bool(false);
    let busy = dom::sig_bool(false);
    let p_load = dom::sig_bool(false);
    let p_blk = dom::sig_bool(false);
    let p_digests = dom::sig_str("");
    let p_note = dom::sig_str("");
    let action_error = dom::sig_str("");
    let preview_seq = FetchSeq::new();

    dom::dyn_v(move || {
        let req_seq = preview_seq.next();
        let Some(req) = app.danger_confirm.get() else {
            busy.set(false);
            return dom::empty();
        };
        // Confirmations can arrive from asynchronous previews as well as clicks.
        // Retire a masked target before starting any additional review work.
        if !app.can_review_change() {
            app.danger_confirm.set(None);
            return dom::empty();
        }
        ack.set(false);
        action_error.set(String::new());
        let needs_preview = requires_scoped_preview(&req.endpoint);
        let require_digests = requires_digest_receipt(&req.endpoint);
        let _ = p_blk.try_set(needs_preview);
        let _ = p_digests.try_set(String::new());
        if needs_preview {
            let _ = p_load.try_set(true);
            let _ = p_note.try_set("Checking for changes…".into());
            let mut dry_payload = req.payload.clone();
            if let Some(obj) = dry_payload.as_object_mut() {
                obj.set_bool("dry_run", true);
            }
            let payload = req.payload.clone();
            spawn_req_res(
                static_method(&req.method),
                req.endpoint.clone(),
                Some(dry_payload),
                Box::new(move |res| {
                    if !preview_seq.is_current(req_seq) {
                        return;
                    }
                    let (blk, rd, pd, note) = match res {
                        Ok(v) => {
                            parse_danger_preview_ex(&payload, &v, "", false, true, require_digests)
                        }
                        Err(e) => parse_danger_preview_ex(
                            &payload,
                            &Value::Null,
                            &e.to_string(),
                            false,
                            true,
                            require_digests,
                        ),
                    };
                    let mut pair = rd;
                    pair.push('\n');
                    pair.push_str(&pd);
                    let _ = p_load.try_set(false);
                    let _ = p_blk.try_set(blk);
                    let _ = p_digests.try_set(pair);
                    let _ = p_note.try_set(note);
                }),
            );
        } else {
            let _ = p_load.try_set(false);
            let _ = p_note.try_set(String::new());
        }
        let title = req.title.clone();
        let subtitle = req.subtitle.clone();
        let blast = req.blast_summary.clone();
        let confirm_label = req.confirm_label.clone();
        let ack_label = req
            .ack_label
            .clone()
            .unwrap_or_else(|| "I understand what will change and want to continue.".to_string());

        let req_exec = req.clone();
        let on_exec = move || {
            if !preview_seq.is_current(req_seq)
                || !app.can_review_change()
                || !ack.get_untracked()
                || busy.get_untracked()
                || (needs_preview && (p_load.get_untracked() || p_blk.get_untracked()))
            {
                return;
            }
            busy.set(true);
            action_error.set(String::new());
            let mut req = req_exec.clone();
            if needs_preview {
                let dig = p_digests.get_untracked();
                let (rd, pd) = dig.split_once('\n').unwrap_or(("", ""));
                if let Some(obj) = req.payload.as_object_mut() {
                    if !rd.is_empty() {
                        obj.set_str("review_digest", rd);
                    }
                    if !pd.is_empty() {
                        obj.set_str("policy_digest", pd);
                    }
                }
            }
            let method = static_method(&req.method);
            let body = if method == "DELETE" && req.payload.is_null() {
                None
            } else {
                Some(req.payload.clone())
            };
            spawn_req_res(
                method,
                req.endpoint.clone(),
                body,
                Box::new(move |res| {
                    // A change of session or privacy mode can retire this confirmation
                    // before its response arrives. Never close a newer dialog.
                    if !preview_seq.is_current(req_seq) {
                        if res.is_ok() && app.current_session() {
                            app.trigger_refresh();
                        }
                        return;
                    }
                    busy.set(false);
                    match res {
                        Ok(v) => {
                            app.danger_confirm.set(None);
                            if req.method == "DELETE"
                                && req.endpoint.starts_with("/api/v1/buckets/")
                            {
                                app.active_bucket.set(String::new());
                                app.refresh_buckets();
                            }
                            if req.endpoint.ends_with("/grab-all") {
                                let queued = crate::api::i_field(&v, &["queued"]);
                                let seen = crate::api::i_field(&v, &["entries_seen"]);
                                app.toast(
                                    if queued > 0 { "ok" } else { "info" },
                                    crate::api::sbuf!(
                                        queued,
                                        " queued from ",
                                        seen,
                                        " channel videos"
                                    ),
                                );
                            } else {
                                let (tone, text) =
                                    run_result(&req.endpoint, &req.payload, &v, req.on_done_msg);
                                app.toast(tone, text);
                            }
                            app.trigger_refresh();
                        }
                        Err(e) => {
                            if req.endpoint.ends_with("/grab-all") {
                                let _ = action_error.try_set(e.to_string());
                            } else {
                                app.toast("danger", crate::api::fmt_pre("Action failed: ", &(e)))
                            }
                        }
                    }
                }),
            );
        };

        let mut body_kids = Vec::<AnyView>::new();
        body_kids.push(dom::dyn_v(move || {
            let msg = action_error.get();
            if msg.is_empty() {
                dom::empty()
            } else {
                dom::div_t("banner danger", msg)
            }
        }));
        let scope_badges = prune_scope_badges(&req.endpoint, &req.payload);
        if !scope_badges.is_empty() {
            let badges = scope_badges
                .into_iter()
                .map(|(cls, text)| dom::span_t(cls, text))
                .collect();
            body_kids.push(dom::el("flex wrap g-6", badges));
        }
        if needs_preview {
            body_kids.push(dom::dyn_v(move || {
                let cls = if p_load.get() {
                    "subbox field-hint"
                } else if p_blk.get() {
                    "banner danger"
                } else {
                    "banner info"
                };
                dom::el(
                    cls,
                    vec![dom::span_t("mono fs-12 sensitive-text", p_note.get())],
                )
            }));
        }
        body_kids.push(dom::el(
            "banner warn",
            vec![dom::span_t("sensitive-text", blast)],
        ));
        body_kids.push(check_str(ack, ack_label));

        let head = dom::el(
            "modal-head",
            vec![
                dom::el(
                    "",
                    vec![
                        dom::el(
                            "flex",
                            vec![
                                dom::icon(IconKind::Warn, 18),
                                dom::strong_cls("fs-155", title),
                            ],
                        ),
                        dom::div_t("card-sub sensitive-text", subtitle),
                    ],
                ),
                dom::btn_kids(
                    "btn sm ghost",
                    "Close confirmation dialog".to_string(),
                    "Close confirmation dialog".to_string(),
                    Box::new(move || {
                        if !busy.get_untracked() {
                            app.danger_confirm.set(None);
                        }
                    }),
                    vec![dom::icon(IconKind::Close, 15)],
                ),
            ],
        );
        let foot = dom::el(
            "modal-foot",
            vec![
                dom::btn_dyn(
                    || "btn",
                    move || busy.get(),
                    || "Cancel".to_string(),
                    move || {
                        if !busy.get_untracked() {
                            app.danger_confirm.set(None);
                        }
                    },
                ),
                dom::btn_dyn(
                    || "btn danger",
                    move || {
                        !ack.get() || busy.get() || (needs_preview && (p_load.get() || p_blk.get()))
                    },
                    move || {
                        if busy.get() {
                            "Executing...".to_string()
                        } else {
                            confirm_label.clone()
                        }
                    },
                    on_exec,
                ),
            ],
        );
        confirm_backdrop(
            Box::new(move || {
                if !busy.get_untracked() {
                    app.danger_confirm.set(None);
                }
            }),
            vec![head, dom::el("modal-body", body_kids), foot],
        )
    })
}

pub(super) fn safe_http_url(raw: &str) -> Option<String> {
    let t = raw.trim();
    let rest = t
        .strip_prefix("https://")
        .or_else(|| t.strip_prefix("http://"))?;
    (!rest.is_empty()).then(|| t.to_string())
}

fn alert_key(a: &Value) -> String {
    let id = s_field(a, &["id"]);
    if !id.is_empty() {
        return id.to_string();
    }
    let mut k = s_field(a, &["title", "kind"]).to_string();
    k.push('\0');
    k.push_str(s_field(a, &["message", "summary"]));
    k
}

#[inline(never)]
pub fn tv_nag_banner() -> AnyView {
    let app = expect_context::<AppState>();
    let snoozed_ids = RwSignal::new(Vec::<String>::new());

    Effect::new(move |_| {
        let tick = app.refresh_tick.get();
        if tick > 0 && app.auth.get_untracked().is_admin {
            spawn_req_res(
                "GET",
                "/api/v1/tv-alerts".to_string(),
                None,
                Box::new(move |res| {
                    if let Ok(v) = res {
                        if v.is_array() || v.get("alerts").is_some() || v.get("items").is_some() {
                            app.tv_alerts
                                .set(arr_field(&v, &["alerts", "items"]).to_vec());
                        }
                    }
                }),
            );
        }
    });

    dom::dyn_v(move || {
        let snoozed = snoozed_ids.get();
        let Some(a) =
            app.tv_alerts.get().into_iter().find(|a| {
                !b_field(a, &["resolved", "dismissed"]) && !snoozed.contains(&alert_key(a))
            })
        else {
            return dom::empty();
        };
        let alert_id = s_field(&a, &["id"]).to_string();
        let key = alert_key(&a);
        let title = s_field(&a, &["title", "kind"]).to_string();
        let msg = s_field(&a, &["message", "summary"]).to_string();
        let raw_url = ["action_url", "pr_url", "url"]
            .iter()
            .find_map(|k| {
                a.get(*k)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("");
        let mut left = vec![
            dom::span_t("badge warn", "Action Needed".to_string()),
            dom::strong_cls(
                "sensitive-text",
                if title.is_empty() {
                    "Alert".to_string()
                } else {
                    title
                },
            ),
            dom::span_t("field-hint sensitive-text", msg),
        ];
        if let Some(url) = safe_http_url(raw_url) {
            left.push(ext_link_btn(url, "Open PR"));
        }
        let mark_busy = dom::sig_bool(false);
        let right = vec![
            dom::btn("btn xs", "Dismiss", move || {
                let k = key.clone();
                snoozed_ids.update(|list| {
                    if !list.contains(&k) {
                        list.push(k);
                    }
                });
            }),
            dom::btn_dis_fn(
                "btn xs primary",
                "Mark Done",
                Box::new(move || mark_busy.get()),
                "",
                Box::new(move || {
                    if mark_busy.get_untracked() {
                        return;
                    }
                    mark_busy.set(true);
                    let aid = alert_id.clone();
                    let ep = if aid.is_empty() {
                        "/api/v1/tv-alerts/clear-all".to_string()
                    } else {
                        crate::api::fmt_wrap("/api/v1/tv-alerts/", &(url_encode(&aid)), "/clear")
                    };
                    spawn_req_res(
                        "POST",
                        ep,
                        Some(crate::json_lite::json!({})),
                        Box::new(move |res| {
                            let _ = mark_busy.try_set(false);
                            match res {
                                Ok(_) => {
                                    if aid.is_empty() {
                                        app.tv_alerts.set(Vec::new());
                                    } else {
                                        app.tv_alerts.update(|list| {
                                            list.retain(|item| s_field(item, &["id"]) != aid);
                                        });
                                    }
                                    app.toast("ok", "Alert cleared");
                                }
                                Err(e) => app.toast(
                                    "danger",
                                    crate::api::fmt_pre("Failed to clear alert: ", &(e)),
                                ),
                            }
                        }),
                    );
                }),
            ),
        ];
        dom::el_role(
            "banner warn banner-flush",
            "alert",
            String::new(),
            false,
            vec![dom::el("flex wrap mw-0", left), dom::el("flex", right)],
        )
    })
}

#[cfg(test)]
mod danger_preview_tests {
    use super::{
        parse_danger_preview, parse_danger_preview_ex, prune_scope_badges, requires_digest_receipt,
        requires_scoped_preview, run_result,
    };
    use crate::json_lite::{json, Value};

    #[test]
    fn a_second_preview_cannot_expand_the_reviewed_selection() {
        let payload = json!({"review_digest":"original","policy_digest":"policy"});
        for preview in [
            json!({"review_digest":"new","policy_digest":"policy"}),
            json!({"review_digest":"original","policy_digest":"new"}),
            json!({"review_digest":"original","policy_digest":"policy","deferred":true}),
        ] {
            let (blocked, _, _, _) =
                parse_danger_preview_ex(&payload, &preview, "", false, true, true);
            assert!(blocked);
        }
    }

    #[test]
    fn subtitle_actions_need_matching_receipts() {
        let action = |path: &str, body: &Value, response: &Value| {
            run_result(path, body, response, "Saved".into()).0
        };
        let empty = Value::Null;
        let item = json!({"media_file_id":"video","provider":"subdl","provider_sub_id":"123"});
        let body = json!({"expected":item.clone()});
        let block = "/api/v1/subtitles/tracks/track/blacklist";
        assert_eq!(action(block, &body, &item), "ok");
        assert_eq!(action(block, &body, &empty), "warn");
        assert_eq!(
            action(
                "/api/v1/subtitles/blacklist/block",
                &empty,
                &json!({"unblocked":true,"block_id":"other"})
            ),
            "warn"
        );
        assert_eq!(
            action(
                "/api/v1/subtitles/blacklist/block",
                &empty,
                &json!({"unblocked":true,"block_id":"block"})
            ),
            "ok"
        );
        let delete = "/api/v1/subtitles/tracks/track";
        assert_eq!(
            action(
                delete,
                &empty,
                &json!({"deleted":true,"file_removed":false,"track_id":"track"})
            ),
            "warn"
        );
        assert_eq!(
            action(
                delete,
                &empty,
                &json!({"deleted":true,"file_removed":true,"track_id":"track"})
            ),
            "ok"
        );
    }

    #[test]
    fn danger_confirm_enforces_scoped_receipts_for_guardian_and_retention() {
        assert!(requires_scoped_preview("/api/v1/guardian/prune"));
        assert!(requires_scoped_preview("/api/v1/guardian/orphans/stage"));
        assert!(requires_scoped_preview("/api/v1/guardian/orphans/purge"));
        assert!(requires_scoped_preview("/api/v1/retention/queue/execute"));
        assert!(requires_scoped_preview("/api/v1/hygiene/execute"));
        assert!(requires_scoped_preview("/api/v1/transcode/execute"));
        assert!(requires_digest_receipt("/api/v1/guardian/prune"));
        assert!(requires_digest_receipt("/api/v1/guardian/orphans/purge"));
        assert!(!requires_digest_receipt("/api/v1/hygiene/execute"));
        assert!(!requires_digest_receipt("/api/v1/transcode/execute"));
        assert!(!requires_scoped_preview("/api/v1/transfers/abc/blocklist"));

        let (blk_pol, _, _, msg_pol) = parse_danger_preview(
            &Value::Null,
            "orphan purge is locked by lock_dry_run",
            false,
            true,
        );
        assert!(blk_pol);
        assert!(msg_pol.starts_with("Safety: Protected"));

        let (ht_err, _, _, _) =
            parse_danger_preview_ex(&Value::Null, &Value::Null, "offline", false, true, false);
        assert!(ht_err);
        let (ht_ok, _, _, _) = parse_danger_preview_ex(
            &Value::Null,
            &json!({ "dry_run": true, "summary": "2 jobs ready" }),
            "",
            false,
            true,
            false,
        );
        assert!(!ht_ok);

        let (blk_err, _, _, _) = parse_danger_preview(&Value::Null, "stale", false, true);
        assert!(blk_err);

        let (blk_miss_pd, _, _, _) =
            parse_danger_preview(&json!({ "review_digest": "rev-1" }), "", false, true);
        assert!(blk_miss_pd);

        // A Guardian receipt can describe a held selection, e.g. a new active reader.
        // The receipt must not unlock confirmation when the backend vetoed the detach.
        let (held, _, _, _) = parse_danger_preview(
            &json!({
                "dry_run": true, "safe_to_remove": false, "pruned": [],
                "review_digest": "rev-1", "policy_digest": "pol-1"
            }),
            "",
            false,
            true,
        );
        assert!(held);

        let (blk_ok, rd, pd, _) = parse_danger_preview(
            &json!({ "dry_run": true, "review_digest": "rev-1234567890", "policy_digest": "pol-abcdef1234" }),
            "",
            false,
            true,
        );
        assert!(!blk_ok);
        assert_eq!(rd, "rev-1234567890");
        assert_eq!(pd, "pol-abcdef1234");
    }

    #[test]
    fn a_blocked_preview_says_why_the_chosen_transfer_was_held() {
        let (blocked, _, _, note) = parse_danger_preview_ex(
            &json!({ "info_hashes": ["BB", "CC"] }),
            &json!({
                "dry_run": true, "safe_to_remove": false, "review_digest": "r", "policy_digest": "p",
                "skipped": ["aa: not selected for approval", "bb: still seeding", "cc: in use"]
            }),
            "",
            false,
            true,
            true,
        );
        assert!(blocked);
        assert_eq!(note, "Safety Blocked: still seeding (and 1 more held back)");
    }

    #[test]
    fn a_live_run_only_succeeds_when_nothing_was_held_back() {
        let run = |endpoint: &str, payload: Value, reply: Value| {
            run_result(endpoint, &payload, &reply, "Done".into())
        };
        let tuner = "/api/v1/qbit/instances/main/tuner";
        let rollback = json!({"action":"rollback"});
        assert_eq!(
            run(
                tuner,
                rollback.clone(),
                json!({"ok":true,"dry_run":true,"applied":false})
            )
            .0,
            "warn"
        );
        assert_eq!(
            run(tuner, rollback, json!({"ok":true,"applied":true})).0,
            "ok"
        );
        let prune = "/api/v1/guardian/prune";
        let chosen = json!({ "info_hashes": ["aa", "bb"] });
        // Everything that was not chosen is listed too, and is not a failure.
        assert_eq!(
            run(
                prune,
                chosen.clone(),
                json!({ "pruned": ["aa", "bb"], "skipped": ["cc: not selected for approval"] })
            ),
            ("ok", "Done".to_string())
        );
        assert_eq!(
            run(
                prune,
                chosen.clone(),
                json!({ "pruned": ["aa"], "skipped": ["bb: error offline"] })
            ),
            (
                "warn",
                "1 of 2 removed. Held back: error offline.".to_string()
            )
        );
        // A forced preview lists what it would have removed.
        assert_eq!(
            run(
                prune,
                chosen,
                json!({ "dry_run": true, "pruned": ["aa", "bb"] })
            ),
            (
                "warn",
                "0 of 2 removed. Current policy only allows a preview.".to_string()
            )
        );
        let live = json!({ "dry_run": false });
        assert_eq!(
            run(
                "/api/v1/retention/queue/execute",
                live.clone(),
                json!({ "evaluated": 3, "pruned": 1, "blocked": 1, "deferred_watched": 1 })
            ),
            ("warn", "1 of 3 removed. 2 held back.".to_string())
        );
        // A failed removal is flagged but not counted as skipped.
        assert_eq!(
            run(
                "/api/v1/hygiene/execute",
                live.clone(),
                json!({ "flagged": 2, "removed_count": 1, "quarantined_count": 0, "skipped_count": 0 })
            ),
            (
                "warn",
                "1 of 2 removed or quarantined. 1 held back.".to_string()
            )
        );
        assert_eq!(
            run(
                "/api/v1/hygiene/execute",
                live.clone(),
                json!({ "flagged": 0 })
            ),
            ("warn", "Nothing was ready, so nothing changed.".to_string())
        );
        assert_eq!(
            run("/api/v1/config", live, Value::Null),
            ("ok", "Done".to_string())
        );
    }

    #[test]
    fn prune_scope_badges_only_appear_for_prune_and_avoid_raw_jargon() {
        assert!(prune_scope_badges(
            "/api/v1/guardian/rules/tracker",
            &json!({ "id": "r1", "min_seed_hours": 10, "delete_policy": "safe_hardlink", "enabled": true }),
        )
        .is_empty());
        assert!(prune_scope_badges(
            "/api/v1/guardian/rules/tracker",
            &json!({ "id": "r1", "delete_policy": "safe_hardlink", "enabled": false }),
        )
        .is_empty());

        let safe = prune_scope_badges(
            "/api/v1/guardian/prune",
            &json!({ "info_hashes": ["aa", "bb"], "delete_policy": "safe_hardlink" }),
        );
        assert_eq!(
            safe,
            vec![
                ("badge accent mono", "Targets: 2 selected".to_string()),
                ("badge warn", "Removal policy: Safe Hardlink".to_string()),
            ]
        );
        let torrent_only = prune_scope_badges(
            "/api/v1/guardian/prune",
            &json!({ "delete_policy": "torrent_only" }),
        );
        assert_eq!(
            torrent_only,
            vec![(
                "badge info",
                "Removal policy: Torrent Entry Only".to_string()
            )]
        );
        let force = prune_scope_badges(
            "/api/v1/guardian/prune",
            &json!({ "delete_policy": "force_delete" }),
        );
        assert_eq!(
            force,
            vec![("badge danger", "Removal policy: Force Delete".to_string())]
        );
        for (_, label) in safe.into_iter().chain(torrent_only).chain(force) {
            assert!(!label.contains("DeletePolicy"));
            assert!(!label.contains("safe_hardlink"));
        }
    }
}
