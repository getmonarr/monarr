use crate::api::{
    api_get, api_post, arr_field, b_field, copy_to_clipboard, download_text_file, get_stored,
    i_field, s_field, set_stored, short_iso_time, url_encode,
};
use crate::components::primitives::{EmptyState, StatusBadge, StructuredData};
use crate::shell::hydrate_shell;
use crate::state::AppState;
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

    view! {
        <div class="page-wrap">
            <div class="card">
                <div class="card-head">
                    <div>
                        <div class="flex wrap">
                            <div class="card-title">"Zero-Config Transition Studio"</div>
                            {move || {
                                let st = ctx.status_val.get();
                                let (tone, lbl) = phase_meta(s_field(&st, &["phase"]));
                                let sid = s_field(&st, &["session_id"]).to_string();
                                let shown = if !sid.is_empty() { sid } else { ctx.stored_session.get() };
                                let vc = i_field(&st, &["vault_secrets_count"]);
                                let meta = if shown.is_empty() { format!("{vc} Vault") } else { format!("Session {} · {vc} Vault", &shown[..shown.len().min(8)]) };
                                view! { <StatusBadge tone=tone label=lbl.to_string() /><span class="badge mono sensitive-text">{meta}</span> }
                            }}
                        </div>
                        <div class="card-sub">"Discover *arr/downloaders/Plex, verify hardlinks & Shadow Sync, seal Vault secrets & parity score, then cut over or roll back."</div>
                    </div>
                    <button class="btn sm" type="button" disabled=move || ctx.busy.get() on:click=move |_| spawn_local(async move { refresh_tx_state(ctx, None).await; })>"Refresh"</button>
                </div>

                <div class=move || if b_field(&app.status.get(), &["runtime_mutations_locked", "mutations_locked", "shadow_read_only", "read_only"]) { "banner warn" } else { "hidden" }>
                    <span><strong>"Runtime Mutations Locked"</strong>" — discovery and dry-run previews work; live apply requires unlocking mutations."</span>
                </div>

                <div class="stepper-rail" role="tablist" aria-label="Transition Steps">
                    {move || {
                        let st = ctx.status_val.get();
                        let phase = s_field(&st, &["phase"]);
                        let cur = ctx.active_step.get();
                        [
                            (1u8, "Step 1", "Discover Stack", st.get("discovery").is_some_and(Value::is_object)),
                            (2u8, "Step 2", "Topology, Plan & Shadow", matches!(phase, "shadow_synced" | "parity_verified" | "cutover_ready" | "cut_over")),
                            (3u8, "Step 3", "Secrets & Parity", matches!(phase, "cutover_ready" | "cut_over") || st.get("parity").is_some_and(|p| p.get("overall_score").is_some())),
                            (4u8, "Step 4", "Cutover & Rollback", phase == "cut_over"),
                        ].into_iter().map(|(idx, num, title, done)| {
                            let cls = if cur == idx { "step-pill active" } else if done { "step-pill done" } else { "step-pill" };
                            view! {
                                <button class=cls type="button" role="tab" aria-selected=if cur == idx { "true" } else { "false" } aria-current=if cur == idx { Some("step") } else { None } on:click=move |_| { ctx.step_picked.set(true); ctx.active_step.set(idx); }>
                                    <span class="step-num">{if done { format!("{num} ✓") } else { num.to_string() }}</span>
                                    <span style="font-weight:600;font-size:13px;">{title}</span>
                                </button>
                            }
                        }).collect_view()
                    }}
                </div>
            </div>

            {move || match ctx.active_step.get() {
                1 => view! { <StepDiscover ctx=ctx /> }.into_any(),
                2 => view! { <StepTopologyShadow ctx=ctx /> }.into_any(),
                3 => view! { <StepSecretsParity ctx=ctx /> }.into_any(),
                _ => view! { <StepCutoverRollback ctx=ctx /> }.into_any(),
            }}
        </div>
    }
}

