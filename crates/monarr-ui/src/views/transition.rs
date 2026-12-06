use crate::api::{
    api_get, api_post, arr_field, b_field, copy_to_clipboard, download_text_file, get_stored,
    i_field, s_field, set_stored, short_iso_time, url_encode,
};
use crate::shell::hydrate_shell;
use crate::state::AppState;
use crate::views::schedule::kit::*;
use leptos::prelude::*;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use wasm_bindgen_futures::spawn_local;

const STORE_SESSION_KEY: &str = "monarr_transition_session_id";

const APP_KINDS: [&str; 24] = [
    "sonarr",
    "radarr",
    "prowlarr",
    "jackett",
    "lidarr",
    "bazarr",
    "qbittorrent",
    "transmission",
    "sabnzbd",
    "nzbget",
    "plex",
    "jellyfin",
    "overseerr",
    "jellyseerr",
    "seerr",
    "autobrr",
    "cross_seed",
    "recyclarr",
    "readarr",
    "chaptarr",
    "whisparr",
    "kapowarr",
    "maintainerr",
    "tautulli",
];

const CUTOVER_DOMAINS: [(&str, &str); 13] = [
    ("tv", "TV Series (Sonarr)"),
    ("movies", "Movies (Radarr)"),
    ("music", "Music (Lidarr)"),
    ("books", "Books (Readarr/Chaptarr)"),
    ("subtitles", "Subtitles (Bazarr)"),
    ("indexers", "Indexers (Prowlarr/Jackett)"),
    ("racer", "IRC Racer (autobrr)"),
    ("cross_seed", "Cross-Seed"),
    ("requests", "Requests (Seerr)"),
    ("retention", "Retention (Maintainerr)"),
    ("transfers", "Download Clients & Guardian"),
    ("compat_shims", "*arr & qBit Compat Shims"),
    ("plex", "Plex Integration"),
];

#[derive(Clone, Copy)]
struct TxCtx {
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
    for a in st
        .get("discovery")
        .map(|d| arr_field(d, &["apps"]))
        .unwrap_or(&[])
    {
        let dom = match s_field(a, &["kind"]) {
            "sonarr" => {
                set.insert("compat_shims".to_string());
                "tv"
            }
            "radarr" => {
                set.insert("compat_shims".to_string());
                "movies"
            }
            "lidarr" => "music",
            "readarr" | "chaptarr" => "books",
            "bazarr" => "subtitles",
            "prowlarr" | "jackett" => "indexers",
            "autobrr" => "racer",
            "cross_seed" | "crossseed" => "cross_seed",
            "overseerr" | "jellyseerr" | "seerr" => "requests",
            "maintainerr" => "retention",
            "qbittorrent" | "transmission" => "transfers",
            "plex" => "plex",
            _ => continue,
        };
        set.insert(dom.to_string());
    }
    set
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

async fn refresh_tx_state(ctx: TxCtx, app: Option<AppState>) {
    if let Ok(v) = api_get("/api/v1/transition/status").await {
        apply_status_snapshot(ctx, v);
    }
    if let Ok(cfg) = api_get("/api/v1/config").await {
        ctx.live_cfg.set(cfg);
    }
    if let Some(a) = app {
        hydrate_shell(a);
        a.trigger_refresh();
    }
}

fn step_tab_btn(
    ctx: TxCtx,
    idx: u8,
    num: &'static str,
    title: &'static str,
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
    let num_lbl = if done {
        format!("{num} ✓")
    } else {
        num.to_string()
    };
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
            <span class="step-num">{num_lbl}</span>
            <span style="font-weight:600;font-size:13px;">{title}</span>
        </button>
    }
    .into_any()
}

fn progress_bar(fill_cls: &'static str, pct: i64) -> AnyView {
    view! {
        <div class="progress-track">
            <div class=fill_cls style=format!("width:{pct}%;")></div>
        </div>
    }
    .into_any()
}

fn secret_slot_row(
    label: String,
    vk: String,
    field: String,
    reason: String,
    secret_inputs: RwSignal<BTreeMap<String, String>>,
    revealed_keys: RwSignal<BTreeSet<String>>,
) -> AnyView {
    let id_for = format!("tx-s-{vk}");
    let id_in = id_for.clone();
    let placeholder = format!("Enter {field}...");
    let (v1, v2, v3, v4) = (vk.clone(), vk.clone(), vk.clone(), vk.clone());
    view! {
        <div class="subbox stack">
            <div class="row">
                <label class="field-label sensitive-text" for=id_for>{label}</label>
                <span class="badge mono">{vk}</span>
            </div>
            <div class="flex">
                <input
                    id=id_in
                    type=move || if revealed_keys.get().contains(&v1) { "text" } else { "password" }
                    autocomplete="off"
                    style="flex:1;min-width:0;"
                    placeholder=placeholder
                    prop:value=move || secret_inputs.get().get(&v2).cloned().unwrap_or_default()
                    on:input=move |ev| {
                        let val = event_target_value(&ev);
                        let k = v3.clone();
                        secret_inputs.update(|m| { m.insert(k, val); });
                    }
                />
                {btn("btn sm", "Reveal", move || {
                    let k = v4.clone();
                    revealed_keys.update(|s| { if !s.remove(&k) { s.insert(k); } });
                })}
            </div>
            <div class="field-hint sensitive-text">{reason}</div>
        </div>
    }
    .into_any()
}

