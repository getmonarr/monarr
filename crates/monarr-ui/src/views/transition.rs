use crate::api::{
    arr_field, b_field, copy_to_clipboard, download_text_file, get_stored, i_field, s_field,
    set_stored, short_iso_time, spawn_req_res, url_encode,
};
use crate::components::dom::*;
use crate::json_lite::{json, Value};
use crate::shell::hydrate_shell;
use crate::state::{AppState, Route, SettingsTab};
use leptos::prelude::*;
use std::collections::{BTreeMap, BTreeSet};

const STORE_SESSION_KEY: &str = "monarr_transition_session_id";

#[derive(Clone, Copy)]
struct TxCtx {
    revision: RwSignal<u64>,
    status_val: RwSignal<Value>,
    live_cfg: RwSignal<Value>,
    artifacts_val: RwSignal<Value>,
    shadow_out: RwSignal<Value>,
    cutover_out: RwSignal<Value>,
    rollback_out: RwSignal<Value>,
    active_step: RwSignal<u8>,
    step_picked: RwSignal<bool>,
    busy: RwSignal<bool>,
    selected_domains: RwSignal<BTreeSet<String>>,
    stored_session: RwSignal<String>,
    action_err: RwSignal<Option<String>>,
    probe_localhost: RwSignal<bool>,
    use_default_paths: RwSignal<bool>,
    custom_docker: RwSignal<bool>,
    docker_target: RwSignal<String>,
    search_roots: RwSignal<String>,
    compose_files: RwSignal<String>,
    remote_kind: RwSignal<String>,
    remote_url: RwSignal<String>,
    remote_apps: RwSignal<Vec<(String, String)>>,
}

fn short_id(raw: &str) -> String {
    raw.chars().take(8).collect()
}

fn normalize_domain(raw: &str) -> String {
    let t = raw.trim().to_ascii_lowercase();
    if t == "crossseed" || t == "cross-seed" {
        "cross_seed".to_string()
    } else {
        t
    }
}

fn phase_meta(phase: &str) -> (&'static str, &'static str) {
    match phase {
        "discovered" => ("info", "Discovered"),
        "shadow_synced" => ("accent", "Shadow Synced"),
        "parity_verified" => ("warn", "Parity Checked"),
        "cutover_ready" => ("ok", "Cutover Ready"),
        "cut_over" => ("ok", "Cut Over Live"),
        "rolled_back" => ("warn", "Rolled Back"),
        _ => ("info", "Idle"),
    }
}

fn infer_domains_from_status(st: &Value) -> BTreeSet<String> {
    let saved = arr_field(st, &["cutover_domains"]);
    if !saved.is_empty() {
        return saved
            .iter()
            .filter_map(|v| v.as_str())
            .map(normalize_domain)
            .filter(|s| !s.is_empty())
            .collect();
    }
    let mut set = BTreeSet::new();
    for app in arr_field(st, &["capabilities"]) {
        if s_field(app, &["disposition"]) != "candidate" {
            continue;
        }
        let domain = normalize_domain(s_field(app, &["domain"]));
        if matches!(domain.as_str(), "tv" | "movies") {
            set.insert("compat_shims".to_string());
        }
        if !domain.is_empty() {
            set.insert(domain);
        }
    }
    set
}

fn available_domains(st: &Value) -> Vec<String> {
    arr_field(st, &["cutover_domains_available"])
        .iter()
        .filter_map(Value::as_str)
        .map(normalize_domain)
        .collect()
}