#[component]
fn StepDiscover(ctx: TxCtx) -> impl IntoView {
    let app = expect_context::<AppState>();
    let probe_localhost = RwSignal::new(true);
    let use_default_paths = RwSignal::new(true);
    let custom_docker = RwSignal::new(false);
    let docker_target = RwSignal::new("/var/run/docker.sock".to_string());
    let search_roots = RwSignal::new(String::new());
    let compose_files = RwSignal::new(String::new());
    let remote_kind = RwSignal::new("sonarr".to_string());
    let remote_url = RwSignal::new(String::new());
    let remote_apps = RwSignal::new(Vec::<(String, String)>::new());

    let run_discover = move |_| {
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

    view! {
        <div class="stack">
            <div class="card">
                <div class="card-head">
                    <div><div class="card-title">"1. Discover Existing Media Stack"</div><div class="card-sub">"Read-only scan of Docker, Compose/Unraid templates, local appdata, and remote *arr URLs"</div></div>
                    <button class="btn primary" type="button" disabled=move || ctx.busy.get() on:click=run_discover>{move || if ctx.busy.get() { "Scanning..." } else { "Discover Stack" }}</button>
                </div>
                <div class="flex wrap">
                    <label class="check-row"><input type="checkbox" prop:checked=move || probe_localhost.get() on:change=move |ev| probe_localhost.set(event_target_checked(&ev)) /><span>"Probe localhost ports"</span></label>
                    <label class="check-row"><input type="checkbox" prop:checked=move || use_default_paths.get() on:change=move |ev| use_default_paths.set(event_target_checked(&ev)) /><span>"Scan default appdata & Docker socket"</span></label>
                    <label class="check-row"><input type="checkbox" prop:checked=move || custom_docker.get() on:change=move |ev| custom_docker.set(event_target_checked(&ev)) /><span>"Custom Docker socket / host"</span></label>
                </div>
                <div class="two-col">
                    <div class="field"><label class="field-label">"Custom Scan Roots"</label><input type="text" placeholder="/mnt/user/appdata, /opt/arr" prop:value=move || search_roots.get() on:input=move |ev| search_roots.set(event_target_value(&ev)) /></div>
                    <div class="field"><label class="field-label">"Compose Files (optional)"</label><input type="text" placeholder="/srv/media/docker-compose.yml" prop:value=move || compose_files.get() on:input=move |ev| compose_files.set(event_target_value(&ev)) /></div>
                </div>
                <div class=move || if custom_docker.get() { "field" } else { "hidden" }>
                    <label class="field-label">"Docker Socket / Host URL"</label>
                    <input type="text" placeholder="/var/run/docker.sock or tcp://127.0.0.1:2375" prop:value=move || docker_target.get() on:input=move |ev| docker_target.set(event_target_value(&ev)) />
                </div>
                <div class="subbox stack">
                    <div class="flex wrap">
                        <select on:change=move |ev| remote_kind.set(event_target_value(&ev))>
                            {APP_KINDS.into_iter().map(|k| view! { <option value=k>{k}</option> }).collect_view()}
                        </select>
                        <input type="url" style="flex:1;min-width:190px;" placeholder="Remote app URL (http://192.168.1.50:8989)" prop:value=move || remote_url.get() on:input=move |ev| remote_url.set(event_target_value(&ev)) />
                        <button class="btn sm" type="button" on:click=move |_| {
                            let u = remote_url.get_untracked().trim().to_string();
                            if u.is_empty() { return; }
                            remote_apps.update(|l| l.push((remote_kind.get_untracked(), u)));
                            remote_url.set(String::new());
                        }>"+ Add Remote"</button>
                    </div>
                    <div class="chip-bar">
                        {move || remote_apps.get().into_iter().enumerate().map(|(idx, (k, u))| view! {
                            <button class="chip" type="button" on:click=move |_| remote_apps.update(|l| { if idx < l.len() { l.remove(idx); } })>
                                <span class="sensitive-text">{format!("{k} · {u} ×")}</span>
                            </button>
                        }).collect_view()}
                    </div>
                </div>
            </div>

            {move || {
                let st = ctx.status_val.get();
                let Some(disc) = st.get("discovery").filter(|v| v.is_object()) else {
                    return view! { <EmptyState title="Ready to inspect your *arr stack".to_string() detail="Click Discover Stack above to locate *arr apps, download clients, autobrr, cross-seed, Plex, and notifications.".to_string() /> }.into_any();
                };
                let apps = arr_field(disc, &["apps"]).to_vec();
                let eco = disc.get("ecosystem").cloned().unwrap_or(Value::Null);
                let unres = arr_field(disc, &["unresolved_secrets"]).len();
                let warns = str_list(disc, "warnings").join(" · ");
                let notifs = arr_field(&eco, &["notifications"]).iter().map(|n| format!("{} ({})", s_field(n, &["name"]), s_field(n, &["implementation"]))).collect::<Vec<_>>().join(", ");
                let stats = [
                    ("Apps", apps.len().to_string()),
                    ("Docker", if b_field(disc, &["docker_available"]) { "Connected" } else { "Not Detected" }.to_string()),
                    ("Sealed / Missing", format!("{} / {unres}", i_field(disc, &["secrets_sealed_count"]))),
                    ("Catalog Est.", i_field(&eco, &["estimated_catalog_items"]).to_string()),
                    ("Profiles / CFs", format!("{} / {}", i_field(&eco, &["quality_profile_count"]), i_field(&eco, &["custom_format_count"]))),
                    ("Indexers", arr_field(&eco, &["indexers"]).len().to_string()),
                    ("Clients / Usenet / IRC", format!("{} / {} / {}", arr_field(&eco, &["download_clients"]).len(), arr_field(&eco, &["usenet_servers"]).len(), arr_field(&eco, &["irc_networks"]).len())),
                    ("Retention / Notifs", format!("{} / {}", arr_field(&eco, &["retention_rules"]).len(), arr_field(&eco, &["notifications"]).len())),
                ];
                let warns_cls = if warns.is_empty() { "hidden" } else { "banner warn" };
                view! {
                    <div class="card">
                        <div class="card-head">
                            <div class="card-title">"Discovered Stack & Ecosystem"</div>
                            <button class="btn sm primary" type="button" on:click=move |_| { ctx.step_picked.set(true); ctx.active_step.set(2); }>"Continue to Topology, Plan & Shadow →"</button>
                        </div>
                        <div class=warns_cls><span class="sensitive-text">{warns}</span></div>
                        <div class="kv-grid">
                            {stats.into_iter().map(|(k, v)| view! { <div class="kv-item"><div class="kv-key">{k}</div><div class="kv-val mono">{v}</div></div> }).collect_view()}
                        </div>
                        <div class="auto-grid">
                            {apps.into_iter().map(|a| {
                                let reach = b_field(&a, &["reachable"]);
                                let albl = match a.get("auth_status").map(|x| s_field(x, &["status"])).unwrap_or("") {
                                    "harvested_from_config" | "harvested_from_db" => "Sealed",
                                    "no_auth_required" => "No Auth",
                                    "needs_manual_secret" => "Needs Secret",
                                    _ => "Unknown",
                                };
                                let sub = { let u = s_field(&a, &["url"]); let p = i_field(&a, &["port"]); if !u.is_empty() { u.to_string() } else if p > 0 { format!("Port {p}") } else { s_field(&a, &["config_dir"]).to_string() } };
                                let fam = s_field(&a, &["family"]).replace('_', " ");
                                view! {
                                    <div class="subbox stack">
                                        <div class="row">
                                            <span class="trunc sensitive-text" style="font-weight:600;">{format!("{} ({})", s_field(&a, &["name"]), s_field(&a, &["kind"]))}</span>
                                            <span class=if reach { "badge ok" } else { "badge warn" }>{if reach { "Reachable" } else { "Offline" }}</span>
                                        </div>
                                        <div class="field-hint mono trunc sensitive-text">{format!("{fam} · {sub}")}</div>
                                        <div class="flex wrap">
                                            <span class=if albl == "Sealed" { "badge ok" } else if albl == "Needs Secret" { "badge warn" } else { "badge info" }>{albl}</span>
                                            <span class="badge mono">{format!("{} slot(s)", arr_field(&a, &["vault_slots"]).len())}</span>
                                        </div>
                                    </div>
                                }
                            }).collect_view()}
                        </div>
                        <div class="field-hint sensitive-text">{if notifs.is_empty() { String::new() } else { format!("Notifications: {notifs}") }}</div>
                    </div>
                }.into_any()
            }}
        </div>
    }
}

#[component]
fn StepTopologyShadow(ctx: TxCtx) -> impl IntoView {
    let app = expect_context::<AppState>();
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

    view! {
        <div class="stack">
            {move || {
                let st = ctx.status_val.get();
                let Some(topo) = st.get("topology").filter(|v| v.is_object()) else {
                    return view! { <EmptyState title="No topology or plan yet".to_string() detail="Run Step 1 (Discover Stack) first.".to_string() /> }.into_any();
                };
                let rm_maps = st.pointer("/discovery/ecosystem/remote_path_mappings").and_then(Value::as_array).cloned().unwrap_or_default();
                let hardlinks = arr_field(topo, &["hardlink_checks"]).to_vec();
                let vol_flags = str_list(topo, "docker_volume_flags").join("\n");
                let issues = arr_field(topo, &["path_issues"]).iter().map(|pi| format!("{} — {}", s_field(pi, &["issue"]), s_field(pi, &["fix_hint"]))).collect::<Vec<_>>().join(" · ");
                let whitelists = arr_field(topo, &["whitelist_checks"]).iter().map(|w| s_field(w, &["reason"])).collect::<Vec<_>>().join(" · ");
                let vol_cls = if vol_flags.is_empty() { "hidden" } else { "btn sm" };
                let iss_cls = if issues.is_empty() { "hidden" } else { "banner warn" };
                let wl_cls = if whitelists.is_empty() { "hidden" } else { "banner info" };
                let roots = [
                    ("TV Roots", str_list(topo, "resolved_tv_roots").join(", ")),
                    ("Movie Roots", str_list(topo, "resolved_movie_roots").join(", ")),
                    ("Music Roots", str_list(topo, "resolved_music_roots").join(", ")),
                    ("Book Roots", str_list(topo, "resolved_book_roots").join(", ")),
                    ("Download Roots", str_list(topo, "resolved_download_roots").join(", ")),
                ];
                view! {
                    <div class="card">
                        <div class="card-head">
                            <div><div class="card-title">"2A. Media Roots, RemotePathMappings & Hardlink Proof"</div><div class="card-sub">"Verify atomic same-FS hardlinks and strict-whitelist tracker pinning"</div></div>
                            <button class=vol_cls type="button" on:click=move |_| { copy_to_clipboard(&vol_flags); app.toast("ok", "Copied volume flags"); }>"Copy Volume Flags"</button>
                        </div>
                        <div class="kv-grid">
                            {roots.into_iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| view! { <div class="kv-item"><div class="kv-key">{k}</div><div class="kv-val mono sensitive-text">{v}</div></div> }).collect_view()}
                        </div>
                        <div class="stack">
                            {rm_maps.into_iter().map(|rm| view! {
                                <div class="subbox row"><span class="mono sensitive-text">{format!("{} ({}) : {} -> {}", s_field(&rm, &["source_app_id"]), s_field(&rm, &["host"]), s_field(&rm, &["remote_path"]), s_field(&rm, &["local_path"]))}</span><span class="badge">"RemotePathMapping"</span></div>
                            }).collect_view()}
                        </div>
                        <div class=iss_cls><span class="sensitive-text">{issues}</span></div>
                        <div class="stack">
                            {hardlinks.into_iter().map(|hl| {
                                let (bcls, blbl) = match s_field(&hl, &["status"]) { "verified_same_fs" => ("badge ok", "Same-FS Hardlink"), "cross_filesystem_copy" => ("badge warn", "Cross-FS Copy"), _ => ("badge danger", "Unreachable") };
                                view! {
                                    <div class="subbox row">
                                        <div style="min-width:0;">
                                            <div class="mono sensitive-text" style="font-size:12.5px;">{format!("[{}] {} -> {}", s_field(&hl, &["domain"]), s_field(&hl, &["download_path"]), s_field(&hl, &["library_path"]))}</div>
                                            <div class="field-hint sensitive-text">{s_field(&hl, &["fix_hint"]).to_string()}</div>
                                        </div>
                                        <span class=bcls>{blbl}</span>
                                    </div>
                                }
                            }).collect_view()}
                        </div>
                        <div class=wl_cls><span class="sensitive-text">{whitelists}</span></div>
                    </div>
                }.into_any()
            }}

            <div class="card">
                <div class="card-head">
                    <div><div class="card-title">"2B. Module Selection & Read-Only Shadow Sync"</div><div class="card-sub">"Sync catalogs, profiles, native indexers & retention safely with dry_run / read_only locks"</div></div>
                    <div class="flex wrap">
                        <button class="btn sm" type="button" disabled=move || ctx.busy.get() on:click=move |_| run_shadow(true)>"Dry-Run Preview"</button>
                        <button class="btn sm primary" type="button" disabled=move || ctx.busy.get() on:click=move |_| run_shadow(false)>"Run Shadow Sync (Read-Only)"</button>
                    </div>
                </div>
                <div class="flex wrap">
                    {move || {
                        let st = ctx.status_val.get();
                        let rec = st.get("plan").map(|p| str_list(p, "recommended_modules")).unwrap_or_default();
                        let live_mods = app.modules.get();
                        let mut shown: BTreeSet<String> = rec.iter().cloned().collect();
                        if shown.is_empty() { for m in &live_mods { shown.insert(s_field(m, &["id", "name"]).to_string()); } }
                        shown.into_iter().map(|id| {
                            let on = live_mods.iter().find(|m| s_field(m, &["id", "name"]) == id).is_some_and(|m| b_field(m, &["running", "enabled"]));
                            let lbl = if rec.contains(&id) { format!("{id} ★") } else { id.clone() };
                            view! {
                                <button class=if on { "chip active" } else { "chip" } type="button" on:click=move |_| {
                                    let m = id.clone();
                                    let next = !on;
                                    spawn_local(async move {
                                        match api_post(&format!("/api/v1/modules/{}/toggle", url_encode(&m)), json!({ "enabled": next })).await {
                                            Ok(_) => { hydrate_shell(app); app.toast("ok", format!("Module {m} updated")); }
                                            Err(e) => app.toast("danger", e.to_string()),
                                        }
                                    });
                                }>{lbl}</button>
                            }
                        }).collect_view()
                    }}
                </div>
                {move || view! { <StructuredData value=ctx.shadow_out.get() empty_hint="Run Dry-Run Preview or Shadow Sync above.".to_string() /> }}
            </div>

            <div class="card">
                <div class="card-head">
                    <div><div class="card-title">"2C. Secret-Free Config, Compose & Proxy Artifacts"</div><div class="card-sub">"Copy or download monarr.toml and docker-compose.monarr.yml"</div></div>
                    <div class="flex wrap">
                        <button class="btn sm" type="button" disabled=move || s_field(&ctx.status_val.get(), &["session_id"]).is_empty() || ctx.busy.get() on:click=move |_| {
                            if s_field(&ctx.status_val.get_untracked(), &["session_id"]).is_empty() || ctx.busy.get_untracked() { return; }
                            ctx.busy.set(true);
                            spawn_local(async move {
                                let res = api_get("/api/v1/transition/artifacts").await;
                                ctx.busy.set(false);
                                match res { Ok(v) => { ctx.artifacts_val.set(v); app.toast("ok", "Artifacts refreshed"); } Err(e) => app.toast("danger", e.to_string()) }
                            });
                        }>"Refresh Artifacts"</button>
                        <button class="btn sm primary" type="button" on:click=move |_| { ctx.step_picked.set(true); ctx.active_step.set(3); }>"Continue to Secrets & Parity →"</button>
                    </div>
                </div>
                <div class="segmented">
                    {[("monarr_toml", "monarr.toml"), ("docker_compose_yml", "docker-compose.monarr.yml"), ("caddy_snippet", "Caddy"), ("nginx_snippet", "Nginx"), ("traefik_snippet", "Traefik"), ("runbooks", "Runbooks")].into_iter().map(|(k, lbl)| {
                        let (ks, kc) = (k.to_string(), k.to_string());
                        view! { <button class=move || if art_tab.get() == kc { "seg-btn active" } else { "seg-btn" } type="button" on:click=move |_| art_tab.set(ks.clone())>{lbl}</button> }
                    }).collect_view()}
                </div>
                {move || {
                    let tab = art_tab.get();
                    let st = ctx.status_val.get();
                    let art = if ctx.artifacts_val.get().is_object() { ctx.artifacts_val.get() } else { st.pointer("/plan/artifacts").cloned().unwrap_or(Value::Null) };
                    if tab == "runbooks" {
                        let stops = arr_field(&art, &["stop_commands"]).to_vec();
                        let joined = stops.iter().filter_map(|x| x.get("stop_command").and_then(Value::as_str)).collect::<Vec<_>>().join("\n");
                        let btn_cls = if joined.is_empty() { "hidden" } else { "btn sm" };
                        return view! {
                            <div class="stack">
                                <button class=btn_cls type="button" on:click=move |_| { copy_to_clipboard(&joined); app.toast("ok", "Copied stop commands"); }>"Copy Stop Commands"</button>
                                <StructuredData value=art.get("stop_commands").cloned().unwrap_or(Value::Null) empty_hint="No runbooks yet.".to_string() />
                            </div>
                        }.into_any();
                    }
                    let content = s_field(&art, &[tab.as_str()]).to_string();
                    let (fname, mime) = match tab.as_str() {
                        "docker_compose_yml" => ("docker-compose.monarr.yml", "text/yaml"),
                        "caddy_snippet" => ("Caddyfile.monarr", "text/plain"),
                        "nginx_snippet" => ("monarr.nginx.conf", "text/plain"),
                        "traefik_snippet" => ("traefik-monarr.yml", "text/yaml"),
                        _ => ("monarr.toml", "text/plain"),
                    };
                    let (c1, c2, empty) = (content.clone(), content.clone(), content.is_empty());
                    view! {
                        <div class="stack">
                            <div class="flex wrap">
                                <button class="btn sm" type="button" disabled=empty on:click=move |_| { copy_to_clipboard(&c1); app.toast("ok", format!("Copied {fname}")); }>"Copy"</button>
                                <button class="btn sm" type="button" disabled=empty on:click=move |_| { download_text_file(fname, mime, &c2); app.toast("ok", format!("Downloaded {fname}")); }>{format!("Download {fname}")}</button>
                            </div>
                            <pre class="code-block">{if empty { "Run Step 1 (Discover) to generate artifacts.".to_string() } else { content }}</pre>
                        </div>
                    }.into_any()
                }}
            </div>
        </div>
    }
}

