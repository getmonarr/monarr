use crate::api::{arr_field, b_field, s_field, spawn_req_res, url_encode};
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
    let msg_cls = if msg.starts_with("Privacy Mask ") {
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
            | "/api/v1/retention/queue/execute"
    )
}

#[inline(never)]
fn parse_danger_preview_ex(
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
            "Loading preview receipt...".into(),
        );
    }
    let err = preview_err.trim();
    if !err.is_empty() || preview.is_null() {
        return (
            true,
            String::new(),
            String::new(),
            crate::api::fmt_pre(
                "Safety Unknown: ",
                &(if err.is_empty() {
                    "preview unavailable"
                } else {
                    err
                }),
            ),
        );
    }
    let rd = s_field(preview, &["review_digest"]).trim().to_string();
    let pd = s_field(preview, &["policy_digest"]).trim().to_string();
    let disp = s_field(preview, &["disposition", "verdict"]).trim();
    let note = s_field(preview, &["summary", "message", "error"]);
    let missing = require_digests && (rd.is_empty() || pd.is_empty());
    let blocked = missing
        || crate::api::is_uncertain_text(disp)
        || crate::api::is_uncertain_text(note)
        || preview.get("safe_to_remove").and_then(Value::as_bool) == Some(false)
        || disp.eq_ignore_ascii_case("protected");
    let msg = if !blocked {
        if !rd.is_empty() && !pd.is_empty() {
            "Preview receipt verified (review & policy digests ready)."
        } else if !note.is_empty() {
            note
        } else {
            "Dry-run preview completed."
        }
    } else if missing {
        "Safety Unknown: missing review/policy receipt"
    } else if !note.is_empty() {
        note
    } else {
        "Safety Blocked: preview denied apply"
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
    parse_danger_preview_ex(preview, preview_err, loading, needs_preview, true)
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
            return dom::empty();
        };
        ack.set(false);
        action_error.set(String::new());
        let needs_preview = requires_scoped_preview(&req.endpoint);
        let require_digests = requires_digest_receipt(&req.endpoint);
        let _ = p_blk.try_set(needs_preview);
        let _ = p_digests.try_set(String::new());
        if needs_preview {
            let _ = p_load.try_set(true);
            let _ = p_note.try_set("Loading preview receipt...".into());
            let mut dry_payload = req.payload.clone();
            if let Some(obj) = dry_payload.as_object_mut() {
                obj.set_bool("dry_run", true);
            }
            spawn_req_res(
                static_method(&req.method),
                req.endpoint.clone(),
                Some(dry_payload),
                Box::new(move |res| {
                    if !preview_seq.is_current(req_seq) {
                        return;
                    }
                    let (blk, rd, pd, note) = match res {
                        Ok(v) => parse_danger_preview_ex(&v, "", false, true, require_digests),
                        Err(e) => parse_danger_preview_ex(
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
        let ack_label = req.ack_label.clone().unwrap_or_else(|| {
            "I have reviewed the impact above and want to execute this live action.".to_string()
        });
        let payload_policy = req
            .payload
            .get("delete_policy")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let payload_target_count = req
            .payload
            .get("info_hashes")
            .and_then(Value::as_array)
            .map(Vec::len);

        let req_exec = req.clone();
        let on_exec = move || {
            if !ack.get_untracked()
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
                                app.toast("ok", req.on_done_msg);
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
        if payload_policy.is_some() || payload_target_count.is_some() {
            let mut badges = Vec::<AnyView>::new();
            if let Some(n) = payload_target_count {
                badges.push(dom::span_t(
                    "badge accent mono",
                    crate::api::fmt_wrap("Targets: ", &(n), " selected"),
                ));
            }
            if let Some(p) = payload_policy {
                let cls = match p.as_str() {
                    "force_delete" => "badge danger mono",
                    "torrent_only" => "badge info mono",
                    _ => "badge warn mono",
                };
                badges.push(dom::span_t(
                    cls,
                    crate::api::fmt_pre("DeletePolicy: ", &(p)),
                ));
            }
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
        parse_danger_preview, parse_danger_preview_ex, requires_digest_receipt,
        requires_scoped_preview,
    };
    use crate::json_lite::{json, Value};

    #[test]
    fn danger_confirm_enforces_scoped_receipts_for_guardian_and_retention() {
        assert!(requires_scoped_preview("/api/v1/guardian/prune"));
        assert!(requires_scoped_preview("/api/v1/guardian/orphans/stage"));
        assert!(requires_scoped_preview("/api/v1/retention/queue/execute"));
        assert!(requires_scoped_preview("/api/v1/hygiene/execute"));
        assert!(requires_scoped_preview("/api/v1/transcode/execute"));
        assert!(requires_digest_receipt("/api/v1/guardian/prune"));
        assert!(!requires_digest_receipt("/api/v1/hygiene/execute"));
        assert!(!requires_digest_receipt("/api/v1/transcode/execute"));
        assert!(!requires_scoped_preview("/api/v1/transfers/abc/blocklist"));

        let (ht_err, _, _, _) =
            parse_danger_preview_ex(&Value::Null, "offline", false, true, false);
        assert!(ht_err);
        let (ht_ok, _, _, _) = parse_danger_preview_ex(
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
}