fn parse_path_list(raw: &str) -> Vec<String> {
    raw.split([',', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn str_list(v: &Value, key: &str) -> Vec<String> {
    arr_field(v, &[key])
        .iter()
        .filter_map(|x| x.as_str().map(ToString::to_string))
        .collect()
}

fn apply_status_snapshot(ctx: TxCtx, v: Value) {
    if ctx.status_val.is_disposed() {
        return;
    }
    let sid = s_field(&v, &["session_id"]).to_string();
    if !sid.is_empty() {
        set_stored(STORE_SESSION_KEY, &sid, true);
        ctx.stored_session.set(sid);
    }
    if let Some(art) = v.pointer("/plan/artifacts").filter(|x| x.is_object()) {
        ctx.artifacts_val.set(art.clone());
    }
    if ctx.selected_domains.get_untracked().is_empty() {
        let inferred = infer_domains_from_status(&v);
        if !inferred.is_empty() {
            ctx.selected_domains.set(inferred);
        }
    }
    if !ctx.step_picked.get_untracked() {
        let step = match s_field(&v, &["phase"]) {
            "discovered" => 2,
            "shadow_synced" => 3,
            "parity_verified" | "cutover_ready" | "cut_over" | "rolled_back" => 4,
            _ => 1,
        };
        ctx.active_step.set(step);
    }
    ctx.status_val.set(v);
}

fn refresh_tx_state(ctx: TxCtx, app: Option<AppState>) {
    let Some(previous) = ctx.revision.try_get_untracked() else {
        return;
    };
    let revision = previous.wrapping_add(1);
    ctx.revision.set(revision);
    spawn_req_res(
        "GET",
        "/api/v1/transition/status".to_string(),
        None,
        Box::new(move |res| {
            if ctx.revision.try_get_untracked() != Some(revision) {
                return;
            }
            match res {
                Ok(v) => apply_status_snapshot(ctx, v),
                Err(e) => {
                    let _ = ctx
                        .action_err
                        .try_set(Some(format!("Failed to load transition status: {e}")));
                }
            }
        }),
    );
    spawn_req_res(
        "GET",
        "/api/v1/config".to_string(),
        None,
        Box::new(move |res| {
            if ctx.revision.try_get_untracked() != Some(revision) {
                return;
            }
            match res {
                Ok(cfg) => {
                    let _ = ctx.live_cfg.try_set(cfg);
                }
                Err(e) => {
                    let _ = ctx
                        .action_err
                        .try_set(Some(format!("Failed to load live config: {e}")));
                }
            }
        }),
    );
    if let Some(a) = app {
        hydrate_shell(a);
        a.trigger_refresh();
    }
}

fn count_discover_overrides(ctx: TxCtx) -> usize {
    usize::from(!ctx.probe_localhost.get())
        + usize::from(!ctx.use_default_paths.get())
        + usize::from(ctx.custom_docker.get())
        + parse_path_list(&ctx.search_roots.get()).len()
        + parse_path_list(&ctx.compose_files.get()).len()
        + ctx.remote_apps.get().len()
}

fn is_session_active(st: &Value) -> bool {
    let phase = s_field(st, &["phase"]);
    let has_phase = !phase.is_empty() && phase != "idle";
    has_phase || st.get("discovery").is_some_and(Value::is_object)
}

fn tablist_div(cls: &'static str, aria: &'static str, child: AnyView) -> AnyView {
    el_role(cls, "tablist", aria.to_string(), false, vec![child])
}

fn guarantee_card(title: &'static str, detail: &'static str) -> AnyView {
    el(
        "subbox stack g-4",
        vec![
            div_t("field-label fg-1", title.to_string()),
            div_t("field-hint", detail.to_string()),
        ],
    )
}

fn orientation_body(app: AppState) -> AnyView {
    el(
        "explainer-banner",
        vec![el(
            "explainer-banner-body g-10",
            vec![
                el(
                    "row g-8",
                    vec![
                        strong_cls("fs-md", "What is Transition Studio?".to_string()),
                        span_t("badge info", "Optional Guided Wizard".to_string()),
                    ],
                ),
                div_t(
                    "fs-sm fg-2 lh-145",
                    "Transition Studio is a safe, guided migration wizard for moving from an existing *arr stack (Sonarr, Radarr, Prowlarr, Bazarr, autobrr, cross-seed, qBittorrent, Overseerr, Plex) into Monarr.".to_string(),
                ),
                el(
                    "tx-grid-220",
                    vec![
                        guarantee_card(
                            "1. Read-Only Discovery",
                            "Scans running containers/configs without editing or stopping your legacy apps.",
                        ),
                        guarantee_card(
                            "2. Parallel Shadow Sync",
                            "Verifies zero-copy hardlink compatibility and mirrors catalogs safely before touching live traffic.",
                        ),
                        guarantee_card(
                            "3. Reversible Cutover",
                            "Checks parity scores first and gives a 1-click rollback plan if anything looks off.",
                        ),
                    ],
                ),
                el(
                    "row g-8 pt-2",
                    vec![
                        span_kids(
                            "field-hint",
                            vec![
                                strong_t("Already native? ".to_string()),
                                text("Starting fresh or already managing everything directly in Monarr? You can skip Transition Studio — nothing here is required."),
                            ],
                        ),
                        btn("btn xs", "Open Setup", move || {
                            app.navigate(Route::Settings(SettingsTab::Setup));
                        }),
                    ],
                ),
            ],
        )],
    )
}

fn orientation_banner(ctx: TxCtx, app: AppState) -> AnyView {
    dyn_v(move || {
        let st = ctx.status_val.get();
        if !is_session_active(&st) {
            orientation_body(app)
        } else {
            details_box(
                "subbox stack",
                "ptr fw-600 fs-sm fg-2",
                span_kids(
                    "flex wrap",
                    vec![
                        text("About Transition Studio & Safety Guarantees"),
                        span_t("badge info", "3 Safety Guarantees".to_string()),
                    ],
                ),
                vec![el("mt-4", vec![orientation_body(app)])],
            )
        }
    })
}

fn step_tab_btn(
    ctx: TxCtx,
    idx: u8,
    num: &'static str,
    title: &'static str,
    subtitle: &'static str,
    active: bool,
    done: bool,
) -> AnyView {
    let cls = if active {
        "step-pill active"
    } else if done {
        "step-pill done"
    } else {
        "step-pill"
    };
    let state_lbl = if done {
        "Done ✓"
    } else if active {
        "Current"
    } else {
        "Pending"
    };
    let state_cls = if done {
        "step-num fg-ok"
    } else if active {
        "step-num fg-accent"
    } else {
        "step-num"
    };
    let heading = crate::api::sbuf!(num, " · ", title);
    view! {
        <button
            class=cls
            type="button"
            role="tab"
            aria-selected=if active { "true" } else { "false" }
            aria-current=if active { Some("step") } else { None }
            on:click=move |_| {
                ctx.step_picked.set(true);
                ctx.active_step.set(idx);
            }
        >
            <span class=state_cls>{state_lbl}</span>
            <span class="fw-600 fs-13 fg-1 mw-0">{heading}</span>
            <span class="field-hint mw-0 lh-13">{subtitle}</span>
        </button>
    }
    .into_any()
}

fn fallback_structured(value: Value, empty_hint: &'static str) -> AnyView {
    details_box(
        "debug-raw",
        "",
        text("Inspect structured payload & raw JSON"),
        vec![el("mt-8", vec![structured(value, empty_hint, true)])],
    )
}

fn checklist_row(tone: &'static str, status_lbl: String, title: String, detail: String) -> AnyView {
    el(
        "subbox row",
        vec![
            el(
                "stack mw-0 g-3 f-220",
                if detail.is_empty() {
                    vec![div_t("sensitive-text fs-125 fw-600", title)]
                } else {
                    vec![
                        div_t("sensitive-text fs-125 fw-600", title),
                        div_t("field-hint sensitive-text", detail),
                    ]
                },
            ),
            status_badge(tone, status_lbl),
        ],
    )
}

fn bullet_banner(tone_cls: &'static str, heading: &'static str, items: Vec<String>) -> AnyView {
    if items.is_empty() {
        return empty();
    }
    let rows: Vec<AnyView> = items
        .into_iter()
        .map(|msg| div_t("sensitive-text", crate::api::fmt_pre("• ", &(msg))))
        .collect();
    el(
        tone_cls,
        vec![el(
            "stack w-full g-4",
            vec![strong_t(heading.to_string()), el("stack", rows)],
        )],
    )
}

fn pill_strip(title: &'static str, items: Vec<String>, cls: &'static str) -> AnyView {
    if items.is_empty() {
        return empty();
    }
    let chips: Vec<AnyView> = items.into_iter().map(|it| span_t(cls, it)).collect();
    el(
        "subbox stack",
        vec![
            div_t("field-label", title.to_string()),
            el("chip-bar", chips),
        ],
    )
}

fn cmd_runbook_checklist(
    items: &[Value],
    cmd_key: &'static str,
    copy_all_label: &'static str,
    toast_msg: &'static str,
    empty_msg: &'static str,
    app: AppState,
) -> AnyView {
    let entries: Vec<(String, String, String, String)> = items
        .iter()
        .filter_map(|it| {
            let cmd = s_field(it, &[cmd_key]).trim().to_string();
            if cmd.is_empty() {
                return None;
            }
            let name = s_field(it, &["app_name", "name", "app_id"]).to_string();
            let kind = s_field(it, &["kind"]).to_string();
            let dom = s_field(it, &["domain"]).to_string();
            Some((name, kind, dom, cmd))
        })
        .collect();

    if entries.is_empty() {
        return div_t("field-hint", empty_msg.to_string());
    }

    let joined = entries
        .iter()
        .map(|(_, _, _, cmd)| cmd.as_str())
        .collect::<Vec<_>>()
        .join("\n");

    let rows: Vec<AnyView> = entries
        .into_iter()
        .map(|(name, kind, dom, cmd)| {
            let copy_val = cmd.clone();
            let header_lbl = if kind.is_empty() {
                name
            } else {
                crate::api::sbuf!(name, " (", kind, ")")
            };
            el(
                "subbox stack",
                vec![
                    el(
                        "row nowrap ai-c g-8",
                        vec![
                            el(
                                "flex wrap",
                                vec![
                                    strong_cls("trunc sensitive-text", header_lbl),
                                    if dom.is_empty() {
                                        empty()
                                    } else {
                                        span_t("badge mono", dom)
                                    },
                                ],
                            ),
                            btn_s("btn xs", "Copy".to_string(), move || {
                                copy_to_clipboard(app, &copy_val, "Copied command");
                            }),
                        ],
                    ),
                    div_t("mono sensitive-text fs-12 brk-all fg-2", cmd),
                ],
            )
        })
        .collect();

    el(
        "stack",
        vec![
            el(
                "row",
                vec![
                    span_t(
                        "field-label",
                        crate::api::fmt_wrap("Legacy Service Commands (", &(rows.len()), ")"),
                    ),
                    btn("btn sm", copy_all_label, move || {
                        copy_to_clipboard(app, &joined, toast_msg);
                    }),
                ],
            ),
            el("stack", rows),
        ],
    )
}

fn secret_slot_row(
    label: String,
    vk: String,
    field: String,
    reason: String,
    secret_inputs: RwSignal<BTreeMap<String, String>>,
    revealed_keys: RwSignal<BTreeSet<String>>,
) -> AnyView {
    let id_for = crate::api::fmt_pre("tx-s-", &(vk));
    let id_in = id_for.clone();
    let placeholder = crate::api::fmt_wrap("Enter ", &(field), "...");
    let (v1, v2, v3, v4, v5, v6) = (
        vk.clone(),
        vk.clone(),
        vk.clone(),
        vk.clone(),
        vk.clone(),
        vk.clone(),
    );
    view! {
        <div class="subbox stack">
            <div class="row">
                <label class="field-label sensitive-text" for=id_for>{label}</label>
                <span class="badge mono sensitive-text">{vk}</span>
            </div>
            <div class="flex">
                <input
                    id=id_in
                    type=move || if revealed_keys.get().contains(&v1) { "text" } else { "password" }
                    autocomplete="off"
                    class="f-1 mw-0"
                    placeholder=placeholder
                    prop:value=move || secret_inputs.get().get(&v2).cloned().unwrap_or_default()
                    on:input=move |ev| {
                        let val = event_target_value(&ev);
                        let k = v3.clone();
                        secret_inputs.update(|m| { m.insert(k, val); });
                    }
                />
                <button
                    type="button"
                    class="btn sm"
                    aria-pressed=move || if revealed_keys.get().contains(&v5) { "true" } else { "false" }
                    on:click=move |_| {
                        let k = v4.clone();
                        revealed_keys.update(|s| { if !s.remove(&k) { s.insert(k); } });
                    }
                >{move || if revealed_keys.get().contains(&v6) { "Hide" } else { "Reveal" }}</button>
            </div>
            <div class="field-hint sensitive-text">{reason}</div>
        </div>
    }
    .into_any()
}

fn domain_checkbox(dk: String, selected_domains: RwSignal<BTreeSet<String>>) -> AnyView {
    let dl = match dk.as_str() {
        "tv" => "TV series",
        "cross_seed" => "Cross-seed",
        "live_tv" => "Live TV",
        "compat_shims" => "Compatibility APIs",
        "racer" => "IRC Racer",
        other => other,
    }
    .to_owned();
    let key = dk.clone();
    view! {
        <label class="subbox check-row">
            <input
                type="checkbox"
                prop:checked=move || selected_domains.get().contains(&key)
                on:change=move |ev| {
                    let on = event_target_checked(&ev);
                    selected_domains.update(|s| {
                        if on {
                            s.insert(dk.to_string());
                        } else {
                            s.remove(&dk);
                        }
                    });
                }
            />
            <span>{dl}</span>
        </label>
    }
    .into_any()
}

pub fn transition_workspace() -> AnyView {
    let app = expect_context::<AppState>();
    let ctx = TxCtx {
        revision: RwSignal::new(0),
        status_val: RwSignal::new(Value::Null),
        live_cfg: RwSignal::new(Value::Null),
        artifacts_val: RwSignal::new(Value::Null),
        shadow_out: RwSignal::new(Value::Null),
        cutover_out: RwSignal::new(Value::Null),
        rollback_out: RwSignal::new(Value::Null),
        active_step: RwSignal::new(1u8),
        step_picked: RwSignal::new(false),
        busy: RwSignal::new(false),
        selected_domains: RwSignal::new(BTreeSet::<String>::new()),
        stored_session: RwSignal::new(get_stored(STORE_SESSION_KEY).unwrap_or_default()),
        action_err: RwSignal::new(None),
        probe_localhost: RwSignal::new(true),
        use_default_paths: RwSignal::new(true),
        custom_docker: RwSignal::new(false),
        docker_target: RwSignal::new("/var/run/docker.sock".to_string()),
        search_roots: RwSignal::new(String::new()),
        compose_files: RwSignal::new(String::new()),
        remote_kind: RwSignal::new("sonarr".to_string()),
        remote_url: RwSignal::new(String::new()),
        remote_apps: RwSignal::new(Vec::<(String, String)>::new()),
    };

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        refresh_tx_state(ctx, None);
    });

    let header_card = el(
        "card",
        vec![
            el(
                "card-head",
                vec![
                    el(
                        "",
                        vec![
                            el(
                                "flex wrap",
                                vec![
                                    div_t("card-title", "Transition Studio".to_string()),
                                    dyn_v(move || {
                                        let st = ctx.status_val.get();
                                        let (tone, lbl) = phase_meta(s_field(&st, &["phase"]));
                                        let sid = s_field(&st, &["session_id"]).to_string();
                                        let shown = if !sid.is_empty() {
                                            sid
                                        } else {
                                            ctx.stored_session.get()
                                        };
                                        let vc = i_field(&st, &["vault_secrets_count"]);
                                        let meta = if shown.is_empty() {
                                            crate::api::fmt_suf(&(vc), " Vault")
                                        } else {
                                            crate::api::sbuf!("Session ", short_id(&shown), " · ", vc, " Vault")
                                        };
                                        let updated = short_iso_time(s_field(&st, &["updated_at"]));
                                        vec![
                                            status_badge(tone, lbl.to_string()),
                                            span_t("badge mono sensitive-text", meta),
                                            if updated.is_empty() {
                                                empty()
                                            } else {
                                                span_t(
                                                    "field-hint mono",
                                                    crate::api::fmt_pre("Updated ", &(updated)),
                                                )
                                            },
                                        ]
                                        .into_any()
                                    }),
                                ],
                            ),
                            div_t(
                                "card-sub",
                                "Guided, read-only-first migration from *arr, downloaders & Plex into Monarr with parity checks and 1-click rollback.".to_string(),
                            ),
                        ],
                    ),
                    btn_busy("btn sm", "Refresh", ctx.busy, move || {
                        ctx.action_err.set(None);
                        refresh_tx_state(ctx, None);
                    }),
                ],
            ),
            el_cls_dyn(
                move || {
                    if b_field(
                        &app.status.get(),
                        &[
                            "runtime_mutations_locked",
                            "mutations_locked",
                            "shadow_read_only",
                            "read_only",
                        ],
                    ) {
                        "banner warn"
                    } else {
                        "hidden"
                    }
                },
                vec![span_kids(
                    "",
                    vec![
                        strong_t("Runtime Mutations Locked".to_string()),
                        text(" — you can review status. Discovery, parity checks and live changes require write access."),
                    ],
                )],
            ),
            dyn_v(move || match ctx.action_err.get() {
                Some(err) => el(
                    "banner danger",
                    vec![
                        span_kids(
                            "sensitive-text",
                            vec![
                                strong_t("Action Failed: ".to_string()),
                                span_t("", err),
                            ],
                        ),
                        btn("btn xs", "Dismiss", move || ctx.action_err.set(None)),
                    ],
                ),
                None => empty(),
            }),
            tablist_div(
                "stepper-rail",
                "Transition Steps",
                dyn_v(move || {
                    let st = ctx.status_val.get();
                    let phase = s_field(&st, &["phase"]);
                    let cur = ctx.active_step.get();
                    let tabs: Vec<AnyView> = [
                        (
                            1u8,
                            "Step 1",
                            "Discover Stack",
                            "Scan running *arr apps (read-only)",
                            st.get("discovery").is_some_and(Value::is_object),
                        ),
                        (
                            2u8,
                            "Step 2",
                            "Shadow Sync",
                            "Verify hardlinks & mirror data",
                            matches!(
                                phase,
                                "shadow_synced" | "parity_verified" | "cutover_ready" | "cut_over"
                            ),
                        ),
                        (
                            3u8,
                            "Step 3",
                            "Secrets & Parity",
                            "Seal Vault keys & check parity",
                            matches!(phase, "cutover_ready" | "cut_over")
                                || st.get("parity").is_some_and(|p| p.get("overall_score").is_some()),
                        ),
                        (
                            4u8,
                            "Step 4",
                            "Cut Over",
                            "Switch live or roll back safely",
                            phase == "cut_over",
                        ),
                    ]
                    .into_iter()
                    .map(|(idx, num, title, subtitle, done)| {
                        step_tab_btn(ctx, idx, num, title, subtitle, cur == idx, done)
                    })
                    .collect();
                    tabs.into_any()
                }),
            ),
        ],
    );

    let step_body = dyn_v(move || match ctx.active_step.get() {
        1 => step_discover(ctx, app),
        2 => step_topology_shadow(ctx, app),
        3 => step_secrets_parity(ctx, app),
        _ => step_cutover_rollback(ctx, app),
    });

    el(
        "page-wrap",
        vec![header_card, orientation_banner(ctx, app), step_body],
    )
}

fn step_discover(ctx: TxCtx, app: AppState) -> AnyView {
    let run_discover = move || {
        if ctx.busy.get_untracked() {
            return;
        }
        ctx.action_err.set(None);
        ctx.busy.set(true);
        let mut req = json!({
            "probe_localhost": ctx.probe_localhost.get_untracked(),
            "use_default_paths": ctx.use_default_paths.get_untracked(),
            "search_roots": parse_path_list(&ctx.search_roots.get_untracked()),
            "compose_files": parse_path_list(&ctx.compose_files.get_untracked()),
            "remote_apps": ctx.remote_apps.get_untracked().into_iter().map(|(k, u)| json!({ "kind": k, "url": u })).collect::<Vec<_>>(),
        });
        if ctx.custom_docker.get_untracked() {
            let dt = ctx.docker_target.get_untracked();
            let t = dt.trim();
            if !t.is_empty() {
                let k = if t.starts_with("http://")
                    || t.starts_with("tcp://")
                    || t.starts_with("unix://")
                {
                    "docker_host"
                } else {
                    "docker_socket"
                };
                req[k] = json!(t);
            }
        }
        spawn_req_res(
            "POST",
            "/api/v1/transition/discover".to_string(),
            Some(req),
            Box::new(move |res| {
                let _ = ctx.busy.try_set(false);
                match res {
                    Ok(v) => {
                        let apps_cnt = v
                            .get("discovery")
                            .map(|d| arr_field(d, &["apps"]).len())
                            .unwrap_or(0);
                        app.toast(
                            "ok",
                            crate::api::sbuf!(
                                "Discovered ",
                                apps_cnt,
                                " app(s); sealed ",
                                v.get("discovery")
                                    .map(|d| i_field(d, &["secrets_sealed_count"]))
                                    .unwrap_or(0),
                                " secret(s)"
                            ),
                        );
                        let _ = ctx.step_picked.try_set(true);
                        let rev = ctx.revision.try_get_untracked();
                        spawn_req_res(
                            "GET",
                            "/api/v1/transition/status".to_string(),
                            None,
                            Box::new(move |full_res| {
                                if ctx.revision.try_get_untracked() != rev {
                                    return;
                                }
                                apply_status_snapshot(ctx, full_res.unwrap_or(v));
                            }),
                        );
                    }
                    Err(e) => {
                        let msg = crate::api::fmt_wrap("Discovery failed: ", &(e), ". Check Docker socket/host permissions or custom remote URLs and retry.");
                        let _ = ctx.action_err.try_set(Some(msg));
                        app.toast("danger", crate::api::fmt_pre("Discovery failed: ", &(e)));
                    }
                }
            }),
        );
    };

    let scan_card = el(
        "card",
        vec![
            el(
                "subbox tx-banner-card",
                vec![
                    el(
                        "stack f-280 mw-0 g-5",
                        vec![
                            el(
                                "flex wrap g-8",
                                vec![
                                    div_t("card-title", "Auto-Discover My Stack (Read-Only)".to_string()),
                                    status_badge("ok", "Read-Only · Zero Config".to_string()),
                                ],
                            ),
                            div_t(
                                "fs-sm fg-2 lh-145",
                                "Probes localhost *arr/downloader ports and scans default Docker & appdata paths without mutating anything".to_string(),
                            ),
                            dyn_v(move || {
                                let overrides = count_discover_overrides(ctx);
                                if overrides == 0 {
                                    span_t(
                                        "field-hint",
                                        "Using zero-config defaults (localhost ports + standard Docker/appdata roots).".to_string(),
                                    )
                                } else {
                                    span_t(
                                        "field-hint",
                                        crate::api::fmt_suf(&(overrides), " custom override(s) active in Advanced Scan Targets below."),
                                    )
                                }
                            }),
                        ],
                    ),
                    el(
                        "flex wrap shrink-0",
                        vec![btn_dyn(
                            || "btn primary",
                            move || ctx.busy.get(),
                            move || {
                                if ctx.busy.get() {
                                    "Scanning...".to_string()
                                } else {
                                    "Discover Stack".to_string()
                                }
                            },
                            run_discover,
                        )],
                    ),
                ],
            ),
            details_box(
                "subbox stack",
                "ptr fw-600 fs-sm fg-2",
                span_kids(
                    "flex wrap",
                    vec![
                        text("Advanced Scan Targets & Remote Hosts"),
                        dyn_v(move || {
                            let overrides = count_discover_overrides(ctx);
                            if overrides == 0 {
                                span_t("badge", "0 overrides".to_string())
                            } else {
                                span_t("badge accent", crate::api::fmt_suf(&(overrides), " override(s)"))
                            }
                        }),
                    ],
                ),
                vec![el(
                    "stack mt-8",
                    vec![
                        el(
                            "flex wrap",
                            vec![
                                checkbox_row("check-row", "Probe localhost ports", ctx.probe_localhost),
                                checkbox_row(
                                    "check-row",
                                    "Scan default appdata & Docker socket",
                                    ctx.use_default_paths,
                                ),
                                checkbox_row("check-row", "Custom Docker socket / host", ctx.custom_docker),
                            ],
                        ),
                        el(
                            "two-col sensitive-text",
                            vec![
                                field_input(
                                    "Custom Scan Roots",
                                    "/mnt/user/appdata, /opt/arr",
                                    ctx.search_roots,
                                ),
                                field_input(
                                    "Compose Files (optional)",
                                    "/srv/media/docker-compose.yml",
                                    ctx.compose_files,
                                ),
                            ],
                        ),
                        el_cls_dyn(
                            move || if ctx.custom_docker.get() { "sensitive-text" } else { "hidden" },
                            vec![field_input(
                                "Docker Socket / Host URL",
                                "/var/run/docker.sock or tcp://127.0.0.1:2375",
                                ctx.docker_target,
                            )],
                        ),
                        el(
                            "subbox stack",
                            vec![
                                div_t("field-label", "Remote *arr / Companion Hosts".to_string()),
                                el(
                                    "flex wrap",
                                    vec![
                                        dyn_v(move || {
                                            let options: Vec<(String, String)> = str_list(&ctx.status_val.get(), "app_kinds")
                                                .into_iter()
                                                .map(|kind| (kind.clone(), kind))
                                                .collect();
                                            select_ex(
                                                "tx-remote-kind",
                                                "",
                                                "Remote app kind",
                                                Box::new(move || ctx.remote_kind.get()),
                                                Box::new(move |v| ctx.remote_kind.set(v)),
                                                Box::new(move || options.clone()),
                                            )
                                        }),
                                        el(
                                            "f-190 sensitive-text",
                                            vec![input_sig(
                                                "url",
                                                "w-full",
                                                "Remote app URL (http://192.168.1.50:8989)",
                                                ctx.remote_url,
                                            )],
                                        ),
                                        btn("btn sm", "+ Add Remote", move || {
                                            let u = ctx.remote_url.get_untracked().trim().to_string();
                                            if u.is_empty() {
                                                return;
                                            }
                                            if let Err(msg) = crate::views::ops::parse_req_http_url(&u, "Remote app URL") {
                                                ctx.action_err.set(Some(msg.clone()));
                                                app.toast("warn", msg);
                                                return;
                                            }
                                            ctx.action_err.set(None);
                                            ctx.remote_apps.update(|l| {
                                                l.push((ctx.remote_kind.get_untracked(), u));
                                            });
                                            ctx.remote_url.set(String::new());
                                        }),
                                    ],
                                ),
                                dyn_v(move || {
                                    if ctx.remote_url.get().trim().is_empty() {
                                        empty()
                                    } else {
                                        span_t(
                                            "field-hint",
                                            "Click + Add Remote to include this URL in the scan.".to_string(),
                                        )
                                    }
                                }),
                                el(
                                    "chip-bar",
                                    vec![dyn_v(move || {
                                        let chips: Vec<AnyView> = ctx
                                            .remote_apps
                                            .get()
                                            .into_iter()
                                            .enumerate()
                                            .map(|(idx, (k, u))| {
                                                btn_s(
                                                    "chip sensitive-text",
                                                    crate::api::sbuf!(k, " · ", u, " ×"),
                                                    move || {
                                                        ctx.remote_apps.update(|l| {
                                                            if idx < l.len() {
                                                                l.remove(idx);
                                                            }
                                                        });
                                                    },
                                                )
                                            })
                                            .collect();
                                        chips.into_any()
                                    })],
                                ),
                            ],
                        ),
                    ],
                )],
            ),
        ],
    );

    let result_panel = dyn_v(move || {
        let st = ctx.status_val.get();
        let Some(disc) = st.get("discovery").filter(|v| v.is_object()) else {
            return empty_state(
                "Ready to inspect your *arr stack",
                "Click Discover Stack above to locate *arr apps, download clients, autobrr, cross-seed, Plex, and notifications.",
            );
        };
        let apps = arr_field(disc, &["apps"]).to_vec();
        let total_apps = apps.len();
        let reachable_apps = apps.iter().filter(|a| b_field(a, &["reachable"])).count();
        let eco = disc.get("ecosystem").cloned().unwrap_or(Value::Null);
        let sealed_cnt = i_field(disc, &["secrets_sealed_count"]);
        let unres = arr_field(disc, &["unresolved_secrets"]).len();
        let docker_ok = b_field(disc, &["docker_available"]);
        let docker_err = s_field(disc, &["docker_error"]).trim().to_string();
        let mut warns = str_list(disc, "warnings");
        if !docker_ok && !docker_err.is_empty() {
            warns.push(crate::api::fmt_pre("Docker detail: ", &(docker_err)));
        }
        let disc_time = short_iso_time(s_field(disc, &["discovered_at"]));

        let notifs = arr_field(&eco, &["notifications"])
            .iter()
            .map(|n| {
                crate::api::sbuf!(
                    s_field(n, &["name"]),
                    " (",
                    s_field(n, &["implementation"]),
                    ")"
                )
            })
            .collect::<Vec<_>>();
        let idx_names = arr_field(&eco, &["indexers"])
            .iter()
            .map(|ix| {
                let nm = s_field(ix, &["name"]);
                if b_field(ix, &["strict_whitelist"]) {
                    crate::api::fmt_suf(&(nm), " (Pinned qBit)")
                } else {
                    nm.to_string()
                }
            })
            .collect::<Vec<_>>();
        let client_names = arr_field(&eco, &["download_clients"])
            .iter()
            .map(|c| crate::api::sbuf!(s_field(c, &["name"]), " (", s_field(c, &["kind"]), ")"))
            .collect::<Vec<_>>();

        let stats = vec![
            ("Apps", total_apps.to_string(), "kv-val mono"),
            (
                "Docker",
                if docker_ok {
                    "Connected"
                } else {
                    "Not Detected"
                }
                .to_string(),
                "kv-val mono",
            ),
            (
                "Sealed / Missing",
                crate::api::sbuf!(sealed_cnt, " / ", unres),
                "kv-val mono",
            ),
            (
                "Catalog Est.",
                i_field(&eco, &["estimated_catalog_items"]).to_string(),
                "kv-val mono",
            ),
            (
                "Profiles / CFs",
                crate::api::sbuf!(
                    i_field(&eco, &["quality_profile_count"]),
                    " / ",
                    i_field(&eco, &["custom_format_count"])
                ),
                "kv-val mono",
            ),
            (
                "Indexers",
                arr_field(&eco, &["indexers"]).len().to_string(),
                "kv-val mono",
            ),
            (
                "Clients / Usenet / IRC",
                crate::api::sbuf!(
                    arr_field(&eco, &["download_clients"]).len(),
                    " / ",
                    arr_field(&eco, &["usenet_servers"]).len(),
                    " / ",
                    arr_field(&eco, &["irc_networks"]).len()
                ),
                "kv-val mono",
            ),
            (
                "Retention / Notifs",
                crate::api::sbuf!(
                    arr_field(&eco, &["retention_rules"]).len(),
                    " / ",
                    arr_field(&eco, &["notifications"]).len()
                ),
                "kv-val mono",
            ),
        ];

        let summary_strip = el(
            "flex wrap",
            vec![
                status_badge(
                    if reachable_apps == total_apps && total_apps > 0 {
                        "ok"
                    } else if total_apps == 0 {
                        "warn"
                    } else {
                        "info"
                    },
                    crate::api::sbuf!(reachable_apps, " / ", total_apps, " Apps Reachable"),
                ),
                status_badge(
                    if unres == 0 { "ok" } else { "warn" },
                    if unres == 0 {
                        crate::api::fmt_suf(&(sealed_cnt), " Secrets Sealed · 0 Missing")
                    } else {
                        crate::api::sbuf!(sealed_cnt, " Sealed · ", unres, " Need Secret")
                    },
                ),
                status_badge(
                    if docker_ok { "ok" } else { "info" },
                    if docker_ok {
                        "Docker Connected".to_string()
                    } else {
                        "Docker Socket Unavailable".to_string()
                    },
                ),
                if disc_time.is_empty() {
                    empty()
                } else {
                    span_t(
                        "field-hint mono",
                        crate::api::fmt_pre("Scanned ", &(disc_time)),
                    )
                },
            ],
        );

        let app_cards: Vec<AnyView> = apps
            .into_iter()
            .map(|a| {
                let reach = b_field(&a, &["reachable"]);
                let auth_obj = a.get("auth_status");
                let auth_status = auth_obj.map(|x| s_field(x, &["status"])).unwrap_or("");
                let albl = match auth_status {
                    "harvested_from_config" | "harvested_from_db" => "Sealed",
                    "no_auth_required" => "No Auth",
                    "needs_manual_secret" => "Needs Secret",
                    _ => "Unknown",
                };
                let missing_fields = auth_obj
                    .map(|x| str_list(x, "missing_fields"))
                    .unwrap_or_default();
                let sub = {
                    let u = s_field(&a, &["url"]);
                    let p = i_field(&a, &["port"]);
                    if !u.is_empty() {
                        u.to_string()
                    } else if p > 0 {
                        crate::api::fmt_pre("Port ", &(p))
                    } else {
                        s_field(&a, &["config_dir"]).to_string()
                    }
                };
                let fam = s_field(&a, &["family"]).replace('_', " ");
                let auth_tone = if albl == "Sealed" {
                    "ok"
                } else if albl == "Needs Secret" {
                    "warn"
                } else {
                    "info"
                };
                let full_name =
                    crate::api::sbuf!(s_field(&a, &["name"]), " (", s_field(&a, &["kind"]), ")");
                let full_title = full_name.clone();
                let roots_cnt = arr_field(&a, &["root_folders"]).len();
                el(
                    "subbox stack",
                    vec![
                        el(
                            "row nowrap ai-start g-8",
                            vec![
                                crate::views::ops::div_safe_title(
                                    app,
                                    "trunc sensitive-text fw-600 f-1 mw-0",
                                    full_title,
                                    full_name,
                                ),
                                el(
                                    "shrink-0",
                                    vec![status_badge(
                                        if reach { "ok" } else { "warn" },
                                        if reach { "Reachable" } else { "Offline" }.to_string(),
                                    )],
                                ),
                            ],
                        ),
                        div_t(
                            "field-hint mono trunc sensitive-text",
                            crate::api::sbuf!(fam, " · ", sub),
                        ),
                        el(
                            "flex wrap",
                            vec![
                                status_badge(auth_tone, albl.to_string()),
                                span_t(
                                    "badge mono",
                                    crate::api::fmt_suf(
                                        &(arr_field(&a, &["vault_slots"]).len()),
                                        " slot(s)",
                                    ),
                                ),
                                if roots_cnt > 0 {
                                    span_t(
                                        "badge mono",
                                        crate::api::fmt_suf(&(roots_cnt), " root(s)"),
                                    )
                                } else {
                                    empty()
                                },
                            ],
                        ),
                        if missing_fields.is_empty() {
                            empty()
                        } else {
                            div_t(
                                "field-hint sensitive-text",
                                crate::api::fmt_pre(
                                    "Needs entry in Step 3: ",
                                    &(missing_fields.join(", ")),
                                ),
                            )
                        },
                    ],
                )
            })
            .collect();

        el(
            "card",
            vec![
                card_head(
                    "Discovered Stack & Ecosystem",
                    "Read-only inventory of running services, credentials, and harvested configuration",
                    vec![btn("btn sm primary", "Continue to Shadow Sync →", move || {
                        ctx.step_picked.set(true);
                        ctx.active_step.set(2);
                    })],
                ),
                summary_strip,
                bullet_banner("banner warn", "Discovery Warnings", warns),
                kv_grid(stats),
                el("auto-grid", app_cards),
                pill_strip("Harvested Download Clients", client_names, "badge sensitive-text"),
                pill_strip("Harvested Indexers", idx_names, "badge sensitive-text"),
                pill_strip("Harvested Notifications", notifs, "badge sensitive-text"),
                fallback_structured(disc.clone(), "No discovery details available."),
            ],
        )
    });

    el("stack", vec![scan_card, result_panel])
}

fn sync_status_row(label: &'static str, v: &Value) -> AnyView {
    if v.is_null() {
        return checklist_row(
            "info",
            "Skipped".to_string(),
            label.to_string(),
            "Not enabled or no targets discovered for this subsystem.".to_string(),
        );
    }
    if v.get("available").and_then(Value::as_bool) == Some(false) {
        return checklist_row(
            "info",
            "Not Compiled".to_string(),
            label.to_string(),
            "Module is not compiled in this build.".to_string(),
        );
    }
    let err = s_field(v, &["error"]).trim();
    if !err.is_empty() {
        return checklist_row(
            "warn",
            "Attention".to_string(),
            label.to_string(),
            err.to_string(),
        );
    }
    let sub_errs = v
        .get("errors")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(k, e)| crate::api::sbuf!(k, ": ", e.as_str().unwrap_or("failed")))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let detail = if v.get("total_indexers").is_some() {
        crate::api::sbuf!(
            i_field(v, &["synced_count"]),
            " synced / ",
            i_field(v, &["total_indexers"]),
            " total indexer(s)"
        )
    } else if v.get("total_catalog_items").is_some() {
        crate::api::sbuf!(
            i_field(v, &["total_catalog_items"]),
            " catalog item(s) · ",
            i_field(v, &["ported_profiles"]),
            " profile(s) · ",
            i_field(v, &["ported_custom_formats"]),
            " CF(s) · ",
            i_field(v, &["ported_download_clients"]),
            " client(s)"
        )
    } else if v.get("items_synced").is_some() {
        crate::api::sbuf!(
            i_field(v, &["items_synced"]),
            " item(s) across ",
            i_field(v, &["sections_synced"]),
            " section(s) (",
            i_field(v, &["unmatched_in_plex"]),
            " unmatched)"
        )
    } else if let Some(msg) = v.get("message").and_then(Value::as_str) {
        msg.to_string()
    } else {
        "Read-only shadow sync succeeded.".to_string()
    };

    if !sub_errs.is_empty() {
        return checklist_row(
            "warn",
            "Partial".to_string(),
            label.to_string(),
            crate::api::sbuf!(detail, " · Warnings: ", sub_errs.join("; ")),
        );
    }
    checklist_row("ok", "Synced".to_string(), label.to_string(), detail)
}

