use crate::api::{api_get, api_post, api_req, arr_field, b_field, s_field, url_encode};
use crate::components::icons::IconKind;
use crate::state::AppState;
use crate::views::schedule::kit as sk;
use crate::views::settings_setup::set_kit as hk;
use leptos::prelude::*;
use serde_json::Value;
use wasm_bindgen_futures::spawn_local;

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
    view! { <a class="btn xs" href=href target="_blank" rel="noopener noreferrer">{label}</a> }
        .into_any()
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
    view! {
        <div class=cls role="status">
            <div class="flex" style="align-items:flex-start;">
                {sk::icon(icon_kind, 16)}
                <span>{msg}</span>
            </div>
            <button class="btn xs ghost" type="button" aria-label="Dismiss notification" on:click=move |_| on_dismiss()>
                {sk::icon(IconKind::Close, 13)}
            </button>
        </div>
    }
    .into_any()
}

#[component]
pub fn ToastStack() -> impl IntoView {
    let app = expect_context::<AppState>();
    view! {
        <div class="toast-stack" aria-live="polite">
            {sk::dyn_v(move || {
                app.toasts
                    .get()
                    .into_iter()
                    .map(|t| {
                        let cls = format!("toast {}", t.kind);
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
}

#[component]
pub fn DangerConfirmModal() -> impl IntoView {
    let app = expect_context::<AppState>();
    let ack = hk::sig_bool(false);
    let busy = hk::sig_bool(false);

    sk::dyn_v(move || {
        let Some(req) = app.danger_confirm.get() else {
            return sk::empty();
        };
        ack.set(false);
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
            if !ack.get_untracked() || busy.get_untracked() {
                return;
            }
            busy.set(true);
            let req = req_exec.clone();
            spawn_local(async move {
                let res = api_req(&req.method, &req.endpoint, Some(req.payload.clone())).await;
                busy.set(false);
                match res {
                    Ok(_) => {
                        app.danger_confirm.set(None);
                        app.toast("ok", req.on_done_msg.clone());
                        app.trigger_refresh();
                    }
                    Err(e) => app.toast("danger", format!("Action failed: {e}")),
                }
            });
        };

        let mut body_kids = Vec::<AnyView>::new();
        if payload_policy.is_some() || payload_target_count.is_some() {
            let mut badges = Vec::<AnyView>::new();
            if let Some(n) = payload_target_count {
                badges.push(sk::span_t(
                    "badge accent mono",
                    format!("Targets: {n} selected"),
                ));
            }
            if let Some(p) = payload_policy {
                let cls = match p.as_str() {
                    "force_delete" => "badge danger mono",
                    "torrent_only" => "badge info mono",
                    _ => "badge warn mono",
                };
                badges.push(sk::span_t(cls, format!("DeletePolicy: {p}")));
            }
            body_kids.push(sk::el_s("flex wrap", "gap:6px;", badges));
        }
        body_kids.push(sk::el("banner warn", vec![sk::span_t("", blast)]));
        body_kids.push(check_str(ack, ack_label));

        let head = sk::el(
            "modal-head",
            vec![
                sk::el(
                    "",
                    vec![
                        sk::el(
                            "flex",
                            vec![
                                sk::icon(IconKind::Warn, 18),
                                sk::strong_s("font-size:15.5px;", title),
                            ],
                        ),
                        sk::div_t("card-sub", subtitle),
                    ],
                ),
                hk::btn_kids(
                    "btn sm ghost",
                    "",
                    String::new(),
                    String::new(),
                    Box::new(move || app.danger_confirm.set(None)),
                    vec![sk::icon(IconKind::Close, 15)],
                ),
            ],
        );
        let foot = sk::el(
            "modal-foot",
            vec![
                sk::btn_dyn(
                    || "btn",
                    move || busy.get(),
                    || "Cancel".to_string(),
                    move || app.danger_confirm.set(None),
                ),
                sk::btn_dyn(
                    || "btn danger",
                    move || !ack.get() || busy.get(),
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
            vec![head, sk::el("modal-body", body_kids), foot],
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
        id.to_string()
    } else {
        format!(
            "{}\0{}",
            s_field(a, &["title", "kind"]),
            s_field(a, &["message", "summary"])
        )
    }
}

#[component]
pub fn TvNagBanner() -> impl IntoView {
    let app = expect_context::<AppState>();
    let snoozed_ids = RwSignal::new(Vec::<String>::new());

    Effect::new(move |_| {
        let tick = app.refresh_tick.get();
        if tick > 0 && app.auth.get_untracked().is_admin {
            spawn_local(async move {
                if let Ok(v) = api_get("/api/v1/tv-alerts").await {
                    if v.is_array() || v.get("alerts").is_some() || v.get("items").is_some() {
                        app.tv_alerts
                            .set(arr_field(&v, &["alerts", "items"]).to_vec());
                    }
                }
            });
        }
    });

    sk::dyn_v(move || {
        let snoozed = snoozed_ids.get();
        let Some(a) =
            app.tv_alerts.get().into_iter().find(|a| {
                !b_field(a, &["resolved", "dismissed"]) && !snoozed.contains(&alert_key(a))
            })
        else {
            return sk::empty();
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
            sk::span_t("badge warn", "Action Needed".to_string()),
            sk::strong_t(if title.is_empty() {
                "Alert".to_string()
            } else {
                title
            }),
            sk::span_t("field-hint", msg),
        ];
        if let Some(url) = safe_http_url(raw_url) {
            left.push(ext_link_btn(url, "Open PR"));
        }
        let right = vec![
            sk::btn("btn xs", "Dismiss", move || {
                let k = key.clone();
                snoozed_ids.update(|list| {
                    if !list.contains(&k) {
                        list.push(k);
                    }
                });
            }),
            sk::btn("btn xs primary", "Mark Done", move || {
                let aid = alert_id.clone();
                spawn_local(async move {
                    let ep = if aid.is_empty() {
                        "/api/v1/tv-alerts/clear-all".to_string()
                    } else {
                        format!("/api/v1/tv-alerts/{}/clear", url_encode(&aid))
                    };
                    match api_post(&ep, serde_json::json!({})).await {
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
                        Err(e) => app.toast("danger", format!("Failed to clear alert: {e}")),
                    }
                });
            }),
        ];
        hk::div_role(
            "banner warn",
            "border-radius:0;border-left:none;border-right:none;",
            "alert",
            "",
            vec![
                sk::el_s("flex wrap", "min-width:0;", left),
                sk::el("flex", right),
            ],
        )
    })
}