fn domain_checkbox(
    dk: &'static str,
    dl: &'static str,
    selected_domains: RwSignal<BTreeSet<String>>,
) -> AnyView {
    view! {
        <label class="subbox check-row">
            <input
                type="checkbox"
                prop:checked=move || selected_domains.get().contains(dk)
                on:change=move |ev| {
                    let on = event_target_checked(&ev);
                    selected_domains.update(|s| {
                        if on {
                            s.insert(dk.to_string());
                        } else {
                            s.remove(dk);
                        }
                    });
                }
            />
            <span>{dl}</span>
        </label>
    }
    .into_any()
}

fn copy_cmd_panel(
    res: Value,
    arr_key: &'static str,
    cmd_key: &'static str,
    btn_label: &'static str,
    toast_msg: &'static str,
    empty_hint: &'static str,
    app: AppState,
) -> AnyView {
    let joined = arr_field(&res, &[arr_key])
        .iter()
        .filter_map(|x| x.get(cmd_key).and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n");
    let btn_cls = if joined.is_empty() { "hidden" } else { "btn sm" };
    el(
        "stack",
        vec![
            btn(btn_cls, btn_label, move || {
                copy_to_clipboard(&joined);
                app.toast("ok", toast_msg);
            }),
            structured(res, empty_hint, true),
        ],
    )
}

#[component]
pub fn TransitionWorkspace() -> impl IntoView {
    let app = expect_context::<AppState>();
    let ctx = TxCtx {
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
    };

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        spawn_local(async move {
            refresh_tx_state(ctx, None).await;
        });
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
                                    div_t("card-title", "Zero-Config Transition Studio".to_string()),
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
                                            format!("{vc} Vault")
                                        } else {
                                            format!(
                                                "Session {} · {vc} Vault",
                                                &shown[..shown.len().min(8)]
                                            )
                                        };
                                        vec![
                                            status_badge(tone, lbl.to_string()),
                                            span_t("badge mono sensitive-text", meta),
                                        ]
                                        .into_any()
                                    }),
                                ],
                            ),
                            div_t(
                                "card-sub",
                                "Discover *arr/downloaders/Plex, verify hardlinks & Shadow Sync, seal Vault secrets & parity score, then cut over or roll back.".to_string(),
                            ),
                        ],
                    ),
                    btn_busy("btn sm", "Refresh", ctx.busy, move || {
                        spawn_local(async move {
                            refresh_tx_state(ctx, None).await;
                        });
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
                        text(" — discovery and dry-run previews work; live apply requires unlocking mutations."),
                    ],
                )],
            ),
            view! {
                <div class="stepper-rail" role="tablist" aria-label="Transition Steps">
                    {dyn_v(move || {
                        let st = ctx.status_val.get();
                        let phase = s_field(&st, &["phase"]);
                        let cur = ctx.active_step.get();
                        let tabs: Vec<AnyView> = [
                            (1u8, "Step 1", "Discover Stack", st.get("discovery").is_some_and(Value::is_object)),
                            (2u8, "Step 2", "Topology, Plan & Shadow", matches!(phase, "shadow_synced" | "parity_verified" | "cutover_ready" | "cut_over")),
                            (3u8, "Step 3", "Secrets & Parity", matches!(phase, "cutover_ready" | "cut_over") || st.get("parity").is_some_and(|p| p.get("overall_score").is_some())),
                            (4u8, "Step 4", "Cutover & Rollback", phase == "cut_over"),
                        ]
                        .into_iter()
                        .map(|(idx, num, title, done)| step_tab_btn(ctx, idx, num, title, cur == idx, done))
                        .collect();
                        tabs.into_any()
                    })}
                </div>
            }
            .into_any(),
        ],
    );

    let step_body = dyn_v(move || match ctx.active_step.get() {
        1 => step_discover(ctx, app),
        2 => step_topology_shadow(ctx, app),
        3 => step_secrets_parity(ctx, app),
        _ => step_cutover_rollback(ctx, app),
    });

    el("page-wrap", vec![header_card, step_body])
}