fn render_shadow_summary(out: Value) -> AnyView {
    if out.is_null() {
        return empty();
    }
    let dry_run = b_field(&out, &["dry_run"]);
    let snap_id = s_field(&out, &["snapshot_id"]);
    let (banner_cls, banner_tone, banner_lbl, headline) = if dry_run {
        (
            "banner info",
            "info",
            "Dry-Run Preview",
            "Shadow Sync Dry-Run Preview — no live config or database tables modified".to_string(),
        )
    } else {
        (
            "banner ok",
            "ok",
            "Shadow Synced",
            "Shadow Sync Applied (Read-Only / Dry-Run Safety Locks Active)".to_string(),
        )
    };

    let banner = el(
        banner_cls,
        vec![
            el(
                "flex wrap",
                vec![
                    status_badge(banner_tone, banner_lbl.to_string()),
                    strong_t(headline),
                ],
            ),
            if snap_id.is_empty() {
                empty()
            } else {
                span_t(
                    "badge mono sensitive-text",
                    crate::api::fmt_pre("Snapshot ", &(short_id(snap_id))),
                )
            },
        ],
    );

    if dry_run {
        let rec_mods = str_list(&out, "recommended_modules");
        let notes = str_list(&out, "summary_notes");
        let patch_sections = out
            .get("shadow_config_patch")
            .and_then(Value::as_object)
            .map(|m| m.len())
            .unwrap_or(0);
        let stats = vec![
            ("Mode", "Dry-Run Preview".to_string(), "kv-val"),
            (
                "Recommended Modules",
                rec_mods.len().to_string(),
                "kv-val mono",
            ),
            (
                "Native Indexers Planned",
                i_field(&out, &["native_indexers_planned"]).to_string(),
                "kv-val mono",
            ),
            (
                "Config Sections Staged",
                patch_sections.to_string(),
                "kv-val mono",
            ),
        ];
        let note_rows: Vec<AnyView> = notes
            .into_iter()
            .map(|n| checklist_row("info", "Planned".to_string(), n, String::new()))
            .collect();
        return el(
            "stack",
            vec![
                banner,
                kv_grid(stats),
                pill_strip("Recommended Modules", rec_mods, "badge accent"),
                if note_rows.is_empty() {
                    empty()
                } else {
                    el("stack", note_rows)
                },
                fallback_structured(out, "Run Dry-Run Preview or Shadow Sync above."),
            ],
        );
    }

    let upserted = i_field(&out, &["native_indexers_upserted"]);
    let loaded = i_field(&out, &["native_indexers_loaded"]);
    let ret = i_field(&out, &["retention_rules_imported"]);
    let parity_score = out
        .get("parity")
        .and_then(|p| p.get("overall_score"))
        .and_then(Value::as_i64);
    let stats = vec![
        ("Phase", "Shadow Synced".to_string(), "kv-val"),
        (
            "Native Indexers",
            crate::api::sbuf!(upserted, " upserted / ", loaded, " loaded"),
            "kv-val mono",
        ),
        (
            "Retention Rules",
            crate::api::fmt_suf(&(ret), " imported (dry-run)"),
            "kv-val mono",
        ),
        (
            "Parity Score",
            parity_score
                .map(|s| crate::api::fmt_suf(&(s), "%"))
                .unwrap_or_else(|| "Pending".to_string()),
            "kv-val mono",
        ),
    ];

    let wrote_file = s_field(&out, &["wrote_config_file"]).to_string();
    let export_row = if wrote_file.is_empty() {
        empty()
    } else {
        checklist_row(
            "ok",
            "Exported".to_string(),
            "Generated secret-free monarr.toml".to_string(),
            wrote_file,
        )
    };
    let idx_sync = out.get("indexers_sync").cloned().unwrap_or(Value::Null);
    let lib_sync = out.get("library_sync").cloned().unwrap_or(Value::Null);
    let plx_sync = out.get("plex_sync").cloned().unwrap_or(Value::Null);

    el(
        "stack",
        vec![
            banner,
            kv_grid(stats),
            el(
                "stack",
                vec![
                    sync_status_row("Indexers Sync", &idx_sync),
                    sync_status_row("Library Metadata & Catalog Sync", &lib_sync),
                    sync_status_row("Plex Library Sync", &plx_sync),
                    export_row,
                ],
            ),
            fallback_structured(out, "Run Dry-Run Preview or Shadow Sync above."),
        ],
    )
}

