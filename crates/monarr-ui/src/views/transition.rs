use crate::api::{
    arr_field, b_field, copy_to_clipboard, download_text_file, i_field, s_field, short_iso_time,
    spawn_req_res,
};
use crate::components::dom::*;
use crate::json_lite::{json, Value};
use crate::shell::hydrate_shell;
use crate::state::{AppState, Route, SettingsTab};
use leptos::prelude::*;
use std::collections::{BTreeMap, BTreeSet};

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

pub(super) fn normalize_domain(raw: &str) -> String {
    let t = raw.trim().to_ascii_lowercase();
    if t == "crossseed" || t == "cross-seed" {
        "cross_seed".to_string()
    } else {
        t
    }
}

fn phase_meta(phase: &str) -> (&'static str, &'static str) {
    match phase {
        "discovered" => ("info", "Scan complete"),
        "shadow_synced" => ("info", "Imported"),
        "parity_verified" => ("warn", "Review needed"),
        "cutover_ready" => ("ok", "Checks passed"),
        "cut_over" => ("ok", "Live"),
        "rolled_back" => ("info", "Restored"),
        "idle" => ("info", "Optional"),
        _ => ("info", "Checking…"),
    }
}

fn has_import(st: &Value) -> bool {
    matches!(
        s_field(st, &["phase"]),
        "shadow_synced" | "parity_verified" | "cutover_ready" | "cut_over"
    ) && arr_field(st, &["snapshots"])
        .iter()
        .any(|s| s_field(s, &["label"]) == "pre-shadow")
}

fn next_step(st: &Value) -> u8 {
    match s_field(st, &["phase"]) {
        "cut_over" | "rolled_back" => 4,
        "cutover_ready" if has_import(st) => 4,
        "shadow_synced" | "parity_verified" if has_import(st) => 3,
        _ if st
            .pointer("/discovery/apps")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty()) =>
        {
            2
        }
        _ => 1,
    }
}

fn changes_locked(ctx: TxCtx, app: AppState) -> bool {
    app.status.with(|s| {
        b_field(
            s,
            &[
                "runtime_mutations_locked",
                "mutations_locked",
                "shadow_read_only",
                "read_only",
            ],
        )
    }) || ctx.live_cfg.with(|cfg| {
        cfg.is_null()
            || cfg
                .pointer("/general/lock_runtime_mutations")
                .and_then(Value::as_bool)
                == Some(true)
    })
}

fn step_link(ctx: TxCtx, idx: u8, label: &'static str) -> AnyView {
    btn_dis_fn(
        "btn",
        label,
        Box::new(move || ctx.busy.get()),
        "",
        Box::new(move || {
            ctx.step_picked.set(true);
            ctx.active_step.set(idx);
        }),
    )
}

fn same_scan(old: &Value, current: &Value) -> bool {
    s_field(old, &["session_id"]) == s_field(current, &["session_id"])
}
fn current_revision(old: &Value, current: &Value) -> bool {
    same_scan(old, current)
        && s_field(old, &["updated_at"]) == s_field(current, &["updated_at"])
        && s_field(old, &["phase"]) == s_field(current, &["phase"])
}

fn clear_reviews(ctx: TxCtx) {
    ctx.shadow_out.set(Value::Null);
    ctx.cutover_out.set(Value::Null);
    ctx.rollback_out.set(Value::Null);
}
fn active_domains(st: &Value) -> BTreeSet<String> {
    str_list(st, "cutover_domains")
        .into_iter()
        .map(|v| normalize_domain(&v))
        .filter(|v| !v.is_empty())
        .collect()
}

fn available_domains(st: &Value) -> BTreeSet<String> {
    // A build's supported list alone includes services the user does not run
    // and adapters that must remain external.
    let mut set = active_domains(st);
    let supported: BTreeSet<_> = str_list(st, "cutover_domains_available")
        .into_iter()
        .map(|d| normalize_domain(&d))
        .collect();
    for item in arr_field(st, &["capabilities"]) {
        let domain = normalize_domain(s_field(item, &["domain"]));
        if s_field(item, &["disposition"]) == "candidate" && supported.contains(&domain) {
            set.insert(domain);
        }
    }
    if (set.contains("tv") || set.contains("movies")) && supported.contains("compat_shims") {
        set.insert("compat_shims".into());
    }
    set
}

fn infer_domains_from_status(st: &Value) -> BTreeSet<String> {
    let active = active_domains(st);
    if active.is_empty() {
        available_domains(st)
    } else {
        active
    }
}

fn domain_label(key: &str) -> &str {
    match key {
        "tv" => "TV series",
        "movies" => "Movies",
        "music" => "Music",
        "books" => "Books",
        "subtitles" => "Subtitles",
        "indexers" => "Search sources",
        "racer" => "IRC announcements",
        "cross_seed" | "crossseed" => "Cross-seeding",
        "requests" => "Requests",
        "retention" => "Cleanup rules",
        "transfers" => "Transfers",
        "live_tv" => "Live TV",
        "compat_shims" => "Sonarr and Radarr API compatibility",
        "plex" => "Plex",
        other => other,
    }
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
    let new_scan = ctx
        .status_val
        .with_untracked(|prior| prior.is_null() || !same_scan(prior, &v));
    let changed = ctx
        .status_val
        .with_untracked(|prior| !current_revision(prior, &v));
    if changed {
        // Never carry review or confirmation state to a different inventory.
        for out in [ctx.shadow_out, ctx.cutover_out, ctx.rollback_out] {
            if new_scan || out.with_untracked(|v| b_field(v, &["dry_run"])) {
                out.set(Value::Null);
            }
        }
    }
    if new_scan || changed {
        ctx.selected_domains.set(infer_domains_from_status(&v));
        ctx.artifacts_val
            .set(v.pointer("/plan/artifacts").cloned().unwrap_or(Value::Null));
    }
    if new_scan && !ctx.status_val.with_untracked(Value::is_null) {
        ctx.step_picked.set(false);
    }
    if !ctx.step_picked.get_untracked() {
        ctx.active_step.set(next_step(&v));
    }
    ctx.status_val.set(v);
}

fn refresh_tx_state(ctx: TxCtx, app: Option<AppState>) {
    if let Some(a) = app {
        hydrate_shell(a);
        // The workspace effect below reloads status and settings on this tick.
        a.trigger_refresh();
        return;
    }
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
                    ctx.status_val.set(Value::Null);
                    clear_reviews(ctx);
                    let _ = ctx.action_err.try_set(Some(crate::api::fmt_pre(
                        "Couldn’t check migration progress. ",
                        &e,
                    )));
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
                    ctx.live_cfg.set(Value::Null);
                    clear_reviews(ctx);
                    let _ = ctx.action_err.try_set(Some(crate::api::fmt_pre(
                        "Couldn’t load server settings. ",
                        &e,
                    )));
                }
            }
        }),
    );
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

fn migration_tabs(ctx: TxCtx) -> AnyView {
    let st = ctx.status_val.get();
    if !is_session_active(&st) {
        return empty();
    }
    let current = ctx.active_step.get();
    let has_scan = st.get("discovery").is_some_and(Value::is_object);
    let has_restore = !arr_field(&st, &["snapshots"]).is_empty();
    let steps: Vec<_> = [
        (1u8, "1. Find apps", true),
        (2, "2. Import", has_scan),
        (3, "3. Check setup", has_scan),
        (4, "4. Switch or restore", has_restore),
    ]
    .into_iter()
    .map(|(idx, label, ready)| {
        let selected = current == idx;
        view! {
            <button type="button" role="tab"
                class=if selected { "step-pill active" } else { "step-pill" }
                aria-selected=if selected { "true" } else { "false" }
                aria-current=if selected {Some("step")} else {None}
                disabled=move || !ready || ctx.busy.get()
                on:click=move |_| { ctx.step_picked.set(true); ctx.active_step.set(idx); }>
                {label}
            </button>
        }
        .into_any()
    })
    .collect();
    el_role(
        "stepper-rail",
        "tablist",
        "Migration steps".into(),
        false,
        steps,
    )
}