fn step_discover(ctx: TxCtx, app: AppState) -> AnyView {
    let probe_localhost = RwSignal::new(true);
    let use_default_paths = RwSignal::new(true);
    let custom_docker = RwSignal::new(false);
    let docker_target = RwSignal::new("/var/run/docker.sock".to_string());
    let search_roots = RwSignal::new(String::new());
    let compose_files = RwSignal::new(String::new());
    let remote_kind = RwSignal::new("sonarr".to_string());
    let remote_url = RwSignal::new(String::new());
    let remote_apps = RwSignal::new(Vec::<(String, String)>::new());

    let run_discover = move || {
        if ctx.busy.get_untracked() {
            return;
        }
        ctx.busy.set(true);
        let mut req = json!({
            "probe_localhost": probe_localhost.get_untracked(),
            "use_default_paths": use_default_paths.get_untracked(),
            "search_roots": parse_path_list(&search_roots.get_untracked()),
            "compose_files": parse_path_list(&compose_files.get_untracked()),
            "remote_apps": remote_apps.get_untracked().into_iter().map(|(k, u)| json!({ "kind": k, "url": u })).collect::<Vec<_>>(),
        });
        if custom_docker.get_untracked() {
            let dt = docker_target.get_untracked();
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
        spawn_local(async move {
            let res = api_post("/api/v1/transition/discover", req).await;
            ctx.busy.set(false);
            match res {
                Ok(v) => {
                    let apps_cnt = v
                        .get("discovery")
                        .map(|d| arr_field(d, &["apps"]).len())
                        .unwrap_or(0);
                    app.toast(
                        "ok",
                        format!(
                            "Discovered {apps_cnt} app(s); sealed {} secret(s)",
                            v.get("discovery")
                                .map(|d| i_field(d, &["secrets_sealed_count"]))
                                .unwrap_or(0)
                        ),
                    );
                    ctx.step_picked.set(true);
                    if let Ok(full) = api_get("/api/v1/transition/status").await {
                        apply_status_snapshot(ctx, full);
                    } else {
                        apply_status_snapshot(ctx, v);
                    }
                }
                Err(e) => app.toast("danger", format!("Discovery failed: {e}")),
            }
        });
    };

    let app_opts: Vec<(String, String)> = APP_KINDS
        .into_iter()
        .map(|k| (k.to_string(), k.to_string()))
        .collect();

    let scan_card = el(
        "card",
        vec![
            card_head(
                "1. Discover Existing Media Stack",
                "Read-only scan of Docker, Compose/Unraid templates, local appdata, and remote *arr URLs",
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
            el(
                "flex wrap",
                vec![
                    checkbox_row("check-row", "Probe localhost ports", probe_localhost),
                    checkbox_row(
                        "check-row",
                        "Scan default appdata & Docker socket",
                        use_default_paths,
                    ),
                    checkbox_row("check-row", "Custom Docker socket / host", custom_docker),
                ],
            ),
            el(
                "two-col",
                vec![
                    field_input(
                        "Custom Scan Roots",
                        "/mnt/user/appdata, /opt/arr",
                        search_roots,
                    ),
                    field_input(
                        "Compose Files (optional)",
                        "/srv/media/docker-compose.yml",
                        compose_files,
                    ),
                ],
            ),
            el_cls_dyn(
                move || if custom_docker.get() { "field" } else { "hidden" },
                vec![
                    view! { <label class="field-label">"Docker Socket / Host URL"</label> }
                        .into_any(),
                    input_sig(
                        "text",
                        "",
                        "",
                        "/var/run/docker.sock or tcp://127.0.0.1:2375",
                        docker_target,
                    ),
                ],
            ),
            el(
                "subbox stack",
                vec![
                    el(
                        "flex wrap",
                        vec![
                            select_sig("", "", app_opts, remote_kind),
                            input_sig(
                                "url",
                                "",
                                "flex:1;min-width:190px;",
                                "Remote app URL (http://192.168.1.50:8989)",
                                remote_url,
                            ),
                            btn("btn sm", "+ Add Remote", move || {
                                let u = remote_url.get_untracked().trim().to_string();
                                if u.is_empty() {
                                    return;
                                }
                                remote_apps.update(|l| l.push((remote_kind.get_untracked(), u)));
                                remote_url.set(String::new());
                            }),
                        ],
                    ),
                    el(
                        "chip-bar",
                        vec![dyn_v(move || {
                            let chips: Vec<AnyView> = remote_apps
                                .get()
                                .into_iter()
                                .enumerate()
                                .map(|(idx, (k, u))| {
                                    btn_s("chip sensitive-text", format!("{k} · {u} ×"), move || {
                                        remote_apps.update(|l| {
                                            if idx < l.len() {
                                                l.remove(idx);
                                            }
                                        });
                                    })
                                })
                                .collect();
                            chips.into_any()
                        })],
                    ),
                ],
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
        let eco = disc.get("ecosystem").cloned().unwrap_or(Value::Null);
        let unres = arr_field(disc, &["unresolved_secrets"]).len();
        let warns = str_list(disc, "warnings").join(" · ");
        let notifs = arr_field(&eco, &["notifications"])
            .iter()
            .map(|n| {
                format!(
                    "{} ({})",
                    s_field(n, &["name"]),
                    s_field(n, &["implementation"])
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        let stats = vec![
            ("Apps", apps.len().to_string(), "kv-val mono"),
            (
                "Docker",
                if b_field(disc, &["docker_available"]) {
                    "Connected"
                } else {
                    "Not Detected"
                }
                .to_string(),
                "kv-val mono",
            ),
            (
                "Sealed / Missing",
                format!("{} / {unres}", i_field(disc, &["secrets_sealed_count"])),
                "kv-val mono",
            ),
            (
                "Catalog Est.",
                i_field(&eco, &["estimated_catalog_items"]).to_string(),
                "kv-val mono",
            ),
            (
                "Profiles / CFs",
                format!(
                    "{} / {}",
                    i_field(&eco, &["quality_profile_count"]),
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
                format!(
                    "{} / {} / {}",
                    arr_field(&eco, &["download_clients"]).len(),
                    arr_field(&eco, &["usenet_servers"]).len(),
                    arr_field(&eco, &["irc_networks"]).len()
                ),
                "kv-val mono",
            ),
            (
                "Retention / Notifs",
                format!(
                    "{} / {}",
                    arr_field(&eco, &["retention_rules"]).len(),
                    arr_field(&eco, &["notifications"]).len()
                ),
                "kv-val mono",
            ),
        ];
        let warns_cls = if warns.is_empty() {
            "hidden"
        } else {
            "banner warn"
        };
        let app_cards: Vec<AnyView> = apps
            .into_iter()
            .map(|a| {
                let reach = b_field(&a, &["reachable"]);
                let albl = match a
                    .get("auth_status")
                    .map(|x| s_field(x, &["status"]))
                    .unwrap_or("")
                {
                    "harvested_from_config" | "harvested_from_db" => "Sealed",
                    "no_auth_required" => "No Auth",
                    "needs_manual_secret" => "Needs Secret",
                    _ => "Unknown",
                };
                let sub = {
                    let u = s_field(&a, &["url"]);
                    let p = i_field(&a, &["port"]);
                    if !u.is_empty() {
                        u.to_string()
                    } else if p > 0 {
                        format!("Port {p}")
                    } else {
                        s_field(&a, &["config_dir"]).to_string()
                    }
                };
                let fam = s_field(&a, &["family"]).replace('_', " ");
                let auth_cls = if albl == "Sealed" {
                    "badge ok"
                } else if albl == "Needs Secret" {
                    "badge warn"
                } else {
                    "badge info"
                };
                el(
                    "subbox stack",
                    vec![
                        el(
                            "row",
                            vec![
                                div_ts(
                                    "trunc sensitive-text",
                                    "font-weight:600;",
                                    format!(
                                        "{} ({})",
                                        s_field(&a, &["name"]),
                                        s_field(&a, &["kind"])
                                    ),
                                ),
                                span_t(
                                    if reach { "badge ok" } else { "badge warn" },
                                    if reach { "Reachable" } else { "Offline" }.to_string(),
                                ),
                            ],
                        ),
                        div_t(
                            "field-hint mono trunc sensitive-text",
                            format!("{fam} · {sub}"),
                        ),
                        el(
                            "flex wrap",
                            vec![
                                span_t(auth_cls, albl.to_string()),
                                span_t(
                                    "badge mono",
                                    format!("{} slot(s)", arr_field(&a, &["vault_slots"]).len()),
                                ),
                            ],
                        ),
                    ],
                )
            })
            .collect();
        el(
            "card",
            vec![
                card_head(
                    "Discovered Stack & Ecosystem",
                    "",
                    vec![btn(
                        "btn sm primary",
                        "Continue to Topology, Plan & Shadow →",
                        move || {
                            ctx.step_picked.set(true);
                            ctx.active_step.set(2);
                        },
                    )],
                ),
                el(warns_cls, vec![span_t("sensitive-text", warns)]),
                kv_grid(stats),
                el("auto-grid", app_cards),
                div_t(
                    "field-hint sensitive-text",
                    if notifs.is_empty() {
                        String::new()
                    } else {
                        format!("Notifications: {notifs}")
                    },
                ),
            ],
        )
    });

    el("stack", vec![scan_card, result_panel])
}

fn step_topology_shadow(ctx: TxCtx, app: AppState) -> AnyView {
    let art_tab = RwSignal::new("monarr_toml".to_string());

    let run_shadow = move |dry_run: bool| {
        if ctx.busy.get_untracked() {
            return;
        }
        ctx.busy.set(true);
        // Never send arbitrary write_config_path from browser UI.
        spawn_local(async move {
            let res = api_post("/api/v1/transition/shadow", json!({ "dry_run": dry_run })).await;
            ctx.busy.set(false);
            match res {
                Ok(v) => {
                    ctx.shadow_out.set(v.clone());
                    if dry_run {
                        app.toast("info", "Shadow Sync dry-run preview generated");
                    } else {
                        app.toast(
                            "ok",
                            format!(
                                "Shadow Sync complete ({} indexers, {} retention rules)",
                                i_field(&v, &["native_indexers_upserted"]),
                                i_field(&v, &["retention_rules_imported"])
                            ),
                        );
                        refresh_tx_state(ctx, Some(app)).await;
                    }
                }
                Err(e) => app.toast("danger", format!("Shadow Sync failed: {e}")),
            }
        });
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
        let vol_flags = str_list(topo, "docker_volume_flags").join("\n");
        let issues = arr_field(topo, &["path_issues"])
            .iter()
            .map(|pi| {
                format!(
                    "{} — {}",
                    s_field(pi, &["issue"]),
                    s_field(pi, &["fix_hint"])
                )
            })
            .collect::<Vec<_>>()
            .join(" · ");
        let whitelists = arr_field(topo, &["whitelist_checks"])
            .iter()
            .map(|w| s_field(w, &["reason"]))
            .collect::<Vec<_>>()
            .join(" · ");
        let vol_cls = if vol_flags.is_empty() {
            "hidden"
        } else {
            "btn sm"
        };
        let iss_cls = if issues.is_empty() {
            "hidden"
        } else {
            "banner warn"
        };
        let wl_cls = if whitelists.is_empty() {
            "hidden"
        } else {
            "banner info"
        };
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
                el(
                    "subbox row",
                    vec![
                        span_t(
                            "mono sensitive-text",
                            format!(
                                "{} ({}) : {} -> {}",
                                s_field(&rm, &["source_app_id"]),
                                s_field(&rm, &["host"]),
                                s_field(&rm, &["remote_path"]),
                                s_field(&rm, &["local_path"])
                            ),
                        ),
                        span_t("badge", "RemotePathMapping".to_string()),
                    ],
                )
            })
            .collect();
        let hl_rows: Vec<AnyView> = hardlinks
            .into_iter()
            .map(|hl| {
                let (bcls, blbl) = match s_field(&hl, &["status"]) {
                    "verified_same_fs" => ("badge ok", "Same-FS Hardlink"),
                    "cross_filesystem_copy" => ("badge warn", "Cross-FS Copy"),
                    _ => ("badge danger", "Unreachable"),
                };
                el(
                    "subbox row",
                    vec![
                        el_s(
                            "",
                            "min-width:0;",
                            vec![
                                div_ts(
                                    "mono sensitive-text",
                                    "font-size:12.5px;",
                                    format!(
                                        "[{}] {} -> {}",
                                        s_field(&hl, &["domain"]),
                                        s_field(&hl, &["download_path"]),
                                        s_field(&hl, &["library_path"])
                                    ),
                                ),
                                div_t(
                                    "field-hint sensitive-text",
                                    s_field(&hl, &["fix_hint"]).to_string(),
                                ),
                            ],
                        ),
                        span_t(bcls, blbl.to_string()),
                    ],
                )
            })
            .collect();
        el(
            "card",
            vec![
                card_head(
                    "2A. Media Roots, RemotePathMappings & Hardlink Proof",
                    "Verify atomic same-FS hardlinks and strict-whitelist tracker pinning",
                    vec![btn(vol_cls, "Copy Volume Flags", move || {
                        copy_to_clipboard(&vol_flags);
                        app.toast("ok", "Copied volume flags");
                    })],
                ),
                kv_grid(roots),
                el("stack", rm_rows),
                el(iss_cls, vec![span_t("sensitive-text", issues)]),
                el("stack", hl_rows),
                el(wl_cls, vec![span_t("sensitive-text", whitelists)]),
            ],
        )
    });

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
                        move || run_shadow(false),
                    ),
                ],
            ),
            el(
                "flex wrap",
                vec![dyn_v(move || {
                    let st = ctx.status_val.get();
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
                            let on = live_mods
                                .iter()
                                .find(|m| s_field(m, &["id", "name"]) == id)
                                .is_some_and(|m| b_field(m, &["running", "enabled"]));
                            let lbl = if rec.contains(&id) {
                                format!("{id} ★")
                            } else {
                                id.clone()
                            };
                            btn_s(if on { "chip active" } else { "chip" }, lbl, move || {
                                let m = id.clone();
                                let next = !on;
                                spawn_local(async move {
                                    match api_post(
                                        &format!("/api/v1/modules/{}/toggle", url_encode(&m)),
                                        json!({ "enabled": next }),
                                    )
                                    .await
                                    {
                                        Ok(_) => {
                                            hydrate_shell(app);
                                            app.toast("ok", format!("Module {m} updated"));
                                        }
                                        Err(e) => app.toast("danger", e.to_string()),
                                    }
                                });
                            })
                        })
                        .collect();
                    chips.into_any()
                })],
            ),
            dyn_v(move || {
                structured(
                    ctx.shadow_out.get(),
                    "Run Dry-Run Preview or Shadow Sync above.",
                    true,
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
                            ctx.busy.set(true);
                            spawn_local(async move {
                                let res = api_get("/api/v1/transition/artifacts").await;
                                ctx.busy.set(false);
                                match res {
                                    Ok(v) => {
                                        ctx.artifacts_val.set(v);
                                        app.toast("ok", "Artifacts refreshed");
                                    }
                                    Err(e) => app.toast("danger", e.to_string()),
                                }
                            });
                        },
                    ),
                    btn("btn sm primary", "Continue to Secrets & Parity →", move || {
                        ctx.step_picked.set(true);
                        ctx.active_step.set(3);
                    }),
                ],
            ),
            segmented(
                vec![
                    ("monarr_toml", "monarr.toml"),
                    ("docker_compose_yml", "docker-compose.monarr.yml"),
                    ("caddy_snippet", "Caddy"),
                    ("nginx_snippet", "Nginx"),
                    ("traefik_snippet", "Traefik"),
                    ("runbooks", "Runbooks"),
                ],
                art_tab,
            ),
            dyn_v(move || {
                let tab = art_tab.get();
                let st = ctx.status_val.get();
                let art = if ctx.artifacts_val.get().is_object() {
                    ctx.artifacts_val.get()
                } else {
                    st.pointer("/plan/artifacts").cloned().unwrap_or(Value::Null)
                };
                if tab == "runbooks" {
                    let stops = arr_field(&art, &["stop_commands"]).to_vec();
                    let joined = stops
                        .iter()
                        .filter_map(|x| x.get("stop_command").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("\n");
                    let btn_cls = if joined.is_empty() { "hidden" } else { "btn sm" };
                    return el(
                        "stack",
                        vec![
                            btn(btn_cls, "Copy Stop Commands", move || {
                                copy_to_clipboard(&joined);
                                app.toast("ok", "Copied stop commands");
                            }),
                            structured(
                                art.get("stop_commands").cloned().unwrap_or(Value::Null),
                                "No runbooks yet.",
                                true,
                            ),
                        ],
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
                                    copy_to_clipboard(&c1);
                                    app.toast("ok", format!("Copied {fname}"));
                                }),
                                btn_dis(
                                    "btn sm",
                                    format!("Download {fname}"),
                                    is_empty,
                                    move || {
                                        download_text_file(fname, mime, &c2);
                                        app.toast("ok", format!("Downloaded {fname}"));
                                    },
                                ),
                            ],
                        ),
                        pre_code(if is_empty {
                            "Run Step 1 (Discover) to generate artifacts.".to_string()
                        } else {
                            content
                        }),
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
                        "label": format!("{} {}", s_field(p, &["app_name"]), s_field(p, &["field"]))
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
        spawn_local(async move {
            match api_post("/api/v1/transition/secrets", json!({ "secrets": items })).await {
                Ok(v) => {
                    seal_summary.set(v.clone());
                    app.toast(
                        "ok",
                        format!(
                            "Sealed {} secret(s) in Vault",
                            i_field(&v, &["sealed_count"])
                        ),
                    );
                    let _ = api_post("/api/v1/transition/parity", json!({})).await;
                    refresh_tx_state(ctx, None).await;
                }
                Err(e) => app.toast("danger", format!("Secret intake failed: {e}")),
            }
            ctx.busy.set(false);
        });
    };

    let custom_secret_input = view! {
        <input
            type=move || if revealed_keys.get().contains("__custom") { "text" } else { "password" }
            autocomplete="off"
            style="flex:1;min-width:170px;"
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
                let unres = st
                    .get("parity")
                    .map(|p| arr_field(p, &["unresolved_secrets"]).to_vec())
                    .filter(|a| !a.is_empty())
                    .or_else(|| {
                        st.get("discovery")
                            .map(|d| arr_field(d, &["unresolved_secrets"]).to_vec())
                    })
                    .unwrap_or_default();
                if unres.is_empty() {
                    return el(
                        "banner ok",
                        vec![span_t(
                            "",
                            "All required discovered credential slots are sealed in Vault."
                                .to_string(),
                        )],
                    );
                }
                let rows: Vec<AnyView> = unres
                    .into_iter()
                    .map(|slot| {
                        let vk = s_field(&slot, &["vault_key"]).to_string();
                        let field = s_field(&slot, &["field"]).to_string();
                        let label = format!("{} ({field})", s_field(&slot, &["app_name"]));
                        let reason = s_field(&slot, &["reason"]).to_string();
                        secret_slot_row(label, vk, field, reason, secret_inputs, revealed_keys)
                    })
                    .collect();
                el("stack", rows)
            }),
            el(
                "subbox flex wrap",
                vec![
                    input_sig(
                        "text",
                        "mono",
                        "flex:1;min-width:170px;",
                        "Custom slot (e.g. clients.qbittorrent.password)",
                        custom_key,
                    ),
                    custom_secret_input,
                    btn("btn sm", "Reveal", move || {
                        revealed_keys.update(|s| {
                            if !s.remove("__custom") {
                                s.insert("__custom".to_string());
                            }
                        });
                    }),
                ],
            ),
            el_cls_dyn(
                move || {
                    if seal_summary.get().is_null() {
                        "hidden"
                    } else {
                        "banner ok"
                    }
                },
                vec![dyn_v(move || {
                    let s = seal_summary.get();
                    span_t(
                        "",
                        format!(
                            "Sealed {} secret(s): {}",
                            i_field(&s, &["sealed_count"]),
                            arr_field(&s, &["sealed"])
                                .iter()
                                .map(|it| {
                                    format!("{}={}", s_field(it, &["key"]), s_field(it, &["hint"]))
                                })
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                    )
                })],
            ),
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
                        ctx.busy.set(true);
                        spawn_local(async move {
                            let res = api_post("/api/v1/transition/parity", json!({})).await;
                            ctx.busy.set(false);
                            match res {
                                Ok(v) => {
                                    app.toast(
                                        "ok",
                                        format!(
                                            "Parity evaluated: {}%",
                                            v.get("parity")
                                                .map(|p| i_field(p, &["overall_score"]))
                                                .unwrap_or(0)
                                        ),
                                    );
                                    refresh_tx_state(ctx, None).await;
                                }
                                Err(e) => app.toast("danger", format!("Parity failed: {e}")),
                            }
                        });
                    }),
                    btn("btn sm primary", "Continue to Cutover & Rollback →", move || {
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
                let blockers = str_list(parity, "blockers").join(" · ");
                let blk_cls = if blockers.is_empty() {
                    "hidden"
                } else {
                    "banner danger"
                };
                let warnings = str_list(parity, "warnings").join(" · ");
                let wrn_cls = if warnings.is_empty() {
                    "hidden"
                } else {
                    "banner warn"
                };
                let dim_cards: Vec<AnyView> = arr_field(parity, &["dimensions"])
                    .iter()
                    .map(|d| {
                        let ds = i_field(d, &["score"]).clamp(0, 100);
                        let (bcls, blbl, df) = match s_field(d, &["badge"]) {
                            "pass" => ("badge ok", "Pass", "progress-fill ok"),
                            "warn" => ("badge warn", "Warn", "progress-fill warn"),
                            _ => ("badge danger", "Fail", "progress-fill danger"),
                        };
                        el(
                            "subbox stack",
                            vec![
                                el(
                                    "row",
                                    vec![
                                        strong_s(
                                            "font-size:13px;",
                                            s_field(d, &["label"]).to_string(),
                                        ),
                                        span_t(bcls, format!("{blbl} · {ds}%")),
                                    ],
                                ),
                                progress_bar(df, ds),
                                div_t(
                                    "field-hint",
                                    format!(
                                        "Monarr {} / Upstream {} · {}",
                                        i_field(d, &["monarr_count"]),
                                        i_field(d, &["upstream_count"]),
                                        s_field(d, &["detail"])
                                    ),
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
                                                div_ts(
                                                    "",
                                                    "font-size:20px;font-weight:700;",
                                                    format!("{score}%"),
                                                ),
                                                status_badge(rtone, rlbl.to_string()),
                                            ],
                                        ),
                                        span_t(
                                            "field-hint",
                                            short_iso_time(s_field(parity, &["evaluated_at"])),
                                        ),
                                    ],
                                ),
                                progress_bar(fcls, score),
                            ],
                        ),
                        el(blk_cls, vec![span_t("", blockers)]),
                        el(wrn_cls, vec![span_t("", warnings)]),
                        el("auto-grid", dim_cards),
                    ],
                )
            }),
        ],
    );

    el("stack", vec![secrets_card, parity_card])
}