fn step_topology_shadow(ctx: TxCtx, app: AppState) -> AnyView {
    let art_tab = RwSignal::new("monarr_toml".to_string());

    let run_shadow = move |dry_run: bool| {
        if ctx.busy.get_untracked() {
            return;
        }
        ctx.action_err.set(None);
        ctx.busy.set(true);
        // Never send arbitrary write_config_path from browser UI.
        spawn_req_res(
            "POST",
            "/api/v1/transition/shadow".to_string(),
            Some(json!({ "dry_run": dry_run })),
            Box::new(move |res| {
                let _ = ctx.busy.try_set(false);
                match res {
                    Ok(v) => {
                        let _ = ctx.shadow_out.try_set(v.clone());
                        if dry_run {
                            app.toast("info", "Shadow Sync dry-run preview generated");
                        } else {
                            app.toast(
                                "ok",
                                crate::api::sbuf!(
                                    "Shadow Sync complete (",
                                    i_field(&v, &["native_indexers_upserted"]),
                                    " indexers, ",
                                    i_field(&v, &["retention_rules_imported"]),
                                    " retention rules)"
                                ),
                            );
                            refresh_tx_state(ctx, Some(app));
                        }
                    }
                    Err(e) => {
                        let msg = crate::api::fmt_wrap("Shadow Sync failed: ", &(e), ". Ensure Step 1 discovery completed and runtime mutations are unlocked.");
                        let _ = ctx.action_err.try_set(Some(msg));
                        app.toast("danger", crate::api::fmt_pre("Shadow Sync failed: ", &(e)));
                    }
                }
            }),
        );
    };

    let topo_card = dyn_v(move || {
        let st = ctx.status_val.get();
        let Some(topo) = st.get("topology").filter(|v| v.is_object()) else {
            return empty_state(
                "No topology or plan yet",
                "Run Step 1 (Discover Stack) first.",
            );
        };
        let rm_maps = st
            .pointer("/discovery/ecosystem/remote_path_mappings")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let hardlinks = arr_field(topo, &["hardlink_checks"]).to_vec();
        let path_issues = arr_field(topo, &["path_issues"]).to_vec();
        let whitelists = arr_field(topo, &["whitelist_checks"]).to_vec();
        let vol_flags = str_list(topo, "docker_volume_flags").join("\n");
        let vol_cls = if vol_flags.is_empty() {
            "hidden"
        } else {
            "btn sm"
        };

        let hl_total = hardlinks.len();
        let hl_ok = hardlinks
            .iter()
            .filter(|h| s_field(h, &["status"]) == "verified_same_fs")
            .count();
        let hl_bad = hardlinks
            .iter()
            .filter(|h| {
                let s = s_field(h, &["status"]);
                s != "verified_same_fs" && s != "cross_filesystem_copy"
            })
            .count();
        let (hl_tone, hl_summary) = if hl_total == 0 {
            ("info", "No Hardlink Pairs Checked".to_string())
        } else if hl_bad > 0 {
            (
                "danger",
                crate::api::sbuf!(
                    hl_ok,
                    " / ",
                    hl_total,
                    " Hardlinks Verified · ",
                    hl_bad,
                    " Unreachable"
                ),
            )
        } else if hl_ok < hl_total {
            (
                "warn",
                crate::api::sbuf!(
                    hl_ok,
                    " / ",
                    hl_total,
                    " Same-FS Hardlinks (",
                    hl_total - hl_ok,
                    " Cross-FS)"
                ),
            )
        } else {
            (
                "ok",
                crate::api::sbuf!(hl_ok, " / ", hl_total, " Same-FS Hardlinks Verified"),
            )
        };

        let summary_badges = el(
            "flex wrap",
            vec![
                status_badge(hl_tone, hl_summary),
                status_badge(
                    if path_issues.is_empty() { "ok" } else { "warn" },
                    crate::api::fmt_suf(&(path_issues.len()), " Path Issue(s)"),
                ),
                span_t(
                    "badge mono",
                    crate::api::fmt_suf(&(rm_maps.len()), " Remote Path Mapping(s)"),
                ),
                if whitelists.is_empty() {
                    empty()
                } else {
                    status_badge(
                        "info",
                        crate::api::fmt_suf(&(whitelists.len()), " Strict Tracker Pin(s)"),
                    )
                },
            ],
        );

        let roots: Vec<(&'static str, String, &'static str)> = [
            ("TV Roots", str_list(topo, "resolved_tv_roots").join(", ")),
            (
                "Movie Roots",
                str_list(topo, "resolved_movie_roots").join(", "),
            ),
            (
                "Music Roots",
                str_list(topo, "resolved_music_roots").join(", "),
            ),
            (
                "Book Roots",
                str_list(topo, "resolved_book_roots").join(", "),
            ),
            (
                "Comic Roots",
                str_list(topo, "resolved_comic_roots").join(", "),
            ),
            (
                "Adult Roots",
                str_list(topo, "resolved_adult_roots").join(", "),
            ),
            (
                "Download Roots",
                str_list(topo, "resolved_download_roots").join(", "),
            ),
        ]
        .into_iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| (k, v, "kv-val mono sensitive-text"))
        .collect();

        let rm_rows: Vec<AnyView> = rm_maps
            .into_iter()
            .map(|rm| {
                checklist_row(
                    "info",
                    "Remote Mapping".to_string(),
                    crate::api::sbuf!(
                        s_field(&rm, &["source_app_id"]),
                        " (",
                        s_field(&rm, &["host"]),
                        ") : ",
                        s_field(&rm, &["remote_path"]),
                        " → ",
                        s_field(&rm, &["local_path"])
                    ),
                    String::new(),
                )
            })
            .collect();

        let issue_rows: Vec<AnyView> = path_issues
            .into_iter()
            .map(|pi| {
                let exists = b_field(&pi, &["exists_on_host"]);
                let app_id = s_field(&pi, &["app_id"]);
                let issue = s_field(&pi, &["issue"]);
                let fix = s_field(&pi, &["fix_hint"]);
                checklist_row(
                    "warn",
                    if exists {
                        "Path Warning".to_string()
                    } else {
                        "Missing on Host".to_string()
                    },
                    crate::api::sbuf!("[", app_id, "] ", issue),
                    fix.to_string(),
                )
            })
            .collect();

        let hl_rows: Vec<AnyView> = hardlinks
            .into_iter()
            .map(|hl| {
                let (tone, blbl) = match s_field(&hl, &["status"]) {
                    "verified_same_fs" => ("ok", "Same-FS Hardlink"),
                    "cross_filesystem_copy" => ("warn", "Cross-FS Copy"),
                    _ => ("danger", "Unreachable"),
                };
                checklist_row(
                    tone,
                    blbl.to_string(),
                    crate::api::sbuf!(
                        "[",
                        s_field(&hl, &["domain"]),
                        "] ",
                        s_field(&hl, &["download_path"]),
                        " → ",
                        s_field(&hl, &["library_path"])
                    ),
                    s_field(&hl, &["fix_hint"]).to_string(),
                )
            })
            .collect();

        let wl_rows: Vec<AnyView> = whitelists
            .into_iter()
            .map(|w| {
                checklist_row(
                    "info",
                    crate::api::fmt_pre("Pinned: ", &(s_field(&w, &["forced_backend"]))),
                    crate::api::sbuf!(
                        s_field(&w, &["indexer_name"]),
                        " (",
                        s_field(&w, &["domain"]),
                        ")"
                    ),
                    s_field(&w, &["reason"]).to_string(),
                )
            })
            .collect();

        let no_details = roots.is_empty()
            && rm_rows.is_empty()
            && issue_rows.is_empty()
            && hl_rows.is_empty()
            && wl_rows.is_empty();

        el(
            "card",
            vec![
                card_head(
                    "2A. Media Roots, RemotePathMappings & Hardlink Proof",
                    "Verify atomic same-FS hardlinks and strict-whitelist tracker pinning",
                    vec![btn(vol_cls, "Copy Volume Flags", move || {
                        copy_to_clipboard(app, &vol_flags, "Copied volume flags");
                    })],
                ),
                summary_badges,
                if roots.is_empty() {
                    empty()
                } else {
                    kv_grid(roots)
                },
                if rm_rows.is_empty() {
                    empty()
                } else {
                    el("stack", rm_rows)
                },
                if issue_rows.is_empty() {
                    empty()
                } else {
                    el("stack", issue_rows)
                },
                if hl_rows.is_empty() {
                    empty()
                } else {
                    el("stack", hl_rows)
                },
                if wl_rows.is_empty() {
                    empty()
                } else {
                    el("stack", wl_rows)
                },
                if no_details {
                    div_t(
                        "field-hint",
                        "No local volume roots or hardlink pairs reported yet — remote-only stacks can proceed directly to Shadow Sync.".to_string(),
                    )
                } else {
                    empty()
                },
                fallback_structured(topo.clone(), "No topology payload."),
            ],
        )
    });

    let mod_toggle_busy = RwSignal::new(Option::<String>::None);
    let shadow_card = el(
        "card",
        vec![
            card_head(
                "2B. Module Selection & Read-Only Shadow Sync",
                "Sync catalogs, profiles, native indexers & retention safely with dry_run / read_only locks",
                vec![
                    btn_busy("btn sm", "Dry-Run Preview", ctx.busy, move || run_shadow(true)),
                    btn_busy(
                        "btn sm primary",
                        "Run Shadow Sync (Read-Only)",
                        ctx.busy,
                        move || {
                            app.danger_confirm.set(Some(crate::state::DangerConfirmReq {
                                title: "Run live Shadow Sync?".to_string(),
                                subtitle: "POST /api/v1/transition/shadow (dry_run: false)".to_string(),
                                blast_summary: "Writes imported catalogs, profiles, native indexers, retention rules, and a rollback snapshot into Monarr DB/config.".to_string(),
                                confirm_label: "Run Shadow Sync".to_string(),
                                ack_label: Some("I have reviewed the dry-run shadow preview.".to_string()),
                                endpoint: "/api/v1/transition/shadow".to_string(),
                                method: "POST".to_string(),
                                payload: json!({ "dry_run": false }),
                                on_done_msg: "Shadow Sync complete".to_string(),
                            }));
                        },
                    ),
                ],
            ),
            div_t(
                "field-hint",
                "★ indicates modules recommended for your discovered stack. Click any module chip to toggle it.".to_string(),
            ),
            el(
                "flex wrap",
                vec![dyn_v(move || {
                    let st = ctx.status_val.get();
                    let cfg = ctx.live_cfg.get();
                    let locked = cfg
                        .pointer("/general/lock_runtime_mutations")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                        || app.status.get().get("runtime_mutations_locked").and_then(Value::as_bool)
                            == Some(true);
                    let rec = st
                        .get("plan")
                        .map(|p| str_list(p, "recommended_modules"))
                        .unwrap_or_default();
                    let live_mods = app.modules.get();
                    let mut shown: BTreeSet<String> = rec.iter().cloned().collect();
                    if shown.is_empty() {
                        for m in &live_mods {
                            shown.insert(s_field(m, &["id", "name"]).to_string());
                        }
                    }
                    let chips: Vec<AnyView> = shown
                        .into_iter()
                        .map(|id| {
                            let is_web = id.eq_ignore_ascii_case("web");
                            let on = live_mods
                                .iter()
                                .find(|m| s_field(m, &["id", "name"]) == id)
                                .is_some_and(|m| b_field(m, &["running", "enabled"]));
                            let deps: Vec<String> = live_mods
                                .iter()
                                .filter(|row| {
                                    b_field(row, &["running", "enabled"])
                                        && arr_field(row, &["dependencies"])
                                            .iter()
                                            .filter_map(Value::as_str)
                                            .any(|d| d.eq_ignore_ascii_case(&id))
                                })
                                .map(|row| s_field(row, &["id", "name"]).to_string())
                                .collect();
                            let lbl = if rec.contains(&id) {
                                crate::api::fmt_suf(&(id), " ★")
                            } else {
                                id.clone()
                            };
                            let id_click = id.clone();
                            let id_busy = id.clone();
                            let dis = is_web
                                || locked
                                || ctx.busy.get()
                                || mod_toggle_busy.get().is_some();
                            let tip = if is_web {
                                "Cannot disable the web UI module".to_string()
                            } else if locked {
                                "Runtime mutations are locked".to_string()
                            } else {
                                String::new()
                            };
                            btn_aria_boxed(
                                if on { "chip active" } else { "chip" },
                                lbl,
                                format!("{} module {id}", if on { "Disable" } else { "Enable" }),
                                tip,
                                dis,
                                Box::new(move || {
                                    if is_web || locked || ctx.busy.get_untracked() || mod_toggle_busy.get_untracked().is_some() {
                                        return;
                                    }
                                    let m = id_click.clone();
                                    if on {
                                        let blast = if deps.is_empty() {
                                            "No running dependent modules reported; disabling stops this module immediately.".to_string()
                                        } else {
                                            format!("Dependent modules that may be interrupted: {}.", deps.join(", "))
                                        };
                                        app.danger_confirm.set(Some(crate::state::DangerConfirmReq {
                                            title: format!("Disable module {m}?"),
                                            subtitle: format!("Runtime module: {m}"),
                                            blast_summary: blast,
                                            confirm_label: "Disable Module".to_string(),
                                            ack_label: Some("I understand disabling stops this live module.".to_string()),
                                            endpoint: crate::api::fmt_wrap("/api/v1/modules/", &(url_encode(&m)), "/toggle"),
                                            method: "POST".to_string(),
                                            payload: json!({ "enabled": false }),
                                            on_done_msg: format!("Module {m} disabled"),
                                        }));
                                        return;
                                    }
                                    mod_toggle_busy.set(Some(id_busy.clone()));
                                    spawn_req_res(
                                        "POST",
                                        crate::api::fmt_wrap("/api/v1/modules/", &(url_encode(&m)), "/toggle"),
                                        Some(json!({ "enabled": true })),
                                        Box::new(move |res| {
                                            let _ = mod_toggle_busy.try_set(None);
                                            match res {
                                                Ok(_) => {
                                                    hydrate_shell(app);
                                                    app.toast("ok", crate::api::fmt_wrap("Module ", &(m), " updated"));
                                                }
                                                Err(e) => {
                                                    app.toast("danger", format!("Toggle module failed: {e}"));
                                                }
                                            }
                                        }),
                                    );
                                }),
                            )
                        })
                        .collect();
                    chips.into_any()
                })],
            ),
            dyn_v(move || {
                let out = ctx.shadow_out.get();
                if !out.is_null() {
                    return render_shadow_summary(out);
                }
                let st = ctx.status_val.get();
                let phase = s_field(&st, &["phase"]);
                if let Some(plan) = st.get("plan").filter(|p| p.is_object()) {
                    let rec = str_list(plan, "recommended_modules");
                    let idx_cnt = arr_field(plan, &["native_indexers"]).len();
                    let notes = str_list(plan, "summary_notes");
                    let already_synced = matches!(
                        phase,
                        "shadow_synced" | "parity_verified" | "cutover_ready" | "cut_over"
                    );
                    let stats = vec![
                        (
                            "Shadow Status",
                            if already_synced {
                                "Completed (Persisted)".to_string()
                            } else {
                                "Planned (Not Run)".to_string()
                            },
                            "kv-val",
                        ),
                        ("Recommended Modules", rec.len().to_string(), "kv-val mono"),
                        ("Native Indexers Planned", idx_cnt.to_string(), "kv-val mono"),
                        ("Summary Notes", notes.len().to_string(), "kv-val mono"),
                    ];
                    let note_rows: Vec<AnyView> = notes
                        .into_iter()
                        .map(|n| checklist_row("info", "Plan".to_string(), n, String::new()))
                        .collect();
                    return el(
                        "stack",
                        vec![
                            el(
                                if already_synced { "banner ok" } else { "banner info" },
                                vec![span_t(
                                    "",
                                    if already_synced {
                                        "Shadow Sync has already run for this session. Run Dry-Run Preview or Run Shadow Sync again to view a fresh run report.".to_string()
                                    } else {
                                        "Transition plan generated from Step 1 discovery. Run Dry-Run Preview or Run Shadow Sync (Read-Only) above.".to_string()
                                    },
                                )],
                            ),
                            kv_grid(stats),
                            if note_rows.is_empty() {
                                empty()
                            } else {
                                el("stack", note_rows)
                            },
                        ],
                    );
                }
                empty_state(
                    "Shadow Sync not run yet",
                    "Run Dry-Run Preview or Run Shadow Sync (Read-Only) above.",
                )
            }),
        ],
    );

    let artifacts_card = el(
        "card",
        vec![
            card_head(
                "2C. Secret-Free Config, Compose & Proxy Artifacts",
                "Copy or download monarr.toml and docker-compose.monarr.yml",
                vec![
                    btn_dyn(
                        || "btn sm",
                        move || {
                            s_field(&ctx.status_val.get(), &["session_id"]).is_empty()
                                || ctx.busy.get()
                        },
                        || "Refresh Artifacts".to_string(),
                        move || {
                            if s_field(&ctx.status_val.get_untracked(), &["session_id"]).is_empty()
                                || ctx.busy.get_untracked()
                            {
                                return;
                            }
                            ctx.action_err.set(None);
                            ctx.busy.set(true);
                            spawn_req_res(
                                "GET",
                                "/api/v1/transition/artifacts".to_string(),
                                None,
                                Box::new(move |res| {
                                    let _ = ctx.busy.try_set(false);
                                    match res {
                                        Ok(v) => {
                                            let _ = ctx.artifacts_val.try_set(v);
                                            app.toast("ok", "Artifacts refreshed");
                                        }
                                        Err(e) => {
                                            let _ =
                                                ctx.action_err.try_set(Some(crate::api::fmt_pre(
                                                    "Failed refreshing artifacts: ",
                                                    &(e),
                                                )));
                                            app.toast("danger", e.to_string());
                                        }
                                    }
                                }),
                            );
                        },
                    ),
                    btn(
                        "btn sm primary",
                        "Continue to Secrets & Parity →",
                        move || {
                            ctx.step_picked.set(true);
                            ctx.active_step.set(3);
                        },
                    ),
                ],
            ),
            segmented(
                vec![
                    ("monarr_toml", "monarr.toml"),
                    ("docker_compose_yml", "docker-compose.monarr.yml"),
                    ("caddy_snippet", "Caddy"),
                    ("nginx_snippet", "Nginx"),
                    ("traefik_snippet", "Traefik"),
                    ("runbooks", "Instance evidence"),
                ],
                art_tab,
            ),
            dyn_v(move || {
                let tab = art_tab.get();
                let st = ctx.status_val.get();
                let art = if ctx.artifacts_val.get().is_object() {
                    ctx.artifacts_val.get()
                } else {
                    st.pointer("/plan/artifacts")
                        .cloned()
                        .unwrap_or(Value::Null)
                };
                if tab == "runbooks" {
                    return fallback_structured(
                        st.get("capabilities").cloned().unwrap_or(Value::Null),
                        "No instance evidence.",
                    );
                }
                let content = s_field(&art, &[tab.as_str()]).to_string();
                let (fname, mime) = match tab.as_str() {
                    "docker_compose_yml" => ("docker-compose.monarr.yml", "text/yaml"),
                    "caddy_snippet" => ("Caddyfile.monarr", "text/plain"),
                    "nginx_snippet" => ("monarr.nginx.conf", "text/plain"),
                    "traefik_snippet" => ("traefik-monarr.yml", "text/yaml"),
                    _ => ("monarr.toml", "text/plain"),
                };
                let (c1, c2, is_empty) = (content.clone(), content.clone(), content.is_empty());
                el(
                    "stack",
                    vec![
                        el(
                            "flex wrap",
                            vec![
                                btn_dis("btn sm", "Copy".to_string(), is_empty, move || {
                                    copy_to_clipboard(
                                        app,
                                        &c1,
                                        crate::api::fmt_pre("Copied ", &(fname)),
                                    );
                                }),
                                btn_dis(
                                    "btn sm",
                                    crate::api::fmt_pre("Download ", &(fname)),
                                    is_empty,
                                    move || {
                                        download_text_file(fname, mime, &c2);
                                        app.toast(
                                            "ok",
                                            crate::api::fmt_pre("Downloaded ", &(fname)),
                                        );
                                    },
                                ),
                            ],
                        ),
                        el(
                            "sensitive-text",
                            vec![pre_code(if is_empty {
                                "Run Step 1 (Discover) to generate artifacts.".to_string()
                            } else {
                                content
                            })],
                        ),
                    ],
                )
            }),
        ],
    );

    el("stack", vec![topo_card, shadow_card, artifacts_card])
}