#[component]
fn StepSecretsParity(ctx: TxCtx) -> impl IntoView {
    let app = expect_context::<AppState>();
    let secret_inputs = RwSignal::new(BTreeMap::<String, String>::new());
    let revealed_keys = RwSignal::new(BTreeSet::<String>::new());
    let custom_key = RwSignal::new(String::new());
    let custom_val = RwSignal::new(String::new());
    let seal_summary = RwSignal::new(Value::Null);

    let submit_secrets = move |_| {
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
                    items.push(json!({ "key": key, "value": t, "label": format!("{} {}", s_field(p, &["app_name"]), s_field(p, &["field"])) }));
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

    view! {
        <div class="stack">
            <div class="card">
                <div class="card-head">
                    <div><div class="card-title">"3A. Write-Only Vault Secrets Intake"</div><div class="card-sub">"Encrypted into AES-256-GCM SecretVault; never written to localStorage or echoed"</div></div>
                    <button class="btn primary" type="button" disabled=move || ctx.busy.get() on:click=submit_secrets>"Seal Secrets into Vault"</button>
                </div>
                {move || {
                    let st = ctx.status_val.get();
                    let unres = st.get("parity").map(|p| arr_field(p, &["unresolved_secrets"]).to_vec()).filter(|a| !a.is_empty())
                        .or_else(|| st.get("discovery").map(|d| arr_field(d, &["unresolved_secrets"]).to_vec())).unwrap_or_default();
                    if unres.is_empty() {
                        return view! { <div class="banner ok"><span>"All required discovered credential slots are sealed in Vault."</span></div> }.into_any();
                    }
                    view! {
                        <div class="stack">
                            {unres.into_iter().map(|slot| {
                                let vk = s_field(&slot, &["vault_key"]).to_string();
                                let (v1, v2, v3, v4) = (vk.clone(), vk.clone(), vk.clone(), vk.clone());
                                view! {
                                    <div class="subbox stack">
                                        <div class="row"><label class="field-label sensitive-text" for=format!("tx-s-{vk}")>{format!("{} ({})", s_field(&slot, &["app_name"]), s_field(&slot, &["field"]))}</label><span class="badge mono">{vk}</span></div>
                                        <div class="flex">
                                            <input id=format!("tx-s-{v1}") type=move || if revealed_keys.get().contains(&v1) { "text" } else { "password" } autocomplete="off" style="flex:1;min-width:0;" placeholder=format!("Enter {}...", s_field(&slot, &["field"])) prop:value=move || secret_inputs.get().get(&v2).cloned().unwrap_or_default() on:input=move |ev| { let val = event_target_value(&ev); let k = v3.clone(); secret_inputs.update(|m| { m.insert(k, val); }); } />
                                            <button class="btn sm" type="button" on:click=move |_| { let k = v4.clone(); revealed_keys.update(|s| { if !s.remove(&k) { s.insert(k); } }); }>"Reveal"</button>
                                        </div>
                                        <div class="field-hint sensitive-text">{s_field(&slot, &["reason"]).to_string()}</div>
                                    </div>
                                }
                            }).collect_view()}
                        </div>
                    }.into_any()
                }}
                <div class="subbox flex wrap">
                    <input type="text" class="mono" style="flex:1;min-width:170px;" placeholder="Custom slot (e.g. clients.qbittorrent.password)" prop:value=move || custom_key.get() on:input=move |ev| custom_key.set(event_target_value(&ev)) />
                    <input type=move || if revealed_keys.get().contains("__custom") { "text" } else { "password" } autocomplete="off" style="flex:1;min-width:170px;" placeholder="Secret value..." prop:value=move || custom_val.get() on:input=move |ev| custom_val.set(event_target_value(&ev)) />
                    <button class="btn sm" type="button" on:click=move |_| revealed_keys.update(|s| { if !s.remove("__custom") { s.insert("__custom".to_string()); } })>"Reveal"</button>
                </div>
                <div class=move || if seal_summary.get().is_null() { "hidden" } else { "banner ok" }>
                    <span>{move || {
                        let s = seal_summary.get();
                        format!("Sealed {} secret(s): {}", i_field(&s, &["sealed_count"]), arr_field(&s, &["sealed"]).iter().map(|it| format!("{}={}", s_field(it, &["key"]), s_field(it, &["hint"]))).collect::<Vec<_>>().join(", "))
                    }}</span>
                </div>
            </div>

            <div class="card">
                <div class="card-head">
                    <div><div class="card-title">"3B. 6-Dimension Parity Scorecard"</div><div class="card-sub">"Live health & completeness across catalog, profiles, indexers, hardlinks, transfers, and vault secrets"</div></div>
                    <div class="flex wrap">
                        <button class="btn sm" type="button" disabled=move || ctx.busy.get() on:click=move |_| {
                            if ctx.busy.get_untracked() { return; }
                            ctx.busy.set(true);
                            spawn_local(async move {
                                let res = api_post("/api/v1/transition/parity", json!({})).await;
                                ctx.busy.set(false);
                                match res {
                                    Ok(v) => { app.toast("ok", format!("Parity evaluated: {}%", v.get("parity").map(|p| i_field(p, &["overall_score"])).unwrap_or(0))); refresh_tx_state(ctx, None).await; }
                                    Err(e) => app.toast("danger", format!("Parity failed: {e}")),
                                }
                            });
                        }>"Evaluate Parity"</button>
                        <button class="btn sm primary" type="button" on:click=move |_| { ctx.step_picked.set(true); ctx.active_step.set(4); }>"Continue to Cutover & Rollback →"</button>
                    </div>
                </div>
                {move || {
                    let st = ctx.status_val.get();
                    let Some(parity) = st.get("parity").filter(|p| p.get("dimensions").is_some()) else {
                        return view! { <EmptyState title="Parity not evaluated yet".to_string() detail="Run Shadow Sync or click Evaluate Parity above.".to_string() /> }.into_any();
                    };
                    let score = i_field(parity, &["overall_score"]).clamp(0, 100);
                    let (rtone, rlbl, fcls) = match s_field(parity, &["readiness"]) { "ready" => ("ok", "Ready for Cutover", "progress-fill ok"), "ready_with_warnings" => ("warn", "Ready with Warnings", "progress-fill warn"), _ => ("danger", "Blocked", "progress-fill danger") };
                    let blockers = str_list(parity, "blockers").join(" · ");
                    let blk_cls = if blockers.is_empty() { "hidden" } else { "banner danger" };
                    let warnings = str_list(parity, "warnings").join(" · ");
                    let wrn_cls = if warnings.is_empty() { "hidden" } else { "banner warn" };
                    let dims = arr_field(parity, &["dimensions"]).to_vec();
                    view! {
                        <div class="stack">
                            <div class="subbox stack">
                                <div class="row"><div class="flex wrap"><span style="font-size:20px;font-weight:700;">{format!("{score}%")}</span><StatusBadge tone=rtone label=rlbl.to_string() /></div><span class="field-hint">{short_iso_time(s_field(parity, &["evaluated_at"]))}</span></div>
                                <div class="progress-track"><div class=fcls style=format!("width:{score}%;")></div></div>
                            </div>
                            <div class=blk_cls><span>{blockers}</span></div>
                            <div class=wrn_cls><span>{warnings}</span></div>
                            <div class="auto-grid">
                                {dims.into_iter().map(|d| {
                                    let ds = i_field(&d, &["score"]).clamp(0, 100);
                                    let (bcls, blbl, df) = match s_field(&d, &["badge"]) { "pass" => ("badge ok", "Pass", "progress-fill ok"), "warn" => ("badge warn", "Warn", "progress-fill warn"), _ => ("badge danger", "Fail", "progress-fill danger") };
                                    view! {
                                        <div class="subbox stack">
                                            <div class="row"><strong style="font-size:13px;">{s_field(&d, &["label"]).to_string()}</strong><span class=bcls>{format!("{blbl} · {ds}%")}</span></div>
                                            <div class="progress-track"><div class=df style=format!("width:{ds}%;")></div></div>
                                            <div class="field-hint">{format!("Monarr {} / Upstream {} · {}", i_field(&d, &["monarr_count"]), i_field(&d, &["upstream_count"]), s_field(&d, &["detail"]))}</div>
                                        </div>
                                    }
                                }).collect_view()}
                            </div>
                        </div>
                    }.into_any()
                }}
            </div>
        </div>
    }
}

#[component]
fn StepCutoverRollback(ctx: TxCtx) -> impl IntoView {
    let app = expect_context::<AppState>();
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

    view! {
        <div class="stack">
            <div class="card">
                <div class="card-head">
                    <div><div class="card-title">"4A. Progressive Per-Domain Cutover"</div><div class="card-sub">"Promote selected domains to live automation & compat shims"</div></div>
                    <div class="flex wrap">
                        <button class="btn sm" type="button" disabled=move || ctx.busy.get() on:click=move |_| run_cutover(true)>"Dry-Run Cutover"</button>
                        <button class="btn sm primary" type="button" disabled=move || ctx.busy.get() on:click=move |_| { cutover_ack.set(false); cutover_gate.update(|v| *v = !*v); }>"Apply Live Cutover..."</button>
                    </div>
                </div>
                <div class=move || if ctx.live_cfg.get().get("web").is_some() { "subbox mono" } else { "hidden" }>
                    {move || {
                        let web = ctx.live_cfg.get().get("web").cloned().unwrap_or(Value::Null);
                        format!("Live Compat Shims — /sonarr: {} · /radarr: {} · /qbit: {}",
                            if b_field(&web, &["enable_sonarr_compat"]) { "Active" } else { "Off" },
                            if b_field(&web, &["enable_radarr_compat"]) { "Active" } else { "Off" },
                            if b_field(&web, &["enable_qbit_compat"]) { "Active" } else { "Off" })
                    }}
                </div>
                <div class="row">
                    <span class="field-label">"Cutover Domains"</span>
                    <div class="flex wrap">
                        <button class="btn xs" type="button" on:click=move |_| ctx.selected_domains.set(infer_domains_from_status(&ctx.status_val.get_untracked()))>"Select Discovered"</button>
                        <button class="btn xs" type="button" on:click=move |_| ctx.selected_domains.set(CUTOVER_DOMAINS.iter().map(|(k, _)| k.to_string()).collect())>"Select All"</button>
                        <button class="btn xs ghost" type="button" on:click=move |_| ctx.selected_domains.set(BTreeSet::new())>"Clear"</button>
                    </div>
                </div>
                <div class="domain-grid">
                    {CUTOVER_DOMAINS.into_iter().map(|(dk, dl)| {
                        let (k1, k2) = (dk.to_string(), dk.to_string());
                        view! {
                            <label class="subbox check-row">
                                <input type="checkbox" prop:checked=move || ctx.selected_domains.get().contains(&k1) on:change=move |ev| {
                                    let on = event_target_checked(&ev);
                                    let key = k2.clone();
                                    ctx.selected_domains.update(|s| { if on { s.insert(key); } else { s.remove(&key); } });
                                } />
                                <span>{dl}</span>
                            </label>
                        }
                    }).collect_view()}
                </div>
                <label class="check-row"><input type="checkbox" prop:checked=move || enable_compat_shims.get() on:change=move |ev| enable_compat_shims.set(event_target_checked(&ev)) /><span>"Enable /sonarr, /radarr & /qbit compatibility shims"</span></label>
                <label class="check-row"><input type="checkbox" prop:checked=move || migrate_transfers.get() on:change=move |ev| migrate_transfers.set(event_target_checked(&ev)) /><span>"Migrate non-whitelist transfers to native_bt (BTN / PTP stay pinned to qBittorrent)"</span></label>
                <div class=move || if cutover_gate.get() { "banner warn" } else { "hidden" }>
                    <div class="stack" style="width:100%;">
                        <strong>"Confirm Live Cutover Execution"</strong>
                        <label class="check-row"><input type="checkbox" prop:checked=move || cutover_ack.get() on:change=move |ev| cutover_ack.set(event_target_checked(&ev)) /><span>"I verified the dry-run scope and will stop legacy *arr services immediately after cutover."</span></label>
                        <div class="flex wrap">
                            <button class="btn sm primary" type="button" disabled=move || !cutover_ack.get() || ctx.busy.get() on:click=move |_| run_cutover(false)>"Execute Live Cutover"</button>
                            <button class="btn sm" type="button" on:click=move |_| cutover_gate.set(false)>"Cancel"</button>
                        </div>
                    </div>
                </div>
                {move || {
                    let res = ctx.cutover_out.get();
                    let joined = arr_field(&res, &["stop_commands"]).iter().filter_map(|x| x.get("stop_command").and_then(Value::as_str)).collect::<Vec<_>>().join("\n");
                    let btn_cls = if joined.is_empty() { "hidden" } else { "btn sm" };
                    view! {
                        <div class="stack">
                            <button class=btn_cls type="button" on:click=move |_| { copy_to_clipboard(&joined); app.toast("ok", "Copied stop commands"); }>"Copy Stop Commands"</button>
                            <StructuredData value=res empty_hint="Run Dry-Run Cutover or Apply Live Cutover above to inspect stop commands, proxy snippets, and imported counts.".to_string() />
                        </div>
                    }
                }}
            </div>

            <div class="card">
                <div class="card-head"><div><div class="card-title">"4B. One-Click Rollback"</div><div class="card-sub">"Restore pre-shadow or pre-cutover snapshot & restart legacy services"</div></div></div>
                {move || {
                    let snaps = arr_field(&ctx.status_val.get(), &["snapshots"]).to_vec();
                    if snaps.is_empty() { return view! { <EmptyState title="No rollback snapshots yet".to_string() detail="Captured automatically on live Shadow Sync or Cutover.".to_string() /> }.into_any(); }
                    view! {
                        <div class="flex wrap">
                            <select style="flex:1;min-width:220px;" on:change=move |ev| selected_snapshot.set(event_target_value(&ev))>
                                <option value="">"Latest Snapshot"</option>
                                {snaps.into_iter().map(|s| {
                                    let sid = s_field(&s, &["id"]).to_string();
                                    let lbl = format!("{} · {} ({})", s_field(&s, &["label"]), short_iso_time(s_field(&s, &["created_at"])), &sid[..sid.len().min(8)]);
                                    view! { <option value=sid>{lbl}</option> }
                                }).collect_view()}
                            </select>
                            <button class="btn sm" type="button" disabled=move || ctx.busy.get() on:click=move |_| run_rollback(true)>"Dry-Run Rollback"</button>
                            <button class="btn sm danger" type="button" disabled=move || ctx.busy.get() on:click=move |_| { rollback_ack.set(false); rollback_gate.update(|v| *v = !*v); }>"Execute Rollback..."</button>
                        </div>
                    }.into_any()
                }}
                <div class=move || if rollback_gate.get() { "banner danger" } else { "hidden" }>
                    <div class="stack" style="width:100%;">
                        <strong>"Confirm Transition Rollback"</strong>
                        <label class="check-row"><input type="checkbox" prop:checked=move || rollback_ack.get() on:change=move |ev| rollback_ack.set(event_target_checked(&ev)) /><span>"I confirm rolling back active automation & compat shims to safe shadow defaults."</span></label>
                        <div class="flex wrap">
                            <button class="btn sm danger" type="button" disabled=move || !rollback_ack.get() || ctx.busy.get() on:click=move |_| run_rollback(false)>"Confirm Rollback"</button>
                            <button class="btn sm" type="button" on:click=move |_| rollback_gate.set(false)>"Cancel"</button>
                        </div>
                    </div>
                </div>
                {move || {
                    let rb = ctx.rollback_out.get();
                    let joined = arr_field(&rb, &["restart_commands"]).iter().filter_map(|x| x.get("start_command").and_then(Value::as_str)).collect::<Vec<_>>().join("\n");
                    let btn_cls = if joined.is_empty() { "hidden" } else { "btn sm" };
                    view! {
                        <div class="stack">
                            <button class=btn_cls type="button" on:click=move |_| { copy_to_clipboard(&joined); app.toast("ok", "Copied restart commands"); }>"Copy Restart Commands"</button>
                            <StructuredData value=rb empty_hint="Rollback dry-run or execution summary will appear here.".to_string() />
                        </div>
                    }
                }}
            </div>
        </div>
    }
}