fn fallback_structured(value: Value, empty_hint: &'static str) -> AnyView {
    details_box(
        "debug-raw",
        "",
        text("Technical details and JSON"),
        vec![el1("mt-8", structured(value, empty_hint, true))],
    )
}

fn checklist_row(tone: &'static str, status_lbl: String, title: String, detail: String) -> AnyView {
    el2(
        "subbox row",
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
    el1(
        tone_cls,
        el2(
            "stack w-full g-4",
            strong_t(heading.to_string()),
            el("stack", rows),
        ),
    )
}

fn pill_strip(title: &'static str, items: Vec<String>, cls: &'static str) -> AnyView {
    if items.is_empty() {
        return empty();
    }
    let chips: Vec<AnyView> = items.into_iter().map(|it| span_t(cls, it)).collect();
    el2(
        "subbox stack",
        div_t("field-label", title.to_string()),
        el("chip-bar", chips),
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
            el2(
                "subbox stack",
                el2(
                    "row nowrap ai-c g-8",
                    el2(
                        "flex wrap",
                        strong_cls("trunc sensitive-text", header_lbl),
                        if dom.is_empty() {
                            empty()
                        } else {
                            span_t("badge mono", dom)
                        },
                    ),
                    btn_s("btn xs", "Copy".to_string(), move || {
                        copy_to_clipboard(app, &copy_val, "Copied command");
                    }),
                ),
                div_t("mono sensitive-text fs-12 brk-all fg-2", cmd),
            )
        })
        .collect();

    el2(
        "stack",
        el2(
            "row",
            span_t(
                "field-label",
                crate::api::fmt_wrap("Legacy Service Commands (", &(rows.len()), ")"),
            ),
            btn("btn sm", copy_all_label, move || {
                copy_to_clipboard(app, &joined, toast_msg);
            }),
        ),
        el("stack", rows),
    )
}

fn secret_slot_row(
    app: AppState,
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
                    type=move || if !app.incognito.get() && revealed_keys.get().contains(&v1) { "text" } else { "password" }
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
                    disabled=move || app.incognito.get()
                    aria-pressed=move || if !app.incognito.get() && revealed_keys.get().contains(&v5) { "true" } else { "false" }
                    on:click=move |_| {
                        let k = v4.clone();
                        revealed_keys.update(|s| { if !s.remove(&k) { s.insert(k); } });
                    }
                >{move || if !app.incognito.get() && revealed_keys.get().contains(&v6) { "Hide" } else { "Reveal" }}</button>
            </div>
            <div class="field-hint sensitive-text">{reason}</div>
        </div>
    }
    .into_any()
}

fn domain_checkbox(
    dk: String,
    active: bool,
    selected_domains: RwSignal<BTreeSet<String>>,
) -> AnyView {
    let label = domain_label(&dk).to_owned();
    let key = dk.clone();
    view! {
        <label class="subbox check-row">
            <input type="checkbox" disabled=active
                prop:checked=move || selected_domains.with(|set|set.contains(&key))
                on:change=move |ev| {
                    if active{return;}
                    let on=event_target_checked(&ev);
                    selected_domains.update(|set| {
                        if on {set.insert(dk.to_string());} else {set.remove(&dk);}
                    });
                }
            />
            <span>{label}{if active {" (already live)"}else{""}}</span>
        </label>
    }
    .into_any()
}

pub fn transition_workspace() -> AnyView {
    let app = expect_context::<AppState>();
    let ctx = TxCtx {
        revision: RwSignal::new(0),
        status_val: sig_null(),
        live_cfg: sig_null(),
        artifacts_val: sig_null(),
        shadow_out: sig_null(),
        cutover_out: sig_null(),
        rollback_out: sig_null(),
        active_step: RwSignal::new(1u8),
        step_picked: sig_bool(false),
        busy: sig_bool(false),
        selected_domains: sig_set_str(),

        action_err: RwSignal::new(None),
        probe_localhost: sig_bool(true),
        use_default_paths: sig_bool(true),
        custom_docker: sig_bool(false),
        docker_target: RwSignal::new("/var/run/docker.sock".to_string()),
        search_roots: sig_str(""),
        compose_files: sig_str(""),
        remote_kind: RwSignal::new("sonarr".to_string()),
        remote_url: sig_str(""),
        remote_apps: RwSignal::new(Vec::<(String, String)>::new()),
    };

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        refresh_tx_state(ctx, None);
    });

    let header_card = el(
        "stack g-8",
        vec![
            el2(
                "row wrap",
                el2(
                    "flex wrap",
                    h2_cls("workspace-title", vec![text("Migration")]),
                    dyn_v(move || {
                        let st = ctx.status_val.get();
                        let (tone, label) = phase_meta(s_field(&st, &["phase"]));
                        if st.is_null() {
                            empty()
                        } else {
                            status_badge(tone, label.into())
                        }
                    }),
                ),
                el2(
                    "flex wrap g-6",
                    crate::shell::tools::button("offline-import", "Book and comic backups"),
                    btn_busy("btn sm", "Refresh", ctx.busy, move || {
                        ctx.action_err.set(None);
                        refresh_tx_state(ctx, None);
                    }),
                ),
            ),
            dyn_v(move || {
                if ctx.live_cfg.with(|c| !c.is_null()) && changes_locked(ctx, app) {
                    div_s("banner warn","Server changes are locked. You can review this migration. To make changes, unlock Monarr on the server with monarr unlock-mutations.")
                } else {
                    empty()
                }
            }),
            dyn_v(move || match ctx.action_err.get() {
                Some(err) => el_role(
                    "banner danger",
                    "alert",
                    String::new(),
                    false,
                    vec![
                        span_t("sensitive-text", err),
                        btn("btn xs", "Refresh status", move || {
                            ctx.action_err.set(None);
                            refresh_tx_state(ctx, None)
                        }),
                    ],
                ),
                None => empty(),
            }),
            dyn_v(move || migration_tabs(ctx)),
        ],
    );
    let step_body = dyn_v(move || match ctx.active_step.get() {
        1 => step_discover(ctx, app),
        2 => step_topology_shadow(ctx, app),
        3 => step_secrets_parity(ctx, app),
        _ => step_cutover_rollback(ctx, app),
    });
    el(
        "page-wrap stack migration-workspace",
        vec![
            header_card,
            show_if(
                move || ctx.status_val.with(Value::is_null) && ctx.action_err.with(Option::is_none),
                || div_s("field-hint", "Checking migration progress…"),
            ),
            hide_when(
                Box::new(move || ctx.status_val.with(Value::is_null)),
                step_body,
            ),
        ],
    )
}

fn scan_issue(ctx: TxCtx) -> Option<&'static str> {
    if !ctx.remote_url.with(|s| s.trim().is_empty()) {
        return Some("Choose Add app or clear the unfinished address before you scan.");
    }
    if ctx.custom_docker.get()
        && ctx.docker_target.with(|s| {
            let t = s.trim();
            !(t.starts_with('/')
                || ["unix://", "http://", "tcp://"].iter().any(|prefix| {
                    t.strip_prefix(prefix)
                        .is_some_and(|value| !value.is_empty())
                }))
        })
    {
        return Some(
            "Enter a socket path or a Docker host starting with unix://, http:// or tcp://.",
        );
    }
    if !ctx.probe_localhost.get()
        && !ctx.use_default_paths.get()
        && !ctx.custom_docker.get()
        && ctx.remote_apps.with(Vec::is_empty)
        && parse_path_list(&ctx.search_roots.get()).is_empty()
        && parse_path_list(&ctx.compose_files.get()).is_empty()
    {
        return Some("Choose at least one place to look for apps.");
    }
    None
}

