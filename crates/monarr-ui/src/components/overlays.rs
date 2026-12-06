use crate::api::{api_req, b_field, s_field};
use crate::components::icons::{Icon, IconKind};
use crate::state::AppState;
use leptos::prelude::*;
use serde_json::Value;
use wasm_bindgen_futures::spawn_local;

#[component]
pub fn ToastStack() -> impl IntoView {
    let app = expect_context::<AppState>();
    view! {
        <div class="toast-stack" aria-live="polite">
            <For
                each=move || app.toasts.get()
                key=|t| t.id
                children=move |t| {
                    let cls = format!("toast {}", t.kind);
                    let id = t.id;
                    let icon = match t.kind.as_str() {
                        "ok" => IconKind::Check,
                        "warn" => IconKind::Warn,
                        "danger" => IconKind::Alert,
                        _ => IconKind::Info,
                    };
                    view! {
                        <div class=cls role="status">
                            <div class="flex" style="align-items:flex-start;">
                                <Icon kind=icon size=16 />
                                <span>{t.message}</span>
                            </div>
                            <button
                                class="btn xs ghost"
                                type="button"
                                aria-label="Dismiss notification"
                                on:click=move |_| app.toasts.update(|list| list.retain(|x| x.id != id))
                            >
                                <Icon kind=IconKind::Close size=13 />
                            </button>
                        </div>
                    }
                }
            />
        </div>
    }
}

#[component]
pub fn DangerConfirmModal() -> impl IntoView {
    let app = expect_context::<AppState>();
    let ack = RwSignal::new(false);
    let busy = RwSignal::new(false);

    view! {
        <Show when=move || app.danger_confirm.get().is_some()>
            {move || {
                let req = app.danger_confirm.get().unwrap();
                ack.set(false);
                let title = req.title.clone();
                let subtitle = req.subtitle.clone();
                let blast = req.blast_summary.clone();
                let confirm_label = req.confirm_label.clone();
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

                let on_exec = {
                    let req = req.clone();
                    move |_| {
                        if !ack.get_untracked() || busy.get_untracked() {
                            return;
                        }
                        busy.set(true);
                        let req = req.clone();
                        spawn_local(async move {
                            let res = api_req(&req.method, &req.endpoint, Some(req.payload.clone())).await;
                            busy.set(false);
                            match res {
                                Ok(_) => {
                                    app.danger_confirm.set(None);
                                    app.toast("ok", req.on_done_msg.clone());
                                    app.trigger_refresh();
                                }
                                Err(e) => {
                                    app.toast("danger", format!("Action failed: {e}"));
                                }
                            }
                        });
                    }
                };

                view! {
                    <div
                        class="backdrop confirm-layer"
                        on:click=move |_| {
                            if !busy.get_untracked() {
                                app.danger_confirm.set(None);
                            }
                        }
                    >
                        <div
                            class="modal-card narrow"
                            role="dialog"
                            aria-modal="true"
                            on:click=move |ev| ev.stop_propagation()
                        >
                            <div class="modal-head">
                                <div>
                                    <div class="flex">
                                        <Icon kind=IconKind::Warn size=18 />
                                        <h3 style="font-size:15.5px;">{title}</h3>
                                    </div>
                                    <div class="card-sub">{subtitle}</div>
                                </div>
                                <button
                                    class="btn sm ghost"
                                    type="button"
                                    on:click=move |_| app.danger_confirm.set(None)
                                >
                                    <Icon kind=IconKind::Close size=15 />
                                </button>
                            </div>
                            <div class="modal-body">
                                {(payload_policy.is_some() || payload_target_count.is_some()).then(|| {
                                    let pol_badge = payload_policy.clone().map(|p| {
                                        let cls = match p.as_str() {
                                            "force_delete" => "badge danger mono",
                                            "torrent_only" => "badge info mono",
                                            _ => "badge warn mono",
                                        };
                                        view! { <span class=cls>{format!("DeletePolicy: {p}")}</span> }
                                    });
                                    let cnt_badge = payload_target_count.map(|n| {
                                        view! { <span class="badge accent mono">{format!("Targets: {n} selected")}</span> }
                                    });
                                    view! {
                                        <div class="flex wrap" style="gap:6px;">
                                            {cnt_badge}
                                            {pol_badge}
                                        </div>
                                    }
                                })}
                                <div class="banner warn">
                                    <span>{blast}</span>
                                </div>
                                <label class="check-row">
                                    <input
                                        type="checkbox"
                                        prop:checked=move || ack.get()
                                        on:change=move |ev| ack.set(event_target_checked(&ev))
                                    />
                                    <span>"I have verified the dry-run scope, hardlink/HnR safety status, and want to execute this live action."</span>
                                </label>
                            </div>
                            <div class="modal-foot">
                                <button
                                    class="btn"
                                    type="button"
                                    disabled=move || busy.get()
                                    on:click=move |_| app.danger_confirm.set(None)
                                >
                                    "Cancel"
                                </button>
                                <button
                                    class="btn danger"
                                    type="button"
                                    disabled=move || !ack.get() || busy.get()
                                    on:click=on_exec
                                >
                                    {move || if busy.get() { "Executing...".to_string() } else { confirm_label.clone() }}
                                </button>
                            </div>
                        </div>
                    </div>
                }
            }}
        </Show>
    }
}

#[component]
pub fn TvNagBanner() -> impl IntoView {
    let app = expect_context::<AppState>();
    let dismissed = RwSignal::new(false);

    let first_alert = move || -> Option<Value> {
        if dismissed.get() {
            return None;
        }
        app.tv_alerts
            .get()
            .into_iter()
            .find(|a| !b_field(a, &["resolved", "dismissed"]))
    };

    view! {
        <Show when=move || first_alert().is_some()>
            {move || {
                let a = first_alert().unwrap();
                let alert_id = s_field(&a, &["id"]).to_string();
                let title = s_field(&a, &["title", "kind"]).to_string();
                let msg = s_field(&a, &["message", "summary"]).to_string();
                let pr_url = s_field(&a, &["pr_url", "url"]).to_string();
                view! {
                    <div class="banner warn" style="border-radius:0;border-left:none;border-right:none;" role="alert">
                        <div class="flex wrap" style="min-width:0;">
                            <span class="badge warn">"Action Needed"</span>
                            <strong>{if title.is_empty() { "Alert".to_string() } else { title }}</strong>
                            <span class="field-hint">{msg}</span>
                            {(!pr_url.is_empty()).then(|| view! {
                                <a class="btn xs" href=pr_url target="_blank" rel="noopener noreferrer">"Open PR"</a>
                            })}
                        </div>
                        <div class="flex">
                            <button class="btn xs" type="button" on:click=move |_| dismissed.set(true)>"Dismiss"</button>
                            <button
                                class="btn xs primary"
                                type="button"
                                on:click=move |_| {
                                    let aid = alert_id.clone();
                                    spawn_local(async move {
                                        let ep = if aid.is_empty() {
                                            "/api/v1/tv-alerts/clear-all".to_string()
                                        } else {
                                            format!("/api/v1/tv-alerts/{}/clear", crate::api::url_encode(&aid))
                                        };
                                        match crate::api::api_post(&ep, serde_json::json!({})).await {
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
                                }
                            >
                                "Mark Done"
                            </button>
                        </div>
                    </div>
                }
            }}
        </Show>
    }
}