fn step_cutover_rollback(ctx: TxCtx, app: AppState) -> AnyView {
    let enable_compat_shims = RwSignal::new(true);
    let migrate_transfers = RwSignal::new(false);
    let cutover_gate = RwSignal::new(false);
    let cutover_ack = RwSignal::new(false);
    let selected_snapshot = RwSignal::new(String::new());
    let rollback_gate = RwSignal::new(false);
    let rollback_ack = RwSignal::new(false);

    let run_cutover = move |dry_run: bool| {
        if ctx.busy.get_untracked() {
            return;
        }
        ctx.busy.set(true);
        let payload = json!({
            "domains": ctx.selected_domains.get_untracked().into_iter().collect::<Vec<_>>(),
            "enable_compat_shims": enable_compat_shims.get_untracked(),
            "migrate_non_whitelist_transfers": migrate_transfers.get_untracked(),
            "dry_run": dry_run,
        });
        spawn_local(async move {
            let res = api_post("/api/v1/transition/cutover", payload).await;
            ctx.busy.set(false);
            match res {
                Ok(v) => {
                    ctx.cutover_out.set(v.clone());
                    cutover_gate.set(false);
                    cutover_ack.set(false);
                    if dry_run {
                        app.toast("info", "Cutover dry-run preview ready");
                    } else {
                        app.toast(
                            "ok",
                            format!(
                                "Live cutover applied ({} module(s))",
                                arr_field(&v, &["enabled_modules"]).len()
                            ),
                        );
                        refresh_tx_state(ctx, Some(app)).await;
                    }
                }
                Err(e) => app.toast("danger", format!("Cutover failed: {e}")),
            }
        });
    };

    let run_rollback = move |dry_run: bool| {
        if ctx.busy.get_untracked() {
            return;
        }
        ctx.busy.set(true);
        let sid = selected_snapshot.get_untracked();
        let mut payload = json!({ "dry_run": dry_run });
        if !sid.trim().is_empty() {
            payload["snapshot_id"] = json!(sid.trim());
        }
        spawn_local(async move {
            let res = api_post("/api/v1/transition/rollback", payload).await;
            ctx.busy.set(false);
            match res {
                Ok(v) => {
                    ctx.rollback_out.set(v.clone());
                    rollback_gate.set(false);
                    rollback_ack.set(false);
                    if dry_run {
                        app.toast("info", "Rollback dry-run preview ready");
                    } else {
                        app.toast("ok", "Rolled back to safe shadow snapshot");
                        refresh_tx_state(ctx, Some(app)).await;
                    }
                }
                Err(e) => app.toast("danger", format!("Rollback failed: {e}")),
            }
        });
    };

    let domain_boxes: Vec<AnyView> = CUTOVER_DOMAINS
        .into_iter()
        .map(|(dk, dl)| domain_checkbox(dk, dl, ctx.selected_domains))
        .collect();

    let cutover_card = el(
        "card",
        vec![
            card_head(
                "4A. Progressive Per-Domain Cutover",
                "Promote selected domains to live automation & compat shims",
                vec![
                    btn_busy("btn sm", "Dry-Run Cutover", ctx.busy, move || {
                        run_cutover(true)
                    }),
                    btn_busy(
                        "btn sm primary",
                        "Apply Live Cutover...",
                        ctx.busy,
                        move || {
                            cutover_ack.set(false);
                            cutover_gate.update(|v| *v = !*v);
                        },
                    ),
                ],
            ),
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
                        format!(
                            "Live Compat Shims — /sonarr: {} · /radarr: {} · /qbit: {}",
                            if b_field(&web, &["enable_sonarr_compat"]) {
                                "Active"
                            } else {
                                "Off"
                            },
                            if b_field(&web, &["enable_radarr_compat"]) {
                                "Active"
                            } else {
                                "Off"
                            },
                            if b_field(&web, &["enable_qbit_compat"]) {
                                "Active"
                            } else {
                                "Off"
                            }
                        ),
                    )
                })],
            ),
            el(
                "row",
                vec![
                    span_t("field-label", "Cutover Domains".to_string()),
                    el(
                        "flex wrap",
                        vec![
                            btn("btn xs", "Select Discovered", move || {
                                ctx.selected_domains
                                    .set(infer_domains_from_status(&ctx.status_val.get_untracked()))
                            }),
                            btn("btn xs", "Select All", move || {
                                ctx.selected_domains.set(
                                    CUTOVER_DOMAINS
                                        .iter()
                                        .map(|(k, _)| k.to_string())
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
            el("domain-grid", domain_boxes),
            checkbox_row(
                "check-row",
                "Enable /sonarr, /radarr & /qbit compatibility shims",
                enable_compat_shims,
            ),
            checkbox_row(
                "check-row",
                "Migrate non-whitelist transfers to native_bt (BTN / PTP stay pinned to qBittorrent)",
                migrate_transfers,
            ),
            el_cls_dyn(
                move || if cutover_gate.get() { "banner warn" } else { "hidden" },
                vec![el_s(
                    "stack",
                    "width:100%;",
                    vec![
                        strong_t("Confirm Live Cutover Execution".to_string()),
                        checkbox_row(
                            "check-row",
                            "I verified the dry-run scope and will stop legacy *arr services immediately after cutover.",
                            cutover_ack,
                        ),
                        el(
                            "flex wrap",
                            vec![
                                btn_dyn(
                                    || "btn sm primary",
                                    move || !cutover_ack.get() || ctx.busy.get(),
                                    || "Execute Live Cutover".to_string(),
                                    move || run_cutover(false),
                                ),
                                btn("btn sm", "Cancel", move || cutover_gate.set(false)),
                            ],
                        ),
                    ],
                )],
            ),
            dyn_v(move || {
                copy_cmd_panel(
                    ctx.cutover_out.get(),
                    "stop_commands",
                    "stop_command",
                    "Copy Stop Commands",
                    "Copied stop commands",
                    "Run Dry-Run Cutover or Apply Live Cutover above to inspect stop commands, proxy snippets, and imported counts.",
                    app,
                )
            }),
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
                    let lbl = format!(
                        "{} · {} ({})",
                        s_field(&s, &["label"]),
                        short_iso_time(s_field(&s, &["created_at"])),
                        &sid[..sid.len().min(8)]
                    );
                    opts.push((sid, lbl));
                }
                el(
                    "flex wrap",
                    vec![
                        select_sig("", "flex:1;min-width:220px;", opts, selected_snapshot),
                        btn_busy("btn sm", "Dry-Run Rollback", ctx.busy, move || {
                            run_rollback(true)
                        }),
                        btn_busy(
                            "btn sm danger",
                            "Execute Rollback...",
                            ctx.busy,
                            move || {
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
                vec![el_s(
                    "stack",
                    "width:100%;",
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
                                    move || !rollback_ack.get() || ctx.busy.get(),
                                    || "Confirm Rollback".to_string(),
                                    move || run_rollback(false),
                                ),
                                btn("btn sm", "Cancel", move || rollback_gate.set(false)),
                            ],
                        ),
                    ],
                )],
            ),
            dyn_v(move || {
                copy_cmd_panel(
                    ctx.rollback_out.get(),
                    "restart_commands",
                    "start_command",
                    "Copy Restart Commands",
                    "Copied restart commands",
                    "Rollback dry-run or execution summary will appear here.",
                    app,
                )
            }),
        ],
    );

    el("stack", vec![cutover_card, rollback_card])
}