fn step_discover(ctx: TxCtx, app: AppState) -> AnyView {
    let review = sig_null();
    let remote_error = sig_str("");
    let reviewed =
        move || review.with(|r| !r.is_null() && ctx.status_val.with(|s| current_revision(r, s)));
    let run_discover = move || {
        if ctx.busy.get_untracked()
            || !untrack(reviewed)
            || untrack(|| changes_locked(ctx, app) || scan_issue(ctx).is_some())
            || ctx
                .status_val
                .with_untracked(|s| s_field(s, &["phase"]) == "cut_over")
        {
            return;
        }
        review.set(Value::Null);
        ctx.action_err.set(None);
        ctx.busy.set(true);
        clear_reviews(ctx);
        let reviewed_session_id = ctx
            .status_val
            .with_untracked(|s| s_field(s, &["session_id"]).to_string());
        let mut req = json!({
            "reviewed_session_id":reviewed_session_id,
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
                let target = if t.starts_with('/') {
                    crate::api::fmt_pre("unix://", t)
                } else {
                    t.to_string()
                };
                req["docker_host"] = json!(target);
            }
        }
        spawn_req_res(
            "POST",
            "/api/v1/transition/discover".to_string(),
            Some(req),
            Box::new(move |res| {
                if ctx.busy.try_set(false).is_some() {
                    return;
                }
                match res {
                    Ok(v) => {
                        app.toast(
                            "ok",
                            "Scan saved. Review the apps and credentials Monarr found.",
                        );
                        apply_status_snapshot(ctx, v);
                        ctx.step_picked.set(true);
                        ctx.active_step.set(1);
                        refresh_tx_state(ctx, None);
                    }
                    Err(e) => {
                        ctx.action_err
                            .set(Some(crate::api::fmt_pre("Scan failed. ", &e)));
                        app.toast(
                            "danger",
                            "Scan failed. Review the scan locations and server access.",
                        );
                    }
                }
            }),
        );
    };
    let remote = el(
        "stack g-6",
        vec![
            div_s("field-label", "Apps on other servers"),
            div_s(
                "field-hint",
                "Use the address Monarr can reach. Leave credentials out of the address.",
            ),
            el3(
                "flex wrap",
                labelled_control(
                    "App",
                    select_ex(
                        "tx-remote-kind",
                        "",
                        "App",
                        Box::new(move || ctx.remote_kind.get()),
                        Box::new(move |v| {
                            ctx.remote_kind.set(v);
                            remote_error.set(String::new());
                        }),
                        Box::new(move || {
                            str_list(&ctx.status_val.get(), "app_kinds")
                                .into_iter()
                                .map(|k| (k.clone(), k))
                                .collect()
                        }),
                    ),
                ),
                el1(
                    "f-190 sensitive-text",
                    field_input_ty("App URL", "url", "http://server:8989", ctx.remote_url),
                ),
                btn_dis_fn(
                    "btn sm",
                    "Add app",
                    Box::new(move || ctx.remote_url.with(|s| s.trim().is_empty())),
                    "",
                    Box::new(move || {
                        let address = ctx.remote_url.get_untracked();
                        let url = address.trim().trim_end_matches('/');
                        if crate::views::ops::parse_req_http_url(url, "App URL").is_err()
                            || url.contains(['@', '?', '#', '\\'])
                            || url.contains(char::is_whitespace)
                            || url
                                .split_once("://")
                                .is_none_or(|(_, rest)| rest.is_empty() || rest.starts_with('/'))
                        {
                            remote_error.set("Enter a full http:// or https:// address without passwords or query parameters.".into());
                            return;
                        }
                        let entry = (ctx.remote_kind.get_untracked(), url.to_string());
                        ctx.remote_apps.update(|apps| {
                            if !apps.contains(&entry) {
                                apps.push(entry);
                            }
                        });
                        ctx.remote_url.set(String::new());
                        remote_error.set(String::new());
                    }),
                ),
            ),
            dyn_v(move || {
                if remote_error.get().is_empty() || ctx.remote_url.with(|v| v.is_empty()) {
                    empty()
                } else {
                    div_t("banner warn", remote_error.get())
                }
            }),
            dyn_v(move || {
                let rows = ctx
                    .remote_apps
                    .get()
                    .into_iter()
                    .enumerate()
                    .map(|(i, (k, u))| {
                        el2(
                            "row wrap",
                            span_t("sensitive-text", crate::api::sbuf!(k, " · ", u)),
                            btn_aria(
                                "btn xs",
                                "Remove".into(),
                                crate::api::sbuf!("Remove ", k, " at ", u),
                                String::new(),
                                false,
                                move || {
                                    ctx.remote_apps.update(|apps| {
                                        if i < apps.len() {
                                            apps.remove(i);
                                        }
                                    });
                                },
                            ),
                        )
                    })
                    .collect();
                el("stack g-6", rows)
            }),
        ],
    );
    let options=details_box("subbox stack","ptr fw-600 fs-sm",text("Change scan locations or add another server"),vec![
        el("stack mt-8",vec![
            checkbox_row("check-row","Check common app ports on this server",ctx.probe_localhost),
            checkbox_row("check-row","Look in standard app folders and Docker sockets",ctx.use_default_paths),
            div_s("field-hint","A Docker host set on the server is also checked unless you specify another one."),
            checkbox_row("check-row","Use a different Docker socket or host",ctx.custom_docker),
            hide_when(Box::new(move || !ctx.custom_docker.get()),field_input("Docker socket or host","/var/run/docker.sock", ctx.docker_target)),
            div_s("field-hint","Use paths on the Monarr server. Separate multiple paths with commas."),
            el2("two-col sensitive-text",field_input("Extra folders or export files","/mnt/user/appdata, /opt/arr",ctx.search_roots),
                field_input("Compose files","/srv/media/docker-compose.yml",ctx.compose_files)),
            remote
        ])
    ]);
    let options = fieldset_dis(
        "migration-fields stack",
        Box::new(move || ctx.busy.get() || reviewed() || changes_locked(ctx, app)),
        vec![options],
    );
    let scan_card = el("card stack",vec![
        dyn_v(move || if is_session_active(&ctx.status_val.get()){
            div_s("card-title","Start another scan")
        } else {
            el2("stack g-6", div_s("card-title","Find your existing apps"),
                div_s("fg-2","Moving from Sonarr, Radarr, Plex or another media app? Find your apps, preview the import, then choose when to switch."))
        }),
        dyn_v(move || if count_discover_overrides(ctx)==0 {
            div_s("field-hint","Monarr will check common ports, app folders and Docker on this server.")
        } else {
            div_s("field-hint","Monarr will use the scan locations you selected.")
        }),
        options,
        div_s("field-hint","Scanning leaves your other apps running. Monarr saves the results and encrypts any credentials it finds in the Vault."),
        dyn_v(move || match scan_issue(ctx) {
            Some(issue)=>div_s("banner warn",issue),
            None =>empty()
        }),
        show_if(move || !reviewed(),move ||el1("flex",btn_dyn(||"btn primary",
           move ||ctx.busy.get()||changes_locked(ctx,app)||scan_issue(ctx).is_some(),
           move || if ctx.busy.get(){"Scanning…"}else{"Review scan"}.into(),
           move ||review.set(ctx.status_val.get_untracked())))),
        show_if(reviewed, move ||el("subbox stack",vec![
            strong_s("Scan and save credentials?"),
            div_s("banner warn","Matching Vault credentials may be replaced. Restoring a migration snapshot won’t bring the old credentials back."),
            show_if(move ||is_session_active(&ctx.status_val.get()),||
               div_s("field-hint","A new scan starts a new migration. Import progress and restore points from this session will no longer appear here.")),
            el2("flex wrap",btn("btn","Cancel",move || review.set(Value::Null)),
              btn_dis_fn("btn primary","Scan and save",Box::new(move ||ctx.busy.get()||changes_locked(ctx,app)),"",Box::new(run_discover)))
        ])),
    ]);
    let result_panel = dyn_v(move || {
        let st = ctx.status_val.get();
        let Some(disc) = st.get("discovery").filter(|v| v.is_object()) else {
            return empty();
        };
        let apps = arr_field(disc, &["apps"]).to_vec();
        let total_apps = apps.len();
        if total_apps == 0 {
            return el("card stack", vec![
                div_s("card-title","No apps found"),
                div_s("field-hint","Check the folders and server addresses below. For a new installation, use Setup & modules."),
                bullet_banner("banner warn","Scan warnings",str_list(disc,"warnings")),
                el1("flex",btn("btn","Open setup",move ||app.navigate(Route::Settings(SettingsTab::Setup))))
            ]);
        }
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

        let summary_strip = el4(
            "flex wrap",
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
                el4(
                    "subbox stack",
                    el2(
                        "row nowrap ai-start g-8",
                        crate::views::ops::div_safe_title(
                            app,
                            "trunc sensitive-text fw-600 f-1 mw-0",
                            full_title,
                            full_name,
                        ),
                        el1(
                            "shrink-0",
                            status_badge(
                                if reach { "ok" } else { "warn" },
                                if reach { "Reachable" } else { "Offline" }.to_string(),
                            ),
                        ),
                    ),
                    div_t(
                        "field-hint mono trunc sensitive-text",
                        crate::api::sbuf!(fam, " · ", sub),
                    ),
                    el3(
                        "flex wrap",
                        status_badge(auth_tone, albl.to_string()),
                        span_t(
                            "badge mono",
                            crate::api::fmt_suf(
                                &(arr_field(&a, &["vault_slots"]).len()),
                                " slot(s)",
                            ),
                        ),
                        if roots_cnt > 0 {
                            span_t("badge mono", crate::api::fmt_suf(&(roots_cnt), " root(s)"))
                        } else {
                            empty()
                        },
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
                )
            })
            .collect();

        el(
            "card",
            vec![
                card_head(
                "Apps found",
                "Check which apps Monarr can reach. You can supply missing credentials in step 3.",
                vec![step_link(ctx,2,"Review import")],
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

    el(
        "stack",
        vec![
            result_panel,
            hide_when(
                Box::new(move || {
                    ctx.status_val
                        .with(|s| s_field(s, &["phase"]) == "cut_over")
                }),
                scan_card,
            ),
            show_if(
                move || !is_session_active(&ctx.status_val.get()),
                move || {
                    el2(
                        "row wrap",
                        div_s("field-hint", "Starting fresh? You can skip migration."),
                        btn("btn", "Open setup", move || {
                            app.navigate(Route::Settings(SettingsTab::Setup))
                        }),
                    )
                },
            ),
            show_if(
                move || {
                    ctx.status_val
                        .with(|s| s_field(s, &["phase"]) == "cut_over")
                },
                move || {
                    el2(
                        "subbox row wrap",
                        text(
                            "Monarr is live. Restore a snapshot before starting another migration.",
                        ),
                        step_link(ctx, 4, "Review restore options"),
                    )
                },
            ),
        ],
    )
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
            "Preview",
            "Monarr hasn’t changed your settings or imported data.".to_string(),
        )
    } else {
        (
            "banner ok",
            "ok",
            "Imported",
            "Monarr saved the import. Review each result before switching.".to_string(),
        )
    };

    let banner = el2(
        banner_cls,
        el2(
            "flex wrap",
            status_badge(banner_tone, banner_lbl.to_string()),
            strong_t(headline),
        ),
        if snap_id.is_empty() {
            empty()
        } else {
            span_t(
                "badge mono sensitive-text",
                crate::api::fmt_pre("Snapshot ", &(short_id(snap_id))),
            )
        },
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
            (
                "Recommended modules",
                rec_mods.len().to_string(),
                "kv-val mono",
            ),
            (
                "Search sources to import",
                i_field(&out, &["native_indexers_planned"]).to_string(),
                "kv-val mono",
            ),
            (
                "Settings groups to change",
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
                pill_strip("Recommended modules", rec_mods, "badge"),
                if note_rows.is_empty() {
                    empty()
                } else {
                    el("stack", note_rows)
                },
                fallback_structured(out, "No import details available."),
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
        (
            "Search sources",
            crate::api::sbuf!(upserted, " saved / ", loaded, " loaded"),
            "kv-val mono",
        ),
        (
            "Retention Rules",
            crate::api::fmt_suf(&(ret), " imported (dry-run)"),
            "kv-val mono",
        ),
        (
            "Readiness score",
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

    el4(
        "stack",
        banner,
        kv_grid(stats),
        el4(
            "stack",
            sync_status_row("Indexers Sync", &idx_sync),
            sync_status_row("Library Metadata & Catalog Sync", &lib_sync),
            sync_status_row("Plex Library Sync", &plx_sync),
            export_row,
        ),
        fallback_structured(out, "No import details available."),
    )
}

fn shadow_ready(st: &Value, out: &Value) -> bool {
    let sid = s_field(st, &["session_id"]);
    !sid.is_empty()
        && sid == s_field(out, &["session_id"])
        && s_field(st, &["phase"]) != "cut_over"
        && b_field(out, &["dry_run"])
        && !s_field(out, &["plan_digest"]).is_empty()
        && out.get("shadow_config_patch").is_some_and(Value::is_object)
}

fn step_topology_shadow(ctx: TxCtx, app: AppState) -> AnyView {
    let art_tab = sig_str("monarr_toml");
    let acknowledged = sig_bool(false);
    let previewed = move || {
        ctx.status_val
            .with(|st| ctx.shadow_out.with(|out| shadow_ready(st, out)))
    };
    let run_shadow = move |dry_run: bool| {
        if ctx.busy.get_untracked()
            || untrack(|| changes_locked(ctx, app))
            || (!dry_run && (!untrack(previewed) || !acknowledged.get_untracked()))
        {
            return;
        }
        let before = ctx.status_val.get_untracked();
        if s_field(&before, &["phase"]) == "cut_over"
            || s_field(&before, &["session_id"]).is_empty()
        {
            return;
        }
        let mut payload =
            json!({"dry_run":dry_run,"reviewed_session_id":s_field(&before,&["session_id"])});
        if !dry_run {
            payload["reviewed_plan_digest"] = ctx
                .shadow_out
                .with_untracked(|out| json!(s_field(out, &["plan_digest"])));
        }
        ctx.action_err.set(None);
        ctx.busy.set(true);
        clear_reviews(ctx);
        acknowledged.set(false);
        spawn_req_res(
            "POST",
            "/api/v1/transition/shadow".to_string(),
            Some(payload),
            Box::new(move |res| {
                if ctx.busy.try_set(false).is_some() {
                    return;
                }
                match res {
                    Ok(v) if dry_run => {
                        if !ctx
                            .status_val
                            .with_untracked(|s| current_revision(s, &before))
                            || !shadow_ready(&before, &v)
                        {
                            ctx.action_err.set(Some(
                                "The migration changed. Refresh and preview the import again."
                                    .into(),
                            ));
                            return;
                        }
                        ctx.shadow_out.set(v);
                    }
                    Ok(v) => {
                        ctx.shadow_out.set(v);
                        app.toast("ok", "Import saved. Review the results before switching.");
                        refresh_tx_state(ctx, Some(app));
                    }
                    Err(e) => {
                        ctx.action_err.set(Some(crate::api::fmt_pre(
                            "Couldn’t finish the import step. ",
                            &e,
                        )));
                        app.toast(
                            "danger",
                            "Import step failed. Check the details at the top of Migration.",
                        );
                        if !dry_run {
                            refresh_tx_state(ctx, None);
                        }
                    }
                }
            }),
        );
    };
    let topo_card = dyn_v(move || {
        let st = ctx.status_val.get();
        let Some(topo) = st.get("topology").filter(|v| v.is_object()) else {
            return empty_state("No folder information yet", "Finish the scan in step 1.");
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
                        "Check path".to_string()
                    } else {
                        "Missing on server".to_string()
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
                    "verified_same_fs" => ("ok", "Hard link available"),
                    "cross_filesystem_copy" => ("warn", "Requires a copy"),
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

        let has_issues = !issue_rows.is_empty() || hl_bad > 0 || hl_ok < hl_total;
        let mut rows = vec![];
        if !issue_rows.is_empty() {
            rows.push(el("stack", issue_rows));
        }
        if !hl_rows.is_empty() {
            rows.push(el("stack", hl_rows));
        }
        if !roots.is_empty() {
            rows.push(kv_grid(roots));
        }
        if !rm_rows.is_empty() {
            rows.push(el("stack", rm_rows));
        }
        if !wl_rows.is_empty() {
            rows.push(el("stack", wl_rows));
        }
        if rows.is_empty() && vol_flags.is_empty() {
            return empty();
        }
        rows.push(btn(vol_cls, "Copy Docker volume options", move || {
            copy_to_clipboard(app, &vol_flags, "Docker volume options copied");
        }));
        rows.push(fallback_structured(topo.clone(), "No folder information."));
        let folders = el("stack mt-8", rows);
        if has_issues {
            el2("card stack",div_s("banner warn","Review these folders before importing. Files on different drives may need a full copy."),folders)
        } else {
            details_box(
                "card",
                "ptr fw-600",
                text("Folders, file links and tracker settings"),
                vec![folders],
            )
        }
    });
    let shadow_card = el("card stack",vec![
        div_s("card-title","Import into Monarr"),
        div_s("fg-2","Preview the settings and search sources Monarr can import. Your other apps keep running until you decide how to switch."),
        dyn_v(move || {
            let st=ctx.status_val.get();
            let out=ctx.shadow_out.get();
            if s_field(&st,&["phase"])=="cut_over"{
                return el2("row wrap",text("Monarr is live. Restore a snapshot before importing again."),step_link(ctx,4,"Review restore options"));
            }
            let mut controls=vec![btn_dyn(||"btn primary",
                move ||ctx.busy.get()||changes_locked(ctx,app),
                move || if ctx.busy.get() {"Working…"} else {"Preview import"}.into(),
                move ||run_shadow(true))];
            if has_import(&st){controls.push(step_link(ctx,3,"Check setup"));}
            let mut parts=vec![el("flex wrap",controls)];
            if !out.is_null(){parts.push(render_shadow_summary(out));}
            else if has_import(&st){parts.push(div_s("field-hint","This scan has already been imported. Preview again only if you want to repeat the import."));}
            else if let Some(plan)=st.get("plan") {
                let notes=str_list(plan,"summary_notes");
                if !notes.is_empty() {
                    parts.push(details_box("subbox","ptr fw-600",text("Import notes"),vec![el("stack g-6",notes.into_iter().map(|n|div_t("field-hint",n)).collect())]));
                }
            }
            el("stack",parts)
        }),
        show_if(previewed,move ||el("subbox stack",vec![
            strong_s("Apply this import?"),
            div_s("field-hint","Monarr will save a restore point, update its settings, import search sources and cleanup rules, and sync library data. This does not switch control of your services."),
            checkbox_row("check-row","I reviewed the preview and want to update Monarr.",acknowledged),
            el2("flex wrap",btn("btn","Discard preview",move ||{acknowledged.set(false);ctx.shadow_out.set(Value::Null);}),
                btn_dis_fn("btn primary","Import into Monarr",Box::new(move ||!acknowledged.get()||ctx.busy.get()||changes_locked(ctx,app)),"",
                    Box::new(move ||run_shadow(false))))
        ])),
        details_box("debug-raw","",text("Manage live modules"),vec![
            div_s("field-hint","Module changes take effect immediately. If you change them, preview the import again."),
            btn("btn sm","Open module settings",move ||app.open_modules(""))
        ])
    ]);
    let artifacts_card = el3(
        "card",
        card_head(
            "Configuration files",
            "Copy or download monarr.toml and docker-compose.monarr.yml",
            vec![btn_dyn(
                || "btn sm",
                move || {
                    s_field(&ctx.status_val.get(), &["session_id"]).is_empty() || ctx.busy.get()
                },
                || "Refresh files".to_string(),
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
                                    app.toast("ok", "Configuration files refreshed");
                                }
                                Err(e) => {
                                    let _ = ctx.action_err.try_set(Some(crate::api::fmt_pre(
                                        "Couldn’t refresh configuration files. ",
                                        &(e),
                                    )));
                                    app.toast("danger", e.to_string());
                                }
                            }
                        }),
                    );
                },
            )],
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
            el2(
                "stack",
                el2(
                    "flex wrap",
                    btn_dis("btn sm", "Copy".to_string(), is_empty, move || {
                        copy_to_clipboard(app, &c1, crate::api::fmt_pre("Copied ", &(fname)));
                    }),
                    btn_dis(
                        "btn sm",
                        crate::api::fmt_pre("Download ", &(fname)),
                        is_empty,
                        move || {
                            download_text_file(fname, mime, &c2);
                            app.toast("ok", crate::api::fmt_pre("Downloaded ", &(fname)));
                        },
                    ),
                ),
                el1(
                    "sensitive-text",
                    pre_code(if is_empty {
                        "No file was generated. Refresh files after scanning.".to_string()
                    } else {
                        content
                    }),
                ),
            )
        }),
    );

    el3(
        "stack",
        topo_card,
        shadow_card,
        details_box(
            "card",
            "ptr fw-600",
            text("Export configuration and proxy files"),
            vec![artifacts_card],
        ),
    )
}