fn step_secrets_parity(ctx: TxCtx, app: AppState) -> AnyView {
    let secret_inputs = RwSignal::new(BTreeMap::<String, String>::new());
    let revealed_keys = RwSignal::new(BTreeSet::<String>::new());
    let custom_key = RwSignal::new(String::new());
    let custom_val = RwSignal::new(String::new());
    let seal_summary = RwSignal::new(Value::Null);

    let submit_secrets = move || {
        if ctx.busy.get_untracked() {
            return;
        }
        ctx.action_err.set(None);
        let st = ctx.status_val.get_untracked();
        let prompts = st
            .get("parity")
            .map(|p| arr_field(p, &["unresolved_secrets"]))
            .filter(|a| !a.is_empty())
            .or_else(|| {
                st.get("discovery")
                    .map(|d| arr_field(d, &["unresolved_secrets"]))
            })
            .unwrap_or(&[]);
        let mut items = Vec::<Value>::new();
        let entered = secret_inputs.get_untracked();
        for p in prompts {
            let key = s_field(p, &["vault_key"]);
            if let Some(val) = entered.get(key) {
                let t = val.trim();
                if !t.is_empty() {
                    items.push(json!({
                        "key": key,
                        "value": t,
                        "label": crate::api::sbuf!(s_field(p, &["app_name"]), " ", s_field(p, &["field"]))
                    }));
                }
            }
        }
        let (ck, cv) = (custom_key.get_untracked(), custom_val.get_untracked());
        if !ck.trim().is_empty() && !cv.trim().is_empty() {
            items.push(json!({ "key": ck.trim(), "value": cv.trim(), "label": ck.trim() }));
        }
        // Clear plaintext inputs & local reveal toggles synchronously before network I/O.
        secret_inputs.set(BTreeMap::new());
        revealed_keys.set(BTreeSet::new());
        custom_val.set(String::new());
        if items.is_empty() {
            app.toast("warn", "Enter at least one secret value");
            return;
        }
        custom_key.set(String::new());
        ctx.busy.set(true);
        spawn_req_res(
            "POST",
            "/api/v1/transition/secrets".to_string(),
            Some(json!({ "secrets": items })),
            Box::new(move |res| match res {
                Ok(v) => {
                    let _ = seal_summary.try_set(v.clone());
                    app.toast(
                        "ok",
                        crate::api::fmt_wrap(
                            "Sealed ",
                            &(i_field(&v, &["sealed_count"])),
                            " secret(s) in Vault",
                        ),
                    );
                    spawn_req_res(
                        "POST",
                        "/api/v1/transition/parity".to_string(),
                        Some(json!({})),
                        Box::new(move |parity_res| {
                            let _ = ctx.busy.try_set(false);
                            if let Err(e) = parity_res {
                                let msg = format!("Secrets sealed, but parity refresh failed: {e}");
                                let _ = ctx.action_err.try_set(Some(msg.clone()));
                                app.toast("warn", msg);
                            }
                            refresh_tx_state(ctx, None);
                        }),
                    );
                }
                Err(e) => {
                    let _ = ctx.busy.try_set(false);
                    let _ = ctx.action_err.try_set(Some(crate::api::fmt_wrap(
                        "Secret intake failed: ",
                        &(e),
                        ". Verify allowed Vault key prefix and unlocked runtime mutations.",
                    )));
                    app.toast(
                        "danger",
                        crate::api::fmt_pre("Secret intake failed: ", &(e)),
                    );
                }
            }),
        );
    };

    let custom_secret_input = view! {
        <input
            type=move || if revealed_keys.get().contains("__custom") { "text" } else { "password" }
            autocomplete="off"
            class="f-170"
            placeholder="Secret value..."
            prop:value=move || custom_val.get()
            on:input=move |ev| custom_val.set(event_target_value(&ev))
        />
    }
    .into_any();

    let secrets_card = el(
        "card",
        vec![
            card_head(
                "3A. Write-Only Vault Secrets Intake",
                "Encrypted into AES-256-GCM SecretVault; never written to localStorage or echoed",
                vec![btn_busy(
                    "btn primary",
                    "Seal Secrets into Vault",
                    ctx.busy,
                    submit_secrets,
                )],
            ),
            dyn_v(move || {
                let st = ctx.status_val.get();
                let vc = i_field(&st, &["vault_secrets_count"]);
                let persistent = st
                    .get("vault_persistent")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let key_src = s_field(&st, &["vault_key_source"]);
                let unres = st
                    .get("parity")
                    .map(|p| arr_field(p, &["unresolved_secrets"]).to_vec())
                    .filter(|a| !a.is_empty())
                    .or_else(|| {
                        st.get("discovery")
                            .map(|d| arr_field(d, &["unresolved_secrets"]).to_vec())
                    })
                    .unwrap_or_default();
                let unres_cnt = unres.len();
                let status_strip = el(
                    "flex wrap",
                    vec![
                        status_badge("ok", crate::api::fmt_suf(&(vc), " Secret(s) in Vault")),
                        status_badge(
                            if unres_cnt == 0 { "ok" } else { "warn" },
                            if unres_cnt == 0 {
                                "0 Missing Slots".to_string()
                            } else {
                                crate::api::fmt_suf(&(unres_cnt), " Slot(s) Need Entry")
                            },
                        ),
                        status_badge(
                            if persistent { "info" } else { "warn" },
                            if persistent {
                                if key_src.is_empty() {
                                    "Persistent Vault Key".to_string()
                                } else {
                                    crate::api::fmt_wrap("Persistent Key (", &(key_src), ")")
                                }
                            } else {
                                "Ephemeral Vault Key (Set MONARR_VAULT_KEY_FILE)".to_string()
                            },
                        ),
                    ],
                );
                let body = if unres.is_empty() {
                    el(
                        "banner ok",
                        vec![span_t(
                            "",
                            "All required discovered credential slots are sealed in Vault."
                                .to_string(),
                        )],
                    )
                } else {
                    let rows: Vec<AnyView> = unres
                        .into_iter()
                        .map(|slot| {
                            let vk = s_field(&slot, &["vault_key"]).to_string();
                            let field = s_field(&slot, &["field"]).to_string();
                            let label =
                                crate::api::sbuf!(s_field(&slot, &["app_name"]), " (", field, ")");
                            let reason = s_field(&slot, &["reason"]).to_string();
                            secret_slot_row(label, vk, field, reason, secret_inputs, revealed_keys)
                        })
                        .collect();
                    el("stack", rows)
                };
                el("stack", vec![status_strip, body])
            }),
            el(
                "subbox stack",
                vec![
                    div_t("field-label", "Optional Custom Secret Slot".to_string()),
                    el(
                        "flex wrap",
                        vec![
                            input_sig(
                                "text",
                                "mono f-170",
                                "Custom slot (e.g. clients.qbittorrent.password)",
                                custom_key,
                            ),
                            custom_secret_input,
                            view! {
                                <button
                                    type="button"
                                    class="btn sm"
                                    aria-pressed=move || if revealed_keys.get().contains("__custom") { "true" } else { "false" }
                                    on:click=move |_| {
                                        revealed_keys.update(|s| {
                                            if !s.remove("__custom") {
                                                s.insert("__custom".to_string());
                                            }
                                        });
                                    }
                                >{move || if revealed_keys.get().contains("__custom") { "Hide" } else { "Reveal" }}</button>
                            }
                            .into_any(),
                        ],
                    ),
                ],
            ),
            dyn_v(move || {
                let s = seal_summary.get();
                if s.is_null() {
                    return empty();
                }
                let pills: Vec<AnyView> = arr_field(&s, &["sealed"])
                    .iter()
                    .map(|it| {
                        span_t(
                            "badge ok sensitive-text",
                            crate::api::sbuf!(s_field(it, &["key"]), " = ", s_field(it, &["hint"])),
                        )
                    })
                    .collect();
                el(
                    "banner ok",
                    vec![el(
                        "stack w-full g-6",
                        vec![
                            strong_t(crate::api::fmt_wrap(
                                "Sealed ",
                                &(i_field(&s, &["sealed_count"])),
                                " secret(s) into Vault",
                            )),
                            el("chip-bar", pills),
                        ],
                    )],
                )
            }),
        ],
    );

    let parity_card = el(
        "card",
        vec![
            card_head(
                "3B. 6-Dimension Parity Scorecard",
                "Live health & completeness across catalog, profiles, indexers, hardlinks, transfers, and vault secrets",
                vec![
                    btn_busy("btn sm", "Evaluate Parity", ctx.busy, move || {
                        if ctx.busy.get_untracked() {
                            return;
                        }
                        ctx.action_err.set(None);
                        ctx.busy.set(true);
                        spawn_req_res(
                            "POST",
                            "/api/v1/transition/parity".to_string(),
                            Some(json!({})),
                            Box::new(move |res| {
                                let _ = ctx.busy.try_set(false);
                                match res {
                                    Ok(v) => {
                                        app.toast(
                                            "ok",
                                            crate::api::fmt_wrap("Parity evaluated: ", &(v.get("parity")
                                                    .map(|p| i_field(p, &["overall_score"]))
                                                    .unwrap_or(0)), "%"),
                                        );
                                        refresh_tx_state(ctx, None);
                                    }
                                    Err(e) => {
                                        let _ = ctx.action_err.try_set(Some(crate::api::fmt_wrap("Parity check failed: ", &(e), ". Run Step 1 discovery first.")));
                                        app.toast("danger", crate::api::fmt_pre("Parity failed: ", &(e)));
                                    }
                                }
                            }),
                        );
                    }),
                    btn("btn sm primary", "Continue to Cut Over →", move || {
                        ctx.step_picked.set(true);
                        ctx.active_step.set(4);
                    }),
                ],
            ),
            dyn_v(move || {
                let st = ctx.status_val.get();
                let Some(parity) = st.get("parity").filter(|p| p.get("dimensions").is_some()) else {
                    return empty_state(
                        "Parity not evaluated yet",
                        "Run Shadow Sync or click Evaluate Parity above.",
                    );
                };
                let score = i_field(parity, &["overall_score"]).clamp(0, 100);
                let (rtone, rlbl, fcls) = match s_field(parity, &["readiness"]) {
                    "ready" => ("ok", "Ready for Cutover", "progress-fill ok"),
                    "ready_with_warnings" => ("warn", "Ready with Warnings", "progress-fill warn"),
                    _ => ("danger", "Blocked", "progress-fill danger"),
                };
                let blockers = str_list(parity, "blockers");
                let warnings = str_list(parity, "warnings");
                let dims = arr_field(parity, &["dimensions"]);
                let pass_cnt = dims
                    .iter()
                    .filter(|d| s_field(d, &["badge"]) == "pass")
                    .count();
                let warn_cnt = dims
                    .iter()
                    .filter(|d| s_field(d, &["badge"]) == "warn")
                    .count();
                let fail_cnt = dims.len().saturating_sub(pass_cnt + warn_cnt);

                let dim_cards: Vec<AnyView> = dims
                    .iter()
                    .map(|d| {
                        let ds = i_field(d, &["score"]).clamp(0, 100);
                        let (bcls, blbl, df) = match s_field(d, &["badge"]) {
                            "pass" => ("ok", "Pass", "progress-fill ok"),
                            "warn" => ("warn", "Warn", "progress-fill warn"),
                            _ => ("danger", "Fail", "progress-fill danger"),
                        };
                        el(
                            "subbox stack",
                            vec![
                                el(
                                    "row",
                                    vec![
                                        strong_cls("fs-13", s_field(d, &["label"]).to_string()),
                                        status_badge(bcls, crate::api::sbuf!(blbl, " · ", ds, "%")),
                                    ],
                                ),
                                crate::views::ops::progress_bar_aria(ds as f64, "progress-track", df, ds, 100, "Domain parity score"),
                                div_t(
                                    "field-hint sensitive-text",
                                    crate::api::sbuf!("Monarr ", i_field(d, &["monarr_count"]), " / Upstream ", i_field(d, &["upstream_count"]), " · ", s_field(d, &["detail"])),
                                ),
                            ],
                        )
                    })
                    .collect();

                el(
                    "stack",
                    vec![
                        el(
                            "subbox stack",
                            vec![
                                el(
                                    "row",
                                    vec![
                                        el(
                                            "flex wrap",
                                            vec![
                                                div_t("fs-20 fw-700", crate::api::fmt_suf(&(score), "%")),
                                                status_badge(rtone, rlbl.to_string()),
                                                span_t(
                                                    "badge mono",
                                                    crate::api::sbuf!(pass_cnt, " Pass · ", warn_cnt, " Warn · ", fail_cnt, " Fail"),
                                                ),
                                            ],
                                        ),
                                        span_t(
                                            "field-hint",
                                            short_iso_time(s_field(parity, &["evaluated_at"])),
                                        ),
                                    ],
                                ),
                                crate::views::ops::progress_bar_aria(score as f64, "progress-track", fcls, score, 100, "Overall parity score"),
                            ],
                        ),
                        bullet_banner("banner danger", "Cutover Blockers", blockers),
                        bullet_banner("banner warn", "Parity Warnings", warnings),
                        el("auto-grid", dim_cards),
                        fallback_structured(st.get("capabilities").cloned().unwrap_or(Value::Null), "No instance evidence."),
                        fallback_structured(parity.clone(), "No parity data."),
                    ],
                )
            }),
        ],
    );

    el("stack", vec![secrets_card, parity_card])
}