fn credential_prompts(st: &Value) -> Vec<&Value> {
    // An empty list from the newer check supersedes the original scan.
    let mut seen = BTreeSet::new();
    st.pointer("/parity/unresolved_secrets")
        .and_then(Value::as_array)
        .or_else(|| {
            st.pointer("/discovery/unresolved_secrets")
                .and_then(Value::as_array)
        })
        .into_iter()
        .flatten()
        .filter(|row| {
            let key = s_field(row, &["vault_key"]);
            !key.is_empty() && seen.insert(key)
        })
        .collect()
}

fn step_secrets_parity(ctx: TxCtx, app: AppState) -> AnyView {
    let inputs = RwSignal::new(BTreeMap::<String, String>::new());
    let revealed = sig_set_str();
    let custom_key = sig_str("");
    let custom_val = sig_str("");
    let session = Memo::new(move |_| {
        ctx.status_val
            .with(|s| s_field(s, &["session_id"]).to_owned())
    });
    Effect::new(move |_| {
        let _ = session.get();
        inputs.set(BTreeMap::new());
        custom_val.set(String::new());
        custom_key.set(String::new());
        revealed.set(BTreeSet::new());
    });
    Effect::new(move |_| {
        if app.incognito.get() {
            revealed.set(BTreeSet::new());
        }
    });
    let disabled = move || ctx.busy.get() || changes_locked(ctx, app);
    let submit = move |custom: bool| {
        if untrack(disabled) {
            return;
        }
        let st = ctx.status_val.get_untracked();
        let mut items = Vec::new();
        if custom {
            let key = custom_key.get_untracked();
            let val = custom_val.get_untracked();
            if key.trim().is_empty() || val.trim().is_empty() {
                return;
            }
            items.push(json!({"key":key.trim(),"value":val.trim(),"label":key.trim()}));
            custom_key.set(String::new());
            custom_val.set(String::new());
        } else {
            let entered = inputs.get_untracked();
            for slot in credential_prompts(&st) {
                let k = s_field(slot, &["vault_key"]);
                if let Some(v) = entered.get(k).map(|v| v.trim()).filter(|v| !v.is_empty()) {
                    items.push(json!({"key":k,"value":v,"label":crate::api::sbuf!(s_field(slot,&["app_name"])," ",s_field(slot,&["field"]))}));
                }
            }
            if items.is_empty() {
                return;
            }
            inputs.set(BTreeMap::new());
        }
        revealed.set(BTreeSet::new());
        clear_reviews(ctx);
        ctx.action_err.set(None);
        ctx.busy.set(true);
        spawn_req_res(
            "POST",
            "/api/v1/transition/secrets".to_string(),
            Some(json!({"secrets":items,"reviewed_session_id":s_field(&st,&["session_id"])})),
            Box::new(move |res| {
                if ctx.busy.try_set(false).is_some() {
                    return;
                }
                match res {
                    Ok(_) => app.toast("ok", "Credentials saved. Monarr is refreshing the checks."),
                    Err(e) => {
                        ctx.action_err.set(Some(crate::api::fmt_pre(
                            "Couldn’t save all credentials. Review the Vault before retrying. ",
                            &e,
                        )));
                        app.toast("danger","Check the Vault before retrying. Some credentials may have been saved.");
                    }
                }
                refresh_tx_state(ctx, None);
            }),
        );
    };
    let secrets_card=el("card stack",vec![
        div_s("card-title","Credentials"),
        show_if(move || ctx.status_val.with(|s|s.get("vault_persistent").and_then(Value::as_bool)==Some(false)),||
            div_s("banner warn","The Vault key is temporary. Set MONARR_VAULT_KEY_FILE on the server to keep access after a restart.")),
        dyn_v(move || {
            let st=ctx.status_val.get();
            let prompts=credential_prompts(&st);
            if prompts.is_empty(){return div_s("field-hint","No missing credentials reported.");}
            let mut rows=vec![div_s("field-hint","Enter the missing values you have. Monarr encrypts them in the Vault and applies them to connected services immediately.")];
            for slot in prompts {
                let key=s_field(slot,&["vault_key"]).to_string();
                let field=s_field(slot,&["field"]).replace('_'," ");
                let label=crate::api::sbuf!(s_field(slot,&["app_name","app_kind"])," · ",field);
                rows.push(secret_slot_row(app,label,key,field,s_field(slot,&["reason"]).into(),inputs,revealed));
            }
            rows.push(el1("flex",btn_dis_fn("btn primary","Save entered credentials",Box::new(move || disabled()
                ||inputs.with(|m|m.values().all(|v|v.trim().is_empty()))),"",Box::new(move ||submit(false)))));
            fieldset_dis("migration-fields stack",Box::new(disabled),rows)
        }),
        details_box("debug-raw","",text("Add another credential by key"),vec![
            fieldset_dis("migration-fields stack mt-8",Box::new(disabled),vec![
                div_s("field-hint","Only use a migration key you know. Saving replaces the matching Vault credential and applies it immediately."),
                field_input("Vault key","clients.qbittorrent.password",custom_key),
                field_input_ty("Credential value","password","New value",custom_val),
                el1("flex",btn_dis_fn("btn","Save this credential",Box::new(move || disabled()
                    || custom_key.with(|v|v.trim().is_empty()) || custom_val.with(|v|v.trim().is_empty())),"",Box::new(move ||submit(true))))
            ])
        ])
    ]);
    let parity_card = el("card stack",vec![
        card_head("Check the import","Compare the library, search sources, transfers and access settings with the original apps.",vec![
            btn_dis_fn("btn sm","Run checks", Box::new(move ||disabled()|| !ctx.status_val.with(has_import)),"",Box::new(move || {
                if untrack(disabled)||!ctx.status_val.with_untracked(has_import){return;}
                clear_reviews(ctx);
                ctx.action_err.set(None);
                ctx.busy.set(true);
                spawn_req_res("POST","/api/v1/transition/parity".into(),Some(json!({})),Box::new(move |res| {
                    if ctx.busy.try_set(false).is_some(){return;}
                    if let Err(e)=res {
                        ctx.action_err.set(Some(crate::api::fmt_pre("Couldn’t run the checks. ",&e)));
                        app.toast("danger","Checks failed. Review the message at the top of Migration.");
                    }
                    refresh_tx_state(ctx,None);
                }));
            }))
        ]),
        dyn_v(move || {
            let st = ctx.status_val.get();
            if !has_import(&st){return el2("row wrap", text("Finish the import in step 2 before checking the results."),step_link(ctx,2,"Review import"));}
                let Some(parity) = st.get("parity").filter(|p| p.get("dimensions").is_some()) else {
                    return div_s("field-hint","Run checks to see which issues need attention before switching.");
                };
                let score = i_field(parity, &["overall_score"]).clamp(0, 100);
                let (rtone, rlbl, fcls) = match s_field(parity, &["readiness"]) {
                    "ready" => ("ok", "Checks passed", "progress-fill ok"),
                    "ready_with_warnings" => ("warn", "Review warnings", "progress-fill warn"),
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
                        el3("subbox stack", el2("row", strong_cls("fs-13", s_field(d, &["label"]).to_string()), status_badge(bcls, crate::api::sbuf!(blbl, " · ", ds, "%"))), crate::views::ops::progress_bar_aria(ds as f64, "progress-track", df, ds, 100, "Comparison score"), div_t(
                                    "field-hint sensitive-text",
                                    crate::api::sbuf!("Monarr ", i_field(d, &["monarr_count"]), " / Original ", i_field(d, &["upstream_count"]), " · ", s_field(d, &["detail"])),
                                ))
                    })
                    .collect();

                el(
                    "stack",
                    vec![
                        el2("subbox stack", el2("row", el3("flex wrap", div_t("fs-20 fw-700", crate::api::fmt_suf(&(score), "%")), status_badge(rtone, rlbl.to_string()), span_t(
                                                    "badge mono",
                                                    crate::api::sbuf!(pass_cnt, " Pass · ", warn_cnt, " Warn · ", fail_cnt, " Fail"),
                                                )), span_t(
                                            "field-hint",
                                            short_iso_time(s_field(parity, &["evaluated_at"])),
                                        )), crate::views::ops::progress_bar_aria(score as f64, "progress-track", fcls, score, 100, "Overall comparison score")),
                        bullet_banner("banner danger", "Resolve before switching", blockers),
                        bullet_banner("banner warn", "Review before switching", warnings),
                        details_box("subbox","ptr fw-600",text("Compare each area"),vec![el("auto-grid mt-8",dim_cards)]),
                    details_box("debug-raw","",text("App checks and comparison data"),vec![
                        structured(st.get("capabilities").cloned().unwrap_or(Value::Null),"No app checks.",true),
                        structured(parity.clone(),"No comparison data.",true)
                    ]),
                    el1("flex",step_link(ctx,4,"Preview switch or restore")),
                ])
        })]);
    el2("stack", secrets_card, parity_card)
}