fn render_cutover_summary(mut res: Value) -> AnyView {
    if let Some(result) = res.as_object_mut() {
        result.remove("stop_commands");
    }
    if res.is_null() {
        return div_t(
            "field-hint",
            "Preview the affected modules and check who can still write.".to_string(),
        );
    }
    let dry_run = b_field(&res, &["dry_run"]);
    let snap_id = s_field(&res, &["snapshot_id"]);
    let domains = str_list(&res, "domains");
    let modules = str_list(&res, "enabled_modules");

    let warnings = str_list(&res, "warnings");
    let blockers = res
        .pointer("/writer_fence/verdict")
        .map(|v| str_list(v, "blockers"))
        .unwrap_or_default();
    let transfer_mig = res.get("transfer_migration").filter(|v| !v.is_null());

    let banner = el(
        if dry_run { "banner info" } else { "banner ok" },
        vec![
            el(
                "flex wrap",
                vec![
                    status_badge(
                        if dry_run { "info" } else { "ok" },
                        if dry_run {
                            "Dry-Run Preview".to_string()
                        } else {
                            "Live Cutover Applied".to_string()
                        },
                    ),
                    strong_t(if dry_run {
                        "Preview only. Live settings are unchanged.".to_string()
                    } else {
                        "Settings applied. Verify ownership before changing any other service."
                            .to_string()
                    }),
                ],
            ),
            if snap_id.is_empty() {
                empty()
            } else {
                span_t(
                    "badge mono sensitive-text",
                    crate::api::fmt_pre("Snapshot ", &(short_id(snap_id))),
                )
            },
        ],
    );

    let stats = vec![
        (
            "Mode",
            if dry_run { "Dry-Run Preview" } else { "Live" }.to_string(),
            "kv-val",
        ),
        ("Domains", domains.len().to_string(), "kv-val mono"),
        ("Modules Enabled", modules.len().to_string(), "kv-val mono"),
    ];

    let mig_row = match transfer_mig {
        Some(tm) => {
            let err = s_field(tm, &["error"]);
            let skipped = s_field(tm, &["skipped"]);
            if !err.is_empty() {
                checklist_row(
                    "warn",
                    "Transfer Migration".to_string(),
                    "Non-whitelist transfer migration warning".to_string(),
                    err.to_string(),
                )
            } else if !skipped.is_empty() {
                checklist_row(
                    "info",
                    "Skipped".to_string(),
                    "Transfer Migration".to_string(),
                    skipped.to_string(),
                )
            } else {
                let failed = i_field(tm, &["failed"]);
                checklist_row(
                    if failed > 0 { "warn" } else { "ok" },
                    if failed > 0 {
                        "Partial".to_string()
                    } else {
                        "Complete".to_string()
                    },
                    "Non-whitelist transfers evaluated".to_string(),
                    crate::api::sbuf!(
                        "Migrated: ",
                        i_field(tm, &["migrated", "migrated_count"]),
                        " · Skipped: ",
                        i_field(tm, &["skipped", "skipped_count"]),
                        " · Failed: ",
                        failed,
                        " (of ",
                        i_field(tm, &["total_candidates"]),
                        " candidates)"
                    ),
                )
            }
        }
        None => empty(),
    };

    el(
        "stack",
        vec![
            banner,
            bullet_banner("banner danger", "Ownership checks failed", blockers),
            kv_grid(stats),
            pill_strip("Cutover Domains", domains, "badge accent"),
            pill_strip("Enabled Modules", modules, "badge ok"),
            bullet_banner("banner warn", "Cutover Notes & Warnings", warnings),
            mig_row,
            fallback_structured(res, "No cutover output yet."),
        ],
    )
}

fn render_rollback_summary(res: Value, app: AppState) -> AnyView {
    if res.is_null() {
        return div_t(
            "field-hint",
            "Rollback dry-run or execution summary will appear here.".to_string(),
        );
    }
    let dry_run = b_field(&res, &["dry_run"]);
    let snap_id = s_field(&res, &["snapshot_id"]);
    let snap_lbl = s_field(&res, &["snapshot_label"]);
    let restored = str_list(&res, "restored_modules");
    let restarts = arr_field(&res, &["restart_commands"]).to_vec();
    let note = s_field(&res, &["note"]).to_string();

    let snap_display = if snap_lbl.is_empty() {
        short_id(snap_id)
    } else if snap_id.is_empty() {
        snap_lbl.to_string()
    } else {
        crate::api::sbuf!(snap_lbl, " (", short_id(snap_id), ")")
    };

    let banner = el(
        if dry_run { "banner info" } else { "banner ok" },
        vec![
            el(
                "flex wrap",
                vec![
                    status_badge(
                        if dry_run { "info" } else { "ok" },
                        if dry_run {
                            "Dry-Run Preview".to_string()
                        } else {
                            "Rolled Back".to_string()
                        },
                    ),
                    strong_t(if dry_run {
                        "Dry-Run Rollback Ready — no live config or DB restored yet".to_string()
                    } else {
                        "Rolled Back to Safe Shadow Snapshot".to_string()
                    }),
                ],
            ),
            if snap_display.is_empty() {
                empty()
            } else {
                span_t("badge mono sensitive-text", snap_display.clone())
            },
        ],
    );

    let stats = vec![
        (
            "Mode",
            if dry_run {
                "Dry-Run Preview"
            } else {
                "Restored"
            }
            .to_string(),
            "kv-val",
        ),
        (
            "Snapshot",
            if snap_display.is_empty() {
                "—".to_string()
            } else {
                snap_display
            },
            "kv-val mono sensitive-text",
        ),
        (
            "Restored Modules",
            restored.len().to_string(),
            "kv-val mono",
        ),
        (
            "Services to Restart",
            restarts.len().to_string(),
            "kv-val mono",
        ),
    ];

    el(
        "stack",
        vec![
            banner,
            kv_grid(stats),
            if note.is_empty() {
                empty()
            } else {
                div_t("subbox field-hint sensitive-text", note)
            },
            pill_strip("Restored Modules", restored, "badge info"),
            cmd_runbook_checklist(
                &restarts,
                "start_command",
                "Copy Restart Commands",
                "Copied restart commands",
                "No legacy restart commands generated.",
                app,
            ),
            fallback_structured(res, "No rollback output yet."),
        ],
    )
}