fn render_cutover_summary(mut res: Value, ready: bool) -> AnyView {
    if let Some(object) = res.as_object_mut() {
        object.remove("stop_commands");
    }
    if res.is_null() {
        return empty();
    }
    let dry = b_field(&res, &["dry_run"]);
    let mut blockers = res
        .pointer("/writer_fence/verdict")
        .map(|v| str_list(v, "blockers"))
        .unwrap_or_default();
    if dry && !ready && blockers.is_empty() {
        blockers.push("Monarr couldn’t verify every selected service. Review the selection, run checks in step 3 and preview again.".to_string());
    }
    let warnings = str_list(&res, "warnings");
    let domains = str_list(&res, "domains")
        .iter()
        .map(|k| domain_label(k).to_string())
        .collect();
    let modules = str_list(&res, "enabled_modules");
    let transfer_mig = res.get("transfer_migration").filter(|v| !v.is_null());
    let banner = if dry {
        div_s("banner info", "Preview only. Your services are unchanged.")
    } else {
        div_s(
            "banner ok",
            "Switch applied. Verify which app controls each service before making other changes.",
        )
    };
    let mig_row = match transfer_mig {
        Some(tm) => {
            let err = s_field(tm, &["error"]);
            let skipped = s_field(tm, &["skipped"]);
            if !err.is_empty() {
                checklist_row(
                    "warn",
                    "Transfer Migration".to_string(),
                    "Some transfers could not be moved".to_string(),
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
                    "Transfers checked".to_string(),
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
            bullet_banner("banner danger", "Resolve before switching", blockers),
            bullet_banner("banner warn", "Review these changes", warnings),
            pill_strip(
                if dry {
                    "Planned services"
                } else {
                    "Live services"
                },
                domains,
                "badge",
            ),
            pill_strip(
                if dry {
                    "Modules to enable"
                } else {
                    "Enabled modules"
                },
                modules,
                "badge",
            ),
            mig_row,
            if dry || s_field(&res, &["snapshot_id"]).is_empty() {
                empty()
            } else {
                div_t(
                    "field-hint",
                    format!(
                        "Saved a restore point before the switch ({})",
                        short_id(s_field(&res, &["snapshot_id"]))
                    ),
                )
            },
            fallback_structured(res, "No switch details."),
        ],
    )
}

fn snapshot_label(raw: &str) -> &str {
    match raw {
        "pre-shadow" => "Before import",
        "pre-cutover" => "Before switch",
        "" => "Restore point",
        other => other,
    }
}

fn snapshot_options(st: &Value) -> Vec<(String, String)> {
    arr_field(st, &["snapshots"])
        .iter()
        .filter_map(|s| {
            let id = s_field(s, &["id"]);
            if id.is_empty() {
                return None;
            }
            Some((
                id.to_string(),
                crate::api::sbuf!(
                    snapshot_label(s_field(s, &["label"])),
                    " · ",
                    short_iso_time(s_field(s, &["created_at"])),
                    " (",
                    short_id(id),
                    ")"
                ),
            ))
        })
        .collect()
}

fn render_rollback_summary(res: Value, app: AppState) -> AnyView {
    if res.is_null() {
        return empty();
    }
    let dry = b_field(&res, &["dry_run"]);
    let restored = str_list(&res, "restored_modules");
    let restarts = arr_field(&res, &["restart_commands"]);
    let mut rows = vec![
        if dry {
            div_s(
                "banner info",
                "Preview only. No settings have been restored.",
            )
        } else {
            div_s(
                "banner ok",
                "Monarr restored its saved settings. Check your other apps and any running jobs.",
            )
        },
        div_t(
            "field-hint",
            crate::api::sbuf!(
                snapshot_label(s_field(&res, &["snapshot_label"])),
                " · ",
                short_id(s_field(&res, &["snapshot_id"]))
            ),
        ),
        pill_strip(
            if dry {
                "Modules to restore"
            } else {
                "Restored modules"
            },
            restored,
            "badge",
        ),
    ];
    if !restarts.is_empty() {
        rows.push(details_box("subbox","ptr fw-600",text("Review possible restarts for other apps"),vec![
            div_s("field-hint","Monarr does not run these commands. Check which app controls each service before restarting anything."),
            cmd_runbook_checklist(restarts,"start_command","Copy restart commands","Restart commands copied","No restart commands.",app)
        ]));
    }
    rows.push(fallback_structured(res, "No restore details."));
    el("stack", rows)
}

fn switch_controls(ctx: TxCtx, app: AppState) -> AnyView {
    let ack = sig_bool(false);
    let reviewed = RwSignal::new(Vec::<String>::new());
    let chosen = move || {
        ctx.selected_domains
            .with(|set| set.iter().cloned().collect::<Vec<_>>())
    };
    let ready = move || {
        let selection = chosen();
        ctx.status_val.with(has_import)
            && reviewed.with(|scope| {
                ctx.cutover_out.with(|out| {
                    crate::views::ops::transition_cutover_preview_ok(out, &selection, scope)
                })
            })
    };
    Effect::new(move |_| {
        let current = chosen();
        if reviewed.with_untracked(|scope| *scope != current) {
            ack.set(false);
            if ctx.cutover_out.with_untracked(|v| b_field(v, &["dry_run"])) {
                ctx.cutover_out.set(Value::Null);
            }
        }
    });
    let submit = move |preview: bool| {
        if ctx.busy.get_untracked()
            || !ctx.status_val.with_untracked(has_import)
            || (!preview
                && (!untrack(ready)
                    || !ack.get_untracked()
                    || untrack(|| changes_locked(ctx, app))))
        {
            return;
        }
        let services = untrack(chosen);
        if services.is_empty() {
            return;
        }
        let st = ctx.status_val.get_untracked();
        let compat = services.iter().any(|s| s == "compat_shims");
        let mut payload = json!({"domains":services.clone(),"dry_run":preview,"enable_compat_shims":compat,
            "reviewed_session_id":s_field(&st,&["session_id"])});
        if !preview {
            payload["generation"] = ctx.cutover_out.with_untracked(|o| {
                o.pointer("/writer_fence/next_generation")
                    .cloned()
                    .unwrap_or(Value::Null)
            });
            payload["reviewed_plan_digest"] = ctx.cutover_out.with_untracked(|o| {
                o.pointer("/writer_fence/plan_digest")
                    .cloned()
                    .unwrap_or(Value::Null)
            });
        }
        ack.set(false);
        clear_reviews(ctx);
        reviewed.set(Vec::new());
        ctx.busy.set(true);
        ctx.action_err.set(None);
        spawn_req_res(
            "POST",
            "/api/v1/transition/cutover".into(),
            Some(payload),
            Box::new(move |result| {
                if ctx.busy.try_set(false).is_some() {
                    return;
                }
                match result {
                    Ok(out) if preview => {
                        if services != untrack(chosen)
                            || !ctx.status_val.with_untracked(|s| current_revision(&st, s))
                        {
                            app.toast(
                                "warn",
                                "The migration changed. Preview the current selection again.",
                            );
                            return;
                        }
                        reviewed.set(services);
                        ctx.cutover_out.set(out);
                    }
                    Ok(out) => {
                        ctx.cutover_out.set(out);
                        app.toast("ok", "Monarr applied the switch.");
                        refresh_tx_state(ctx, Some(app));
                    }
                    Err(e) => {
                        ctx.action_err
                            .set(Some(crate::api::fmt_pre("Switch failed. ", &e)));
                        app.toast(
                            "danger",
                            "Couldn’t switch services. Review the message at the top of Migration.",
                        );
                        if !preview {
                            refresh_tx_state(ctx, None);
                        }
                    }
                }
            }),
        );
    };
    el("card stack",vec![
        div_s("card-title","Choose which services Monarr controls"),
        div_s("field-hint","Each choice covers the entire service, including every folder and category. Services already live must stay selected."),
        dyn_v(move ||{
            let st=ctx.status_val.get();
            let choices=available_domains(&st);
            if !has_import(&st) {return el2("subbox row wrap",text("Import the current scan before switching."),step_link(ctx,2,"Review import"));}
            if choices.is_empty(){return el2("subbox row wrap",text("No supported services to switch. Apps such as Plex and download clients must stay running."),step_link(ctx,1,"Review apps"));}
            let active=active_domains(&st);
            let mut parts=vec![];
            let external:BTreeSet<_>=arr_field(&st,&["capabilities"]).iter().filter(|c|s_field(c,&["disposition"])=="adapter")
                .map(|c|s_field(c,&["kind"]).to_string()).filter(|v|!v.is_empty()).collect();
            if !external.is_empty(){
                parts.push(pill_strip("Keep running separately",external.into_iter().collect(),"badge"));
            }
            if st.pointer("/parity/readiness").and_then(Value::as_str)==Some("blocked") {
                parts.push(el2("banner warn",text("Step 3 found issues. Preview the selected services to see what needs attention."),step_link(ctx,3,"Review checks")));
            }
            let compat=choices.contains("compat_shims");
            if choices.len()>2 {
                parts.push(el2("flex wrap",btn("btn xs","Select all",move ||ctx.selected_domains.set(ctx.status_val.with_untracked(available_domains))),
                    btn("btn xs",if active.is_empty(){"Clear selection"}else{"Keep only live services"},move ||ctx.selected_domains.set(ctx.status_val.with_untracked(active_domains)))));
            }
            let rows=choices.into_iter().map(|key|{let fixed=active.contains(&key);domain_checkbox(key,fixed,ctx.selected_domains)}).collect();
            parts.push(el("domain-grid",rows));
            if compat{
                parts.push(div_s("field-hint","API compatibility lets other apps keep using the Sonarr or Radarr interface through Monarr."));
            }
            fieldset_dis("migration-fields stack",Box::new(move ||ctx.busy.get()),parts)
        }),
        show_if(move ||ctx.status_val.with(|st|has_import(st)&&!available_domains(st).is_empty()),move ||el("stack",vec![
            el1("flex",btn_dis_fn("btn primary","Preview switch",Box::new(move || ctx.busy.get() || ctx.selected_domains.with(BTreeSet::is_empty)),"",Box::new(move ||submit(true)))),
            dyn_v(move ||render_cutover_summary(ctx.cutover_out.get(),ready())),
            show_if(move ||ready() && !changes_locked(ctx,app),move ||el("subbox stack",vec![
                strong_s("Switch control to Monarr?"),
                div_s("field-hint","Monarr will save a new restore point just before switching. Keep external download clients and media servers running."),
                checkbox_row("check-row","I reviewed the affected services and understand this changes live settings.",ack),
                el2("flex wrap",btn("btn","Discard preview",move ||{ack.set(false);ctx.cutover_out.set(Value::Null);}),
                btn_dis_fn("btn primary","Switch live services",Box::new(move ||!ack.get()||ctx.busy.get()),"",Box::new(move ||submit(false))))
            ]))
        ]))
    ])
}

fn restore_controls(ctx: TxCtx, app: AppState) -> AnyView {
    // Pin a concrete ID even when the user accepts the first option. A new
    // backup between preview and restore must not retarget the restore.
    let selected = sig_str("");
    let reviewed = sig_str("");
    let ack = sig_bool(false);
    Effect::new(move |_| {
        let options = ctx.status_val.with(snapshot_options);
        let id = selected.get_untracked();
        if !options.iter().any(|(key, _)| key == &id) {
            selected.set(
                options
                    .first()
                    .map(|(key, _)| key.to_string())
                    .unwrap_or_default(),
            );
        }
    });
    Effect::new(move |_| {
        if selected.get() != reviewed.get_untracked() {
            ack.set(false);
            if ctx
                .rollback_out
                .with_untracked(|v| b_field(v, &["dry_run"]))
            {
                ctx.rollback_out.set(Value::Null);
            }
        }
    });
    let ready = move || {
        crate::views::ops::transition_rollback_preview_ok(
            &ctx.rollback_out.get(),
            &selected.get(),
            &reviewed.get(),
        )
    };
    let submit = move |preview: bool| {
        if ctx.busy.get_untracked()
            || (!preview
                && (!untrack(ready)
                    || !ack.get_untracked()
                    || untrack(|| changes_locked(ctx, app))))
        {
            return;
        }
        let id = selected.get_untracked();
        let before = ctx.status_val.get_untracked();
        if !snapshot_options(&before).iter().any(|(k, _)| k == &id) {
            return;
        }
        ack.set(false);
        clear_reviews(ctx);
        reviewed.set(String::new());
        ctx.action_err.set(None);
        ctx.busy.set(true);
        spawn_req_res(
            "POST",
            "/api/v1/transition/rollback".into(),
            Some(json!({"dry_run":preview,"snapshot_id":id.clone()})),
            Box::new(move |result| {
                if ctx.busy.try_set(false).is_some() {
                    return;
                }
                match result {
                    Ok(out) if preview => {
                        if selected.get_untracked() != id
                            || !ctx
                                .status_val
                                .with_untracked(|s| current_revision(&before, s))
                            || !crate::views::ops::transition_rollback_preview_ok(&out, &id, &id)
                        {
                            app.toast(
                                "warn",
                                "The restore point changed. Select and preview it again.",
                            );
                            return;
                        }
                        reviewed.set(id);
                        ctx.rollback_out.set(out);
                    }
                    Ok(out) => {
                        ctx.rollback_out.set(out);
                        app.toast("ok", "Monarr settings restored.");
                        refresh_tx_state(ctx, Some(app));
                    }
                    Err(e) => {
                        ctx.action_err.set(Some(crate::api::fmt_pre(
                            "Couldn’t restore this snapshot. ",
                            &e,
                        )));
                        app.toast(
                            "danger",
                            "Restore failed. Check the message at the top of Migration.",
                        );
                        if !preview {
                            refresh_tx_state(ctx, None);
                        }
                    }
                }
            }),
        );
    };
    el("card stack",vec![
        div_s("card-title","Restore an earlier setup"),
        div_s("field-hint","Restore saved Monarr settings and affected database entries. This won’t restore old Vault credentials or restart other apps."),
        fieldset_dis("migration-fields stack",Box::new(move || ctx.busy.get()),vec![
            labelled_control("Restore point",select_ex("tx-rollback-snap","","Restore point",Box::new(move ||selected.get()),
                Box::new(move |s|selected.set(s)),Box::new(move ||ctx.status_val.with(snapshot_options)))),
            el1("flex",btn_dis_fn("btn","Preview restore",Box::new(move ||selected.with(String::is_empty)||ctx.busy.get()),"",Box::new(move ||submit(true))))
        ]),
        dyn_v(move ||render_rollback_summary(ctx.rollback_out.get(),app)),
        show_if(move ||ready()&&!changes_locked(ctx,app),move ||el("subbox stack",vec![
            strong_s("Restore this snapshot?"),
            div_s("field-hint","Changes since the selected restore point may be lost. Check running transfers and other services separately."),
            checkbox_row("check-row","I reviewed which settings will be replaced.",ack),
            el2("flex wrap",btn("btn","Discard preview",move ||{ack.set(false);ctx.rollback_out.set(Value::Null);}),
                btn_dis_fn("btn danger","Restore this snapshot",Box::new(move ||!ack.get()||ctx.busy.get()),"",Box::new(move ||submit(false))))
        ]))
    ])
}

fn step_cutover_rollback(ctx: TxCtx, app: AppState) -> AnyView {
    let restore = sig_bool(ctx.status_val.with_untracked(|s| {
        matches!(s_field(s, &["phase"]), "rolled_back" | "cut_over") || !has_import(s)
    }));
    let change_mode = move || {
        if ctx.busy.get_untracked() {
            return;
        }
        clear_reviews(ctx);
        restore.update(|v| *v = !*v);
    };
    el(
        "stack",
        vec![dyn_v(move || {
            if ctx
                .status_val
                .with_untracked(|s| snapshot_options(s).is_empty())
            {
                return el2(
                    "row wrap",
                    text("A restore point is created when you import."),
                    step_link(ctx, 2, "Review import"),
                );
            }
            if restore.get() {
                el2(
                    "stack",
                    el1(
                        "flex",
                        btn_dis_fn(
                            "btn",
                            "Switch services instead",
                            Box::new(move || ctx.busy.get()),
                            "",
                            Box::new(change_mode),
                        ),
                    ),
                    restore_controls(ctx, app),
                )
            } else {
                el2(
                    "stack",
                    switch_controls(ctx, app),
                    el1(
                        "flex",
                        btn_dis_fn(
                            "btn",
                            "Restore from a snapshot",
                            Box::new(move || ctx.busy.get()),
                            "",
                            Box::new(change_mode),
                        ),
                    ),
                )
            }
        })],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_recheck_replaces_stale_credential_requests_and_ignores_duplicate_prompts() {
        let mut st = json!({"discovery":{"unresolved_secrets":[{"vault_key":"first"},{"vault_key":"first"}]}});
        assert_eq!(credential_prompts(&st).len(), 1);
        st["parity"] = json!({"unresolved_secrets":[]});
        assert!(credential_prompts(&st).is_empty());
    }
    #[test]
    fn a_preview_cannot_authorize_an_import_for_another_scan_or_an_active_handoff() {
        let mut st = json!({"session_id":"first","phase":"discovered"});
        let preview = json!({"session_id":"first","dry_run":true,"shadow_config_patch":{},"plan_digest":"header"});
        assert!(shadow_ready(&st, &preview));
        st["phase"] = json!("cut_over");
        assert!(!shadow_ready(&st, &preview));
        assert!(!shadow_ready(
            &json!({"session_id":"other","phase":"discovered"}),
            &preview
        ));
    }
    #[test]
    fn offer_only_detected_candidates_and_keep_existing_live_services() {
        let mut st = json!({"cutover_domains_available":["tv","movies","plex","compat_shims","transfers"],"capabilities":[
            {"domain":"tv","disposition":"candidate"},{"domain":"plex","disposition":"adapter"},
            {"domain":"transfers","disposition":"adapter"}]});
        assert_eq!(
            available_domains(&st),
            BTreeSet::from(["compat_shims".into(), "tv".into()])
        );
        st["cutover_domains"] = json!(["movies"]);
        assert_eq!(
            infer_domains_from_status(&st),
            BTreeSet::from(["movies".into()])
        );
        assert!(available_domains(&st).contains("movies"));
        assert_eq!(
            next_step(
                &json!({"phase":"parity_verified","snapshots":[{"id":"1","label":"pre-shadow"}]})
            ),
            3
        );
        assert_eq!(
            next_step(&json!({"phase":"cutover_ready","discovery":{"apps":[{}]}})),
            2
        );
    }
}