fn step_cutover_rollback(ctx: TxCtx, app: AppState) -> AnyView {
    let enable_compat_shims = RwSignal::new(true);
    let cutover_gate = RwSignal::new(false);
    let cutover_ack = RwSignal::new(false);
    let previewed_domains = RwSignal::new(Vec::<String>::new());
    let selected_snapshot = RwSignal::new(String::new());
    let previewed_snap = RwSignal::new(String::new());
    let rollback_gate = RwSignal::new(false);
    let rollback_ack = RwSignal::new(false);

    Effect::new(move |_| {
        let cur: Vec<String> = ctx.selected_domains.get().into_iter().collect();
        if cur != previewed_domains.get_untracked() {
            cutover_ack.set(false);
            cutover_gate.set(false);
        }
    });
    Effect::new(move |_| {
        let sid = selected_snapshot.get();
        let key = if sid.trim().is_empty() {
            "__latest__".to_string()
        } else {
            sid.trim().to_string()
        };
        if key != previewed_snap.get_untracked() {
            rollback_ack.set(false);
            rollback_gate.set(false);
        }
    });

    let cutover_preview_ready = move || {
        let cur: Vec<String> = ctx.selected_domains.get().into_iter().collect();
        crate::views::ops::transition_cutover_preview_ok(
            &ctx.cutover_out.get(),
            &cur,
            &previewed_domains.get(),
        )
    };
    let rollback_preview_ready = move || {
        let sid = selected_snapshot.get();
        let key = if sid.trim().is_empty() {
            "__latest__"
        } else {
            sid.trim()
        };
        crate::views::ops::transition_rollback_preview_ok(
            &ctx.rollback_out.get(),
            key,
            &previewed_snap.get(),
        )
    };

    let run_cutover = move |dry_run: bool| {
        if ctx.busy.get_untracked() {
            return;
        }
        let doms: Vec<String> = ctx.selected_domains.get_untracked().into_iter().collect();
        if doms.is_empty() {
            ctx.action_err
                .set(Some("Select at least one domain.".into()));
            return;
        }
        if !dry_run
            && !crate::views::ops::transition_cutover_preview_ok(
                &ctx.cutover_out.get_untracked(),
                &doms,
                &previewed_domains.get_untracked(),
            )
        {
            ctx.action_err.set(Some(
                "Run Dry-Run Cutover for the currently selected domains before executing live cutover.".into(),
            ));
            return;
        }
        ctx.action_err.set(None);
        ctx.busy.set(true);
        let doms_saved = doms.clone();
        let payload = json!({
            "domains": doms,
            "enable_compat_shims": enable_compat_shims.get_untracked(),
            "dry_run": dry_run,
        });
        spawn_req_res(
            "POST",
            "/api/v1/transition/cutover".to_string(),
            Some(payload),
            Box::new(move |res| {
                let _ = ctx.busy.try_set(false);
                match res {
                    Ok(v) => {
                        let _ = ctx.cutover_out.try_set(v.clone());
                        let _ = cutover_gate.try_set(false);
                        let _ = cutover_ack.try_set(false);
                        if dry_run {
                            let _ = previewed_domains.try_set(doms_saved);
                            app.toast("info", "Cutover dry-run preview ready");
                        } else {
                            let _ = previewed_domains.try_set(Vec::new());
                            app.toast(
                                "ok",
                                crate::api::fmt_wrap(
                                    "Live cutover applied (",
                                    &(arr_field(&v, &["enabled_modules"]).len()),
                                    " module(s))",
                                ),
                            );
                            refresh_tx_state(ctx, Some(app));
                        }
                    }
                    Err(e) => {
                        let _ = ctx.action_err.try_set(Some(crate::api::fmt_wrap("Cutover failed: ", &(e), ". Ensure Step 2 Shadow Sync succeeded and Step 3 parity blockers are resolved.")));
                        app.toast("danger", crate::api::fmt_pre("Cutover failed: ", &(e)));
                    }
                }
            }),
        );
    };

    let run_rollback = move |dry_run: bool| {
        if ctx.busy.get_untracked() {
            return;
        }
        let sid = selected_snapshot.get_untracked();
        let snap_key = if sid.trim().is_empty() {
            "__latest__".to_string()
        } else {
            sid.trim().to_string()
        };
        if !dry_run
            && !crate::views::ops::transition_rollback_preview_ok(
                &ctx.rollback_out.get_untracked(),
                &snap_key,
                &previewed_snap.get_untracked(),
            )
        {
            ctx.action_err.set(Some(
                "Run Dry-Run Rollback for the selected snapshot before executing rollback.".into(),
            ));
            return;
        }
        ctx.action_err.set(None);
        ctx.busy.set(true);
        let mut payload = json!({ "dry_run": dry_run });
        if !sid.trim().is_empty() {
            payload["snapshot_id"] = json!(sid.trim());
        }
        spawn_req_res(
            "POST",
            "/api/v1/transition/rollback".to_string(),
            Some(payload),
            Box::new(move |res| {
                let _ = ctx.busy.try_set(false);
                match res {
                    Ok(v) => {
                        let _ = ctx.rollback_out.try_set(v.clone());
                        let _ = rollback_gate.try_set(false);
                        let _ = rollback_ack.try_set(false);
                        if dry_run {
                            let _ = previewed_snap.try_set(snap_key);
                            app.toast("info", "Rollback dry-run preview ready");
                        } else {
                            let _ = previewed_snap.try_set(String::new());
                            app.toast("ok", "Rolled back to safe shadow snapshot");
                            refresh_tx_state(ctx, Some(app));
                        }
                    }
                    Err(e) => {
                        let _ = ctx.action_err.try_set(Some(crate::api::fmt_wrap(
                            "Rollback failed: ",
                            &(e),
                            ". Verify a snapshot exists and runtime mutations are unlocked.",
                        )));
                        app.toast("danger", crate::api::fmt_pre("Rollback failed: ", &(e)));
                    }
                }
            }),
        );
    };

    let cutover_card = el(
        "card",
        vec![
            card_head(
                "4A. Progressive Per-Domain Cutover",
                "Applies to entire domains. Include all active domains. A folder or category cannot limit this change.",
                vec![
                    btn_busy("btn sm", "Dry-Run Cutover", ctx.busy, move || {
                        run_cutover(true)
                    }),
                    btn_dyn(
                        || "btn sm primary",
                        move || ctx.busy.get() || !cutover_preview_ready(),
                        move || {
                            if ctx.busy.get() {
                                "Working...".to_string()
                            } else {
                                "Apply Live Cutover...".to_string()
                            }
                        },
                        move || {
                            if !cutover_preview_ready() {
                                app.toast("warn", "Run Dry-Run Cutover for the selected domains first.");
                                return;
                            }
                            cutover_ack.set(false);
                            cutover_gate.update(|v| *v = !*v);
                        },
                    ),
                ],
            ),
            dyn_v(move || {
                let st = ctx.status_val.get();
                let readiness = st
                    .get("parity")
                    .map(|p| s_field(p, &["readiness"]))
                    .unwrap_or("");
                if readiness == "blocked" {
                    el(
                        "banner warn",
                        vec![
                            span_t(
                                "",
                                "Step 3 parity check currently has blockers — Dry-Run Cutover works, but live cutover will block until resolved."
                                    .to_string(),
                            ),
                            btn("btn xs", "Review Step 3", move || {
                                ctx.step_picked.set(true);
                                ctx.active_step.set(3);
                            }),
                        ],
                    )
                } else {
                    empty()
                }
            }),
            el_cls_dyn(
                move || {
                    if ctx.live_cfg.get().get("web").is_some() {
                        "subbox mono"
                    } else {
                        "hidden"
                    }
                },
                vec![dyn_v(move || {
                    let web = ctx.live_cfg.get().get("web").cloned().unwrap_or(Value::Null);
                    span_t(
                        "",
                        crate::api::sbuf!("Live Compat Shims — /sonarr: ", if b_field(&web, &["enable_sonarr_compat"]) {
                                "Active"
                            } else {
                                "Off"
                            }, " · /radarr: ", if b_field(&web, &["enable_radarr_compat"]) {
                                "Active"
                            } else {
                                "Off"
                            }),
                    )
                })],
            ),
            el(
                "row",
                vec![
                    el(
                        "flex wrap",
                        vec![
                            span_t("field-label", "Cutover Domains".to_string()),
                            dyn_v(move || {
                                span_t(
                                    "badge mono",
                                    crate::api::sbuf!(ctx.selected_domains.get().len(), " / ", available_domains(&ctx.status_val.get()).len(), " selected"),
                                )
                            }),
                        ],
                    ),
                    el(
                        "flex wrap",
                        vec![
                            btn("btn xs", "Select Discovered", move || {
                                ctx.selected_domains
                                    .set(infer_domains_from_status(&ctx.status_val.get_untracked()))
                            }),
                            btn("btn xs", "Select All", move || {
                                ctx.selected_domains.set(
                                    available_domains(&ctx.status_val.get_untracked())
                                        .into_iter()
                                        .collect(),
                                )
                            }),
                            btn("btn xs ghost", "Clear", move || {
                                ctx.selected_domains.set(BTreeSet::new())
                            }),
                        ],
                    ),
                ],
            ),
            dyn_v(move || {
                let boxes = available_domains(&ctx.status_val.get())
                    .into_iter()
                    .map(|key| domain_checkbox(key, ctx.selected_domains))
                    .collect();
                el("domain-grid", boxes)
            }),
            checkbox_row(
                "check-row",
                "Enable /sonarr & /radarr compatibility shims",
                enable_compat_shims,
            ),
            el_cls_dyn(
                move || if cutover_gate.get() { "banner warn" } else { "hidden" },
                vec![el(
                    "stack w-full",
                    vec![
                        strong_t("Confirm Live Cutover Execution".to_string()),
                        checkbox_row(
                            "check-row",
                            "I verified the preview, rollback snapshot and which services must remain active.",
                            cutover_ack,
                        ),
                        el(
                            "flex wrap",
                            vec![
                                btn_dyn(
                                    || "btn sm primary",
                                    move || !cutover_ack.get() || !cutover_preview_ready() || ctx.busy.get(),
                                    || "Execute Live Cutover".to_string(),
                                    move || run_cutover(false),
                                ),
                                btn("btn sm", "Cancel", move || cutover_gate.set(false)),
                            ],
                        ),
                    ],
                )],
            ),
            dyn_v(move || render_cutover_summary(ctx.cutover_out.get())),
        ],
    );

    let rollback_card = el(
        "card",
        vec![
            card_head(
                "4B. One-Click Rollback",
                "Restore pre-shadow or pre-cutover snapshot & restart legacy services",
                vec![],
            ),
            dyn_v(move || {
                let snaps = arr_field(&ctx.status_val.get(), &["snapshots"]).to_vec();
                if snaps.is_empty() {
                    return empty_state(
                        "No rollback snapshots yet",
                        "Captured automatically on live Shadow Sync or Cutover.",
                    );
                }
                let mut opts = vec![(String::new(), "Latest Snapshot".to_string())];
                for s in snaps {
                    let sid = s_field(&s, &["id"]).to_string();
                    let lbl = crate::api::sbuf!(s_field(&s, &["label"]), " · ", short_iso_time(s_field(&s, &["created_at"])), " (", short_id(&sid), ")");
                    opts.push((sid, lbl));
                }
                el(
                    "flex wrap",
                    vec![
                        select_ex(
                            "tx-rollback-snap",
                            "f-220",
                            "Rollback snapshot",
                            Box::new(move || selected_snapshot.get()),
                            Box::new(move |v| selected_snapshot.set(v)),
                            Box::new(move || opts.clone()),
                        ),
                        btn_busy("btn sm", "Dry-Run Rollback", ctx.busy, move || {
                            run_rollback(true)
                        }),
                        btn_dyn(
                            || "btn sm danger",
                            move || ctx.busy.get() || !rollback_preview_ready(),
                            move || {
                                if ctx.busy.get() {
                                    "Working...".to_string()
                                } else {
                                    "Execute Rollback...".to_string()
                                }
                            },
                            move || {
                                if !rollback_preview_ready() {
                                    app.toast("warn", "Run Dry-Run Rollback for the selected snapshot first.");
                                    return;
                                }
                                rollback_ack.set(false);
                                rollback_gate.update(|v| *v = !*v);
                            },
                        ),
                    ],
                )
            }),
            el_cls_dyn(
                move || {
                    if rollback_gate.get() {
                        "banner danger"
                    } else {
                        "hidden"
                    }
                },
                vec![el(
                    "stack w-full",
                    vec![
                        strong_t("Confirm Transition Rollback".to_string()),
                        checkbox_row(
                            "check-row",
                            "I confirm rolling back active automation & compat shims to safe shadow defaults.",
                            rollback_ack,
                        ),
                        el(
                            "flex wrap",
                            vec![
                                btn_dyn(
                                    || "btn sm danger",
                                    move || !rollback_ack.get() || !rollback_preview_ready() || ctx.busy.get(),
                                    || "Confirm Rollback".to_string(),
                                    move || run_rollback(false),
                                ),
                                btn("btn sm", "Cancel", move || rollback_gate.set(false)),
                            ],
                        ),
                    ],
                )],
            ),
            dyn_v(move || render_rollback_summary(ctx.rollback_out.get(), app)),
        ],
    );

    el("stack", vec![cutover_card, rollback_card])
}
