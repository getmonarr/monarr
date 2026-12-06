use crate::api::{
    api_get, api_post, arr_field, b_field, f_field, fmt_bytes, fmt_duration, fmt_speed, i_field,
    s_field, schedule_date_str, schedule_detail_str, short_iso_time, spawn_mutation, url_encode,
};
use crate::components::icons::{Icon, IconKind};
use crate::components::modals::ui_kit as k;
use crate::components::primitives::{
    EmptyState, KpiCard, SensitiveText, StatusBadge, StructuredData,
};
use crate::state::{AppState, DetailTarget, ISearchTarget, PipelineTab, Route};
use leptos::prelude::*;
use serde_json::{json, Value};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::{spawn_local, JsFuture};

const MAX_TORRENT_FILE_BYTES: usize = 32 * 1024 * 1024;

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[component]
pub fn PipelineView(tab: Signal<PipelineTab>) -> impl IntoView {
    let app = expect_context::<AppState>();

    view! {
        <div>
            <div class="subnav-bar">
                <div class="subnav-tabs">
                    {[(PipelineTab::Transfers, "Transfers & Queue"),
                      (PipelineTab::Wanted, "Wanted & Subtitles"),
                      (PipelineTab::CrossSeed, "Cross-Seed"),
                      (PipelineTab::History, "History & Blocklist")]
                        .into_iter()
                        .map(|(t, lbl)| {
                            view! {
                                <button
                                    class=move || if tab.get() == t { "subnav-tab active" } else { "subnav-tab" }
                                    type="button"
                                    on:click=move |_| app.navigate(Route::Pipeline(t))
                                >{lbl}</button>
                            }
                        })
                        .collect_view()}
                </div>
            </div>

            {move || match tab.get() {
                PipelineTab::Transfers => view! { <TransfersWorkspace /> }.into_any(),
                PipelineTab::Wanted => view! { <WantedWorkspace /> }.into_any(),
                PipelineTab::CrossSeed => view! { <CrossSeedWorkspace /> }.into_any(),
                PipelineTab::History => view! { <HistoryWorkspace /> }.into_any(),
            }}
        </div>
    }
}

#[component]
fn TransfersWorkspace() -> impl IntoView {
    let app = expect_context::<AppState>();
    let transfers = RwSignal::new(Vec::<Value>::new());
    let search = RwSignal::new(String::new());
    let state_filter = RwSignal::new("all".to_string());
    let backend_filter = RwSignal::new("all".to_string());
    let inspected_hash = RwSignal::new(Option::<String>::None);
    let inspect_data = RwSignal::new(Value::Null);
    let show_bt_dials = RwSignal::new(false);
    let bt_telemetry = RwSignal::new(Value::Null);
    let bt_dials = RwSignal::new(Value::Null);
    let add_open = RwSignal::new(false);
    let magnet_in = RwSignal::new(String::new());
    let cat_in = RwSignal::new(String::new());
    let paused_in = RwSignal::new(false);
    let torrent_b64 = RwSignal::new(Option::<String>::None);
    let torrent_filename = RwSignal::new(String::new());
    let torrent_reading = RwSignal::new(false);
    let drag_over = RwSignal::new(false);

    let read_torrent_file = move |file: web_sys::File| {
        let fname = file.name();
        if (file.size() as usize) > MAX_TORRENT_FILE_BYTES {
            app.toast("warn", "Torrent file exceeds 32 MiB limit");
            return;
        }
        torrent_reading.set(true);
        let promise = file.array_buffer();
        spawn_local(async move {
            match JsFuture::from(promise).await {
                Ok(buf) => {
                    let bytes = js_sys::Uint8Array::new(&buf).to_vec();
                    if bytes.is_empty() {
                        torrent_b64.set(None);
                        torrent_filename.set(String::new());
                        app.toast("warn", "Selected .torrent file is empty");
                    } else {
                        torrent_b64.set(Some(encode_base64(&bytes)));
                        torrent_filename.set(fname);
                    }
                }
                Err(e) => {
                    torrent_b64.set(None);
                    torrent_filename.set(String::new());
                    app.toast("danger", format!("Failed to read .torrent file: {e:?}"));
                }
            }
            torrent_reading.set(false);
        });
    };

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/transfers").await {
                let items = arr_field(&v, &["transfers", "items"]).to_vec();
                let mut dl = 0u64;
                let mut ul = 0u64;
                for t in &items {
                    dl = dl.saturating_add(
                        i_field(t, &["download_rate_bps", "dl_speed_bps", "download_rate"]).max(0)
                            as u64,
                    );
                    ul = ul.saturating_add(
                        i_field(t, &["upload_rate_bps", "ul_speed_bps", "upload_rate"]).max(0)
                            as u64,
                    );
                }
                app.dl_rate_bps.set(dl);
                app.ul_rate_bps.set(ul);
                transfers.set(items);
            }
        });
    });

    let open_inspector = move |hash: String| {
        inspected_hash.set(Some(hash.clone()));
        inspect_data.set(Value::Null);
        spawn_local(async move {
            if let Ok(v) = api_get(&format!("/api/v1/transfers/{}", url_encode(&hash))).await {
                inspect_data.set(v);
            }
        });
    };

    let load_bt_panel = move || {
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/transfers/bt-telemetry").await {
                bt_telemetry.set(v);
            }
            if let Ok(v) = api_get("/api/v1/transfers/bt-dials").await {
                bt_dials.set(v);
            }
        });
    };

    let filtered = move || -> Vec<Value> {
        let q = search.get().trim().to_lowercase();
        let sf = state_filter.get();
        let bf = backend_filter.get();
        transfers
            .get()
            .into_iter()
            .filter(|t| {
                let st = s_field(t, &["state"]).to_lowercase();
                if sf != "all" && !st.contains(&sf) {
                    return false;
                }
                let bk = s_field(t, &["backend", "client"]).to_lowercase();
                if bf != "all" && !bk.contains(&bf) {
                    return false;
                }
                if !q.is_empty() {
                    let hay = format!(
                        "{} {} {} {}",
                        s_field(t, &["name"]),
                        s_field(t, &["info_hash"]),
                        s_field(t, &["tracker_domain", "tracker_host"]),
                        s_field(t, &["category"])
                    )
                    .to_lowercase();
                    if !hay.contains(&q) {
                        return false;
                    }
                }
                true
            })
            .collect()
    };

    view! {
        <div class="page-wrap">
            <div class="toolbar">
                <div class="toolbar-group">
                    <button class="btn sm primary" type="button" on:click=move |_| {
                        add_open.set(true);
                        if bt_telemetry.get_untracked().is_null() && app.is_module_running("bt-native") {
                            spawn_local(async move {
                                if let Ok(v) = api_get("/api/v1/transfers/bt-telemetry").await {
                                    bt_telemetry.set(v);
                                }
                            });
                        }
                    }>
                        <Icon kind=IconKind::Plus size=14 />
                        <span>"Add Transfer"</span>
                    </button>
                    <Show when=move || app.is_module_running("bt-native")>
                        <button
                            class=move || if show_bt_dials.get() { "btn sm primary" } else { "btn sm" }
                            type="button"
                            on:click=move |_| {
                                let next = !show_bt_dials.get_untracked();
                                show_bt_dials.set(next);
                                if next { load_bt_panel(); }
                            }
                        >"Native BT Engine & Dials"</button>
                    </Show>
                    <button class="btn sm" type="button" on:click=move |_| app.navigate(Route::Globe)>
                        <Icon kind=IconKind::Globe size=14 />
                        <span>"Swarm Globe"</span>
                    </button>
                </div>
                <div class="toolbar-group">
                    <input type="search" class="input-sm" style="width:220px;" placeholder="Filter name, hash, tracker..." prop:value=move || search.get() on:input=move |ev| search.set(event_target_value(&ev)) />
                    <select class="input-sm" on:change=move |ev| state_filter.set(event_target_value(&ev))>
                        <option value="all">"All States"</option>
                        <option value="downloading">"Downloading"</option>
                        <option value="seeding">"Seeding"</option>
                        <option value="paused">"Paused"</option>
                        <option value="error">"Error"</option>
                    </select>
                    <select class="input-sm" on:change=move |ev| backend_filter.set(event_target_value(&ev))>
                        <option value="all">"All Backends"</option>
                        <option value="qbittorrent">"qBittorrent"</option>
                        {move || {
                            [("bt-native", "native", "Monarr BT"), ("usenet", "usenet", "Usenet")]
                                .into_iter()
                                .filter(|(m, _, _)| app.is_module_compiled(m))
                                .map(|(_, val, lbl)| view! { <option value=val>{lbl}</option> })
                                .collect_view()
                        }}
                    </select>
                </div>
            </div>

            <Show when=move || show_bt_dials.get()>
                <div class="card">
                    <div class="card-head">
                        <div class="card-title">"Native BT Engine — Telemetry & Tuning Dials"</div>
                        <div class="flex">
                            <button class="btn xs" type="button" on:click=move |_| load_bt_panel()>"Refresh"</button>
                            <button class="btn xs" type="button" on:click=move |_| {
                                spawn_local(async move {
                                    match api_post("/api/v1/transfers/bt-dials/commit", json!({})).await {
                                        Ok(_) => {
                                            app.toast("ok", "Dials committed");
                                            load_bt_panel();
                                        }
                                        Err(e) => app.toast("danger", format!("Commit failed: {e}")),
                                    }
                                });
                            }>"Commit"</button>
                            <button class="btn xs warning" type="button" on:click=move |_| {
                                spawn_local(async move {
                                    match api_post("/api/v1/transfers/bt-dials/rollback", json!({})).await {
                                        Ok(_) => {
                                            app.toast("ok", "Dials rolled back");
                                            load_bt_panel();
                                        }
                                        Err(e) => app.toast("danger", format!("Rollback failed: {e}")),
                                    }
                                });
                            }>"Rollback"</button>
                        </div>
                    </div>
                    <div class="two-col">
                        <div class="subbox stack">
                            <div class="field-label">"Swarm Telemetry"</div>
                            {move || view! { <StructuredData value=bt_telemetry.get() empty_hint="Loading native BT telemetry...".to_string() /> }}
                        </div>
                        <div class="subbox stack">
                            <div class="field-label">"Active Tuning Dials"</div>
                            {move || view! { <StructuredData value=bt_dials.get() empty_hint="Loading tuning dials...".to_string() /> }}
                        </div>
                    </div>
                </div>
            </Show>

            {move || {
                let list = filtered();
                if list.is_empty() {
                    return view! { <EmptyState title="No transfers match filters".to_string() /> }.into_any();
                }
                view! {
                    <div class="table-wrap">
                        <table>
                            <thead>
                                <tr>
                                    <th>"Name & Tracker"</th>
                                    <th>"State"</th>
                                    <th>"Progress"</th>
                                    <th>"Speed (↓ / ↑)"</th>
                                    <th>"Size"</th>
                                    <th>"Ratio"</th>
                                    <th>"Globe"</th>
                                </tr>
                            </thead>
                            <tbody>
                                {list.into_iter().map(|t| {
                                    let hash = s_field(&t, &["info_hash", "hash"]).to_string();
                                    let name = s_field(&t, &["name"]).to_string();
                                    let tracker = s_field(&t, &["tracker_domain", "tracker_host", "category"]).to_string();
                                    let state = s_field(&t, &["state"]).to_string();
                                    let pct = (f_field(&t, &["progress"]) * if f_field(&t, &["progress"]) <= 1.0 { 100.0 } else { 1.0 }).clamp(0.0, 100.0);
                                    let dl = i_field(&t, &["download_rate_bps", "dl_speed_bps", "download_rate"]).max(0) as u64;
                                    let ul = i_field(&t, &["upload_rate_bps", "ul_speed_bps", "upload_rate"]).max(0) as u64;
                                    let sz = fmt_bytes(i_field(&t, &["total_bytes", "size_bytes", "total_size"]).max(0) as u64);
                                    let ratio = f_field(&t, &["ratio"]);
                                    let seed_secs = i_field(&t, &["seeding_time_secs", "seed_time_secs"]);
                                    let seed_txt = if seed_secs > 0 { format!("{ratio:.2} · {}", fmt_duration(seed_secs)) } else { format!("{ratio:.2}") };
                                    let h_open = hash.clone();
                                    let h_globe = hash.clone();
                                    let tone = match state.to_lowercase().as_str() {
                                        s if s.contains("seed") => "ok",
                                        s if s.contains("down") => "accent",
                                        s if s.contains("err") => "danger",
                                        _ => "info",
                                    };
                                    view! {
                                        <tr class="clickable" on:click=move |_| open_inspector(h_open.clone())>
                                            <td>
                                                <div class="sensitive-text" style="font-weight:600;">{name}</div>
                                                <div class="field-hint sensitive-text">{tracker}</div>
                                            </td>
                                            <td><StatusBadge tone=tone label=state /></td>
                                            <td style="min-width:120px;">
                                                <div class="mono" style="font-size:12px;">{format!("{pct:.1}%")}</div>
                                                <div class="progress-track"><div class="progress-fill" style=format!("width:{pct:.1}%;")></div></div>
                                            </td>
                                            <td class="mono nowrap">
                                                <div>{format!("↓ {}", fmt_speed(dl))}</div>
                                                <div class="field-hint">{format!("↑ {}", fmt_speed(ul))}</div>
                                            </td>
                                            <td class="mono nowrap">{sz}</td>
                                            <td class="mono nowrap sensitive-text">{seed_txt}</td>
                                            <td>
                                                <button
                                                    class="btn xs"
                                                    type="button"
                                                    on:click=move |ev| {
                                                        ev.stop_propagation();
                                                        app.globe_hash_filter.set(Some(h_globe.clone()));
                                                        app.navigate(Route::Globe);
                                                    }
                                                >"Globe"</button>
                                            </td>
                                        </tr>
                                    }
                                }).collect_view()}
                            </tbody>
                        </table>
                    </div>
                }.into_any()
            }}

            // Transfer Inspector Drawer
            <Show when=move || inspected_hash.get().is_some()>
                {move || {
                    let hash = inspected_hash.get().unwrap();
                    let d = inspect_data.get();
                    let h_p = hash.clone();
                    let h_r = hash.clone();
                    let h_c = hash.clone();
                    let h_b = hash.clone();
                    view! {
                        <div class="drawer-backdrop" on:click=move |_| inspected_hash.set(None)>
                            <aside class="drawer-panel" role="dialog" aria-modal="true" on:click=move |ev| ev.stop_propagation()>
                                <div class="drawer-head">
                                    <div><h3>"Transfer Inspector"</h3><div class="mono field-hint sensitive-text">{hash.clone()}</div></div>
                                    <button class="btn sm" type="button" on:click=move |_| inspected_hash.set(None)>"Close"</button>
                                </div>
                                <div class="drawer-body">
                                    <div class="flex wrap">
                                        <button class="btn sm" type="button" on:click=move |_| {
                                            let h = h_p.clone();
                                            spawn_local(async move {
                                                match api_post(&format!("/api/v1/transfers/{}/control", url_encode(&h)), json!({ "action": "pause" })).await {
                                                    Ok(_) => {
                                                        app.toast("ok", "Transfer paused");
                                                        app.trigger_refresh();
                                                    }
                                                    Err(e) => app.toast("danger", format!("Pause failed: {e}")),
                                                }
                                            });
                                        }>"Pause"</button>
                                        <button class="btn sm primary" type="button" on:click=move |_| {
                                            let h = h_r.clone();
                                            spawn_local(async move {
                                                match api_post(&format!("/api/v1/transfers/{}/control", url_encode(&h)), json!({ "action": "resume" })).await {
                                                    Ok(_) => {
                                                        app.toast("ok", "Transfer resumed");
                                                        app.trigger_refresh();
                                                    }
                                                    Err(e) => app.toast("danger", format!("Resume failed: {e}")),
                                                }
                                            });
                                        }>"Resume"</button>
                                        <button class="btn sm" type="button" on:click=move |_| {
                                            let h = h_c.clone();
                                            spawn_local(async move {
                                                match api_post(&format!("/api/v1/transfers/{}/control", url_encode(&h)), json!({ "action": "recheck" })).await {
                                                    Ok(_) => {
                                                        app.toast("ok", "Recheck started");
                                                        app.trigger_refresh();
                                                    }
                                                    Err(e) => app.toast("danger", format!("Recheck failed: {e}")),
                                                }
                                            });
                                        }>"Recheck"</button>
                                        <button class="btn sm danger" type="button" on:click=move |_| {
                                            app.danger_confirm.set(Some(crate::state::DangerConfirmReq {
                                                title: "Blocklist & Remove Transfer".to_string(),
                                                subtitle: h_b.clone(),
                                                blast_summary: "Marks release blocklisted so it is never re-grabbed and removes transfer.".to_string(),
                                                confirm_label: "Blocklist Transfer".to_string(),
                                                endpoint: format!("/api/v1/transfers/{}/blocklist", url_encode(&h_b)),
                                                method: "POST".to_string(),
                                                payload: json!({ "reason": "manual_blocklist" }),
                                                on_done_msg: "Transfer blocklisted".to_string(),
                                            }));
                                        }>"Blocklist"</button>
                                    </div>
                                    <StructuredData value=d empty_hint="Loading transfer details...".to_string() />
                                </div>
                            </aside>
                        </div>
                    }
                }}
            </Show>

            <Show when=move || add_open.get()>
                {move || {
                    let public_disc_off = bt_telemetry
                        .get()
                        .get("public_discovery_compiled")
                        .and_then(Value::as_bool)
                        == Some(false);
                    view! {
                        <div class="backdrop" on:click=move |_| add_open.set(false)>
                            <div class="modal-card narrow" role="dialog" aria-modal="true" on:click=move |ev| ev.stop_propagation()>
                                <div class="modal-head">
                                    <h3>{if public_disc_off { "Add .torrent File (Primary)" } else { "Add Torrent or Magnet" }}</h3>
                                    <button class="btn sm" type="button" on:click=move |_| add_open.set(false)>"Close"</button>
                                </div>
                                <div class="modal-body">
                                    {public_disc_off.then(|| view! {
                                        <div class="banner info">
                                            <span>"Private-tracker build: Monarr BT public discovery (DHT/BEP-9) is disabled. Upload a .torrent file as the primary method; magnet links are only accepted by backends with public discovery."</span>
                                        </div>
                                    })}
                                    <div
                                        class="subbox stack"
                                        style=move || {
                                            if drag_over.get() {
                                                "border:1px dashed var(--accent);background:var(--surface-2);gap:8px;"
                                            } else {
                                                "border:1px dashed var(--border);gap:8px;"
                                            }
                                        }
                                        on:dragover=move |ev: web_sys::DragEvent| {
                                            ev.prevent_default();
                                            drag_over.set(true);
                                        }
                                        on:dragleave=move |_| drag_over.set(false)
                                        on:drop=move |ev: web_sys::DragEvent| {
                                            ev.prevent_default();
                                            drag_over.set(false);
                                            if let Some(file) = ev
                                                .data_transfer()
                                                .and_then(|dt| dt.files())
                                                .and_then(|fl| fl.get(0))
                                            {
                                                read_torrent_file(file);
                                            }
                                        }
                                    >
                                        <div class="row">
                                            <span class="field-label">
                                                {if public_disc_off { ".torrent File (Primary)" } else { ".torrent File" }}
                                            </span>
                                            {public_disc_off.then(|| view! { <span class="badge ok">"Primary"</span> })}
                                        </div>
                                        <input
                                            type="file"
                                            accept=".torrent,application/x-bittorrent"
                                            on:change=move |ev| {
                                                if let Some(input) = ev
                                                    .target()
                                                    .and_then(|t| t.dyn_into::<web_sys::HtmlInputElement>().ok())
                                                {
                                                    if let Some(file) = input.files().and_then(|fl| fl.get(0)) {
                                                        read_torrent_file(file);
                                                    }
                                                }
                                            }
                                        />
                                        <div class="field-hint">
                                            {move || {
                                                if torrent_reading.get() {
                                                    "Reading .torrent file...".to_string()
                                                } else if !torrent_filename.get().is_empty() {
                                                    format!("Loaded: {}", torrent_filename.get())
                                                } else {
                                                    "Drop a .torrent file here or browse from disk.".to_string()
                                                }
                                            }}
                                        </div>
                                        <Show when=move || torrent_b64.get().is_some()>
                                            <button
                                                class="btn xs"
                                                type="button"
                                                on:click=move |_| {
                                                    torrent_b64.set(None);
                                                    torrent_filename.set(String::new());
                                                }
                                            >"Clear .torrent File"</button>
                                        </Show>
                                    </div>
                                    <div class="stack" style="gap:4px;">
                                        <label class="field-label">
                                            {if public_disc_off { "Magnet URI (External / Public Backends Only)" } else { "Or Magnet URI" }}
                                        </label>
                                        <input
                                            type="text"
                                            placeholder="magnet:?xt=urn:btih:..."
                                            prop:value=move || magnet_in.get()
                                            on:input=move |ev| magnet_in.set(event_target_value(&ev))
                                        />
                                    </div>
                                    <input
                                        type="text"
                                        placeholder="Category (optional, e.g. tv-sonarr)"
                                        prop:value=move || cat_in.get()
                                        on:input=move |ev| cat_in.set(event_target_value(&ev))
                                    />
                                    <label class="check-row">
                                        <input
                                            type="checkbox"
                                            prop:checked=move || paused_in.get()
                                            on:change=move |ev| paused_in.set(event_target_checked(&ev))
                                        />
                                        <span>"Start paused"</span>
                                    </label>
                                    <button
                                        class="btn primary"
                                        type="button"
                                        disabled=move || torrent_reading.get()
                                        on:click=move |_| {
                                            let b64 = torrent_b64.get_untracked();
                                            let m = magnet_in.get_untracked();
                                            let m_trim = m.trim();
                                            let c = cat_in.get_untracked();
                                            let c_trim = c.trim();
                                            let paused = paused_in.get_untracked();

                                            let mut body = serde_json::Map::new();
                                            if let Some(encoded) = b64.filter(|s| !s.is_empty()) {
                                                body.insert("torrent_base64".to_string(), Value::String(encoded));
                                            } else if m_trim.len() >= 7 && m_trim[..7].eq_ignore_ascii_case("magnet:") {
                                                body.insert("magnet".to_string(), Value::String(m_trim.to_string()));
                                            } else if !m_trim.is_empty() {
                                                app.toast("warn", "Enter a valid magnet: URI or upload a .torrent file");
                                                return;
                                            } else {
                                                app.toast("warn", "Upload a .torrent file or enter a magnet: URI");
                                                return;
                                            }
                                            if !c_trim.is_empty() {
                                                body.insert("category".to_string(), Value::String(c_trim.to_string()));
                                            }
                                            if paused {
                                                body.insert("paused".to_string(), Value::Bool(true));
                                            }

                                            spawn_local(async move {
                                                match api_post("/api/v1/transfers", Value::Object(body)).await {
                                                    Ok(_) => {
                                                        add_open.set(false);
                                                        magnet_in.set(String::new());
                                                        cat_in.set(String::new());
                                                        paused_in.set(false);
                                                        torrent_b64.set(None);
                                                        torrent_filename.set(String::new());
                                                        app.toast("ok", "Transfer added");
                                                        app.trigger_refresh();
                                                    }
                                                    Err(e) => app.toast("danger", e.to_string()),
                                                }
                                            });
                                        }
                                    >"Add Transfer"</button>
                                </div>
                            </div>
                        </div>
                    }
                }}
            </Show>
        </div>
    }
}

#[component]
fn WantedWorkspace() -> impl IntoView {
    let app = expect_context::<AppState>();
    let sub = RwSignal::new("missing".to_string()); // missing | cutoff | unreleased | subtitles | queue
    let rows = RwSignal::new(Vec::<Value>::new());

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let cur = sub.get();
        if cur == "subtitles" {
            return;
        }
        spawn_local(async move {
            let ep = match cur.as_str() {
                "cutoff" => "/api/v1/wanted/cutoff",
                "unreleased" => "/api/v1/wanted/unreleased",
                "queue" => "/api/v1/activity/queue",
                _ => "/api/v1/wanted/missing",
            };
            if let Ok(v) = api_get(ep).await {
                let list = if let Some(a) = v.as_array() {
                    a.clone()
                } else {
                    arr_field(&v, &["items", "records", "queue"]).to_vec()
                };
                rows.set(list);
            }
        });
    });

    view! {
        <div class="page-wrap">
            <div class="toolbar">
                <div class="segmented">
                    {["missing", "cutoff", "unreleased", "subtitles", "queue"].into_iter().map(|s| {
                        let lbl = match s { "cutoff" => "Cutoff Unmet", "unreleased" => "Unreleased", "subtitles" => "Subtitles", "queue" => "Queue", _ => "Missing" };
                        let is_sub = s == "subtitles";
                        view! {
                            <Show when=move || !is_sub || app.is_module_compiled("media-subtitles")>
                                <button class=move || if sub.get() == s { "seg-btn active" } else { "seg-btn" } type="button" on:click=move |_| sub.set(s.to_string())>{lbl}</button>
                            </Show>
                        }
                    }).collect_view()}
                </div>
                <Show when=move || app.is_module_compiled("media-subtitles")>
                    <button
                        class="btn sm"
                        type="button"
                        disabled=move || !app.is_module_running("media-subtitles")
                        on:click=move |_| {
                            spawn_local(async move {
                                match api_post("/api/v1/subtitles/scan", json!({ "dry_run": true })).await {
                                    Ok(_) => {
                                        app.toast("ok", "Subtitle dry-run scan complete");
                                        app.trigger_refresh();
                                    }
                                    Err(e) => app.toast("danger", e.to_string()),
                                }
                            });
                        }
                    >"Scan Subtitles (Dry-Run)"</button>
                </Show>
            </div>

            {move || {
                if sub.get() == "subtitles" {
                    return render_subtitles_wanted_panel(app);
                }
                let list = rows.get();
                if list.is_empty() {
                    return view! { <EmptyState title="Queue is clear".to_string() /> }.into_any();
                }
                view! {
                    <div class="table-wrap">
                        <table>
                            <thead><tr><th>"Title"</th><th>"Detail"</th><th>"Action"</th></tr></thead>
                            <tbody>
                                {list.into_iter().map(|r| {
                                    let id = s_field(&r, &["catalog_item_id", "catalog_id", "item_id", "id"]).to_string();
                                    let node_id = s_field(&r, &["node_id"]).to_string();
                                    let title = s_field(&r, &["series_title", "title"]).to_string();
                                    let det_base = schedule_detail_str(&r);
                                    let air_d = schedule_date_str(&r);
                                    let qual = s_field(&r, &["current_quality", "quality_profile", "availability_label", "availability_state"]);
                                    let extra = s_field(&r, &["reason", "status", "language"]);
                                    let mut det_parts: Vec<String> = Vec::new();
                                    if !det_base.is_empty() {
                                        det_parts.push(det_base);
                                    }
                                    if !air_d.is_empty() {
                                        det_parts.push(air_d);
                                    }
                                    if !qual.is_empty() {
                                        det_parts.push(qual.to_string());
                                    } else if !extra.is_empty() {
                                        det_parts.push(extra.to_string());
                                    }
                                    let detail = det_parts.join(" · ");
                                    let id_s = id.clone();
                                    let t_s = title.clone();
                                    let nid = if node_id.is_empty() { None } else { Some(node_id) };
                                    view! {
                                        <tr>
                                            <td><SensitiveText text=title /></td>
                                            <td class="field-hint">{detail}</td>
                                            <td>
                                                {(!id_s.is_empty()).then(|| view! {
                                                    <button class="btn xs primary" type="button" on:click=move |_| {
                                                        app.isearch_target.set(Some(ISearchTarget {
                                                            item_id: id_s.clone(),
                                                            title: t_s.clone(),
                                                            query: t_s.clone(),
                                                            node_id: nid.clone(),
                                                        }));
                                                    }>"Search"</button>
                                                })}
                                            </td>
                                        </tr>
                                    }
                                }).collect_view()}
                            </tbody>
                        </table>
                    </div>
                }.into_any()
            }}
        </div>
    }
}

fn render_subtitles_wanted_panel(app: AppState) -> AnyView {
    let mode = RwSignal::new("wanted".to_string());
    let rows = RwSignal::new(Vec::<Value>::new());
    let search_target = RwSignal::new(Option::<(String, String, Value)>::None);
    let local_tick = RwSignal::new(0u64);

    Effect::new(move |_| {
        let _t = app.refresh_tick.get();
        let _lt = local_tick.get();
        let m = mode.get();
        if !app.is_module_running("media-subtitles") {
            rows.set(Vec::new());
            return;
        }
        spawn_local(async move {
            let ep = match m.as_str() {
                "history" => "/api/v1/subtitles/history?limit=100",
                "blacklist" => "/api/v1/subtitles/blacklist",
                _ => "/api/v1/subtitles/wanted",
            };
            match api_get(ep).await {
                Ok(v) => {
                    let list = if let Some(a) = v.as_array() {
                        a.clone()
                    } else {
                        arr_field(&v, &["items", "records"]).to_vec()
                    };
                    rows.set(list);
                }
                Err(e) => app.toast("danger", format!("Failed to load subtitles {m}: {e}")),
            }
        });
    });

    let chips = k::dyn_v(Box::new(move || {
        let cur = mode.get();
        let btns: Vec<AnyView> = [("wanted", "Wanted"), ("history", "History"), ("blacklist", "Blacklist")]
            .into_iter()
            .map(|(m, lbl)| {
                k::btn(
                    if cur == m { "chip active" } else { "chip" },
                    lbl,
                    Box::new(move || mode.set(m.to_string())),
                )
            })
            .collect();
        k::div("chip-bar", btns)
    }));

    k::div(
        "stack",
        vec![
            chips,
            k::show_if(
                Box::new(move || !app.is_module_running("media-subtitles")),
                Box::new(|| {
                    view! {
                        <EmptyState
                            title="Subtitles module disabled".to_string()
                            detail="Enable media-subtitles in Settings -> Setup to inspect wanted subtitles, history, and blacklist.".to_string()
                        />
                    }.into_any()
                }),
            ),
            k::dyn_v(Box::new(move || {
                let Some((stitle, sitem_id, sr)) = search_target.get() else {
                    return ().into_any();
                };
                let heading = format!("Subtitle Search — {stitle} ({})", arr_field(&sr, &["candidates"]).len());
                k::render_sub_candidates(
                    app,
                    heading,
                    sitem_id,
                    &sr,
                    local_tick,
                    Box::new(move || search_target.set(None)),
                )
            })),
            k::dyn_v(Box::new(move || {
                if !app.is_module_running("media-subtitles") {
                    return ().into_any();
                }
                let m = mode.get();
                let list = rows.get();
                if list.is_empty() {
                    let empty = match m.as_str() {
                        "history" => "No subtitle history recorded yet",
                        "blacklist" => "Subtitle blacklist is empty",
                        _ => "No missing or unsynced subtitles",
                    };
                    return view! { <EmptyState title=empty.to_string() /> }.into_any();
                }
                match m.as_str() {
                    "history" => {
                        let trows: Vec<Vec<AnyView>> = list
                            .into_iter()
                            .map(|h| {
                                let act = s_field(&h, &["action"]).to_string();
                                let cls = if act == "blacklisted" || act == "deleted" { "badge warn" } else { "badge ok" };
                                let prov = s_field(&h, &["provider"]);
                                let score = i_field(&h, &["score"]);
                                let sync = s_field(&h, &["sync_engine"]);
                                vec![
                                    k::span(cls, act),
                                    k::span("badge", s_field(&h, &["language"]).to_string()),
                                    k::span("", if prov.is_empty() { "—".to_string() } else { prov.to_string() }),
                                    k::span("mono", if score > 0 { format!("{score}%") } else { "—".to_string() }),
                                    k::span("mono", if sync.is_empty() { "—".to_string() } else { sync.to_string() }),
                                    k::span("mono", short_iso_time(s_field(&h, &["created_at"]))),
                                ]
                            })
                            .collect();
                        k::table(&["Action", "Lang", "Provider", "Score", "Sync", "Time"], trows, "")
                    }
                    "blacklist" => {
                        let trows: Vec<Vec<AnyView>> = list
                            .into_iter()
                            .map(|b| {
                                vec![
                                    k::span("", s_field(&b, &["provider"]).to_string()),
                                    k::span("badge", s_field(&b, &["language"]).to_string()),
                                    k::span("mono trunc sensitive-text", s_field(&b, &["release_name", "provider_sub_id"]).to_string()),
                                    k::span("field-hint", s_field(&b, &["reason"]).to_string()),
                                    k::span("mono", short_iso_time(s_field(&b, &["created_at"]))),
                                ]
                            })
                            .collect();
                        k::table(&["Provider", "Lang", "Release / Sub ID", "Reason", "Time"], trows, "")
                    }
                    _ => {
                        let trows: Vec<Vec<AnyView>> = list
                            .into_iter()
                            .map(|r| {
                                let cid = s_field(&r, &["catalog_item_id", "item_id", "id"]).to_string();
                                let fid = s_field(&r, &["media_file_id"]).to_string();
                                let title = s_field(&r, &["title", "series_title"]).to_string();
                                let slots = arr_field(&r, &["missing_slots"]);
                                let unsynced = arr_field(&r, &["unsynced_track_ids"]).len();
                                let first_lang = slots
                                    .first()
                                    .map(|s| s_field(s, &["lang"]))
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or("en")
                                    .to_string();
                                let mut parts: Vec<String> = slots
                                    .iter()
                                    .map(|ms| {
                                        let ml = s_field(ms, &["lang"]);
                                        if b_field(ms, &["is_upgrade"]) { format!("Upgrade:{ml}") } else { format!("Missing:{ml}") }
                                    })
                                    .collect();
                                if unsynced > 0 {
                                    parts.push(format!("{unsynced} unsynced"));
                                }
                                let summary = parts.join(" · ");
                                let mut acts: Vec<AnyView> = Vec::new();
                                if !cid.is_empty() {
                                    let id_c = cid.clone();
                                    let f_c = fid.clone();
                                    let title_c = title.clone();
                                    acts.push(k::btn("btn xs primary", "Search", Box::new(move || {
                                        let id_s = id_c.clone();
                                        let f_s = f_c.clone();
                                        let t_s = title_c.clone();
                                        spawn_local(async move {
                                            let body = if f_s.is_empty() { json!({}) } else { json!({ "file_id": f_s }) };
                                            match api_post(&format!("/api/v1/subtitles/items/{}/search", url_encode(&id_s)), body).await {
                                                Ok(v) => {
                                                    let cnt = arr_field(&v, &["candidates"]).len();
                                                    search_target.set(Some((t_s, id_s, v)));
                                                    app.toast("ok", format!("Found {cnt} subtitle candidate(s)"));
                                                }
                                                Err(e) => app.toast("danger", e.to_string()),
                                            }
                                        });
                                    })));
                                }
                                if !fid.is_empty() {
                                    let cid_dl = cid.clone();
                                    let fid_dl = fid;
                                    acts.push(k::btn("btn xs", "Download", Box::new(move || {
                                        spawn_mutation(
                                            app,
                                            "POST",
                                            format!("/api/v1/subtitles/files/{}/download", url_encode(&fid_dl)),
                                            Some(json!({ "catalog_item_id": cid_dl, "media_file_id": fid_dl, "language": first_lang })),
                                            "Subtitle download queued",
                                            Some(local_tick),
                                        );
                                    })));
                                }
                                if !cid.is_empty() {
                                    let cid_det = cid;
                                    acts.push(k::btn("btn xs", "Tracks", Box::new(move || {
                                        app.detail_target.set(Some(DetailTarget {
                                            item_id: cid_det.clone(),
                                            initial_tab: "subtitles".to_string(),
                                        }));
                                    })));
                                }
                                vec![
                                    k::span("sensitive-text", title),
                                    k::span("field-hint", summary),
                                    k::div("flex", acts),
                                ]
                            })
                            .collect();
                        k::table(&["Title", "Missing / Status", "Actions"], trows, "")
                    }
                }
            })),
        ],
    )
}

#[component]
fn CrossSeedWorkspace() -> impl IntoView {
    let app = expect_context::<AppState>();
    let status = RwSignal::new(Value::Null);
    let diag = RwSignal::new(Value::Null);
    let matches = RwSignal::new(Vec::<Value>::new());

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/crossseed/status").await {
                status.set(v);
            }
            if let Ok(v) = api_get("/api/v1/crossseed/link-diagnostics").await {
                diag.set(v);
            }
            if let Ok(v) = api_get("/api/v1/crossseed/matches").await {
                matches.set(arr_field(&v, &["matches", "items"]).to_vec());
            }
        });
    });

    view! {
        <div class="page-wrap">
            <div class="toolbar">
                <div class="toolbar-group">
                    <button class="btn sm" type="button" on:click=move |_| {
                        spawn_local(async move {
                            match api_post("/api/v1/crossseed/search", json!({ "dry_run": true })).await {
                                Ok(_) => {
                                    app.toast("ok", "Cross-seed dry-run search complete");
                                    app.trigger_refresh();
                                }
                                Err(e) => app.toast("danger", format!("Cross-seed dry-run failed: {e}")),
                            }
                        });
                    }>"Run Search (Dry-Run)"</button>
                    <button class="btn sm primary" type="button" on:click=move |_| {
                        app.danger_confirm.set(Some(crate::state::DangerConfirmReq {
                            title: "Execute Live Cross-Seed Search & Inject".to_string(),
                            subtitle: "Injects matched .torrent entries into target clients".to_string(),
                            blast_summary: "Matches piece/size hashes across configured indexers and injects paused/linked cross-seed torrents.".to_string(),
                            confirm_label: "Run Live Cross-Seed".to_string(),
                            endpoint: "/api/v1/crossseed/search".to_string(),
                            method: "POST".to_string(),
                            payload: json!({ "dry_run": false }),
                            on_done_msg: "Live cross-seed run completed".to_string(),
                        }));
                    }>"Run Search (Live)"</button>
                </div>
            </div>

            {move || {
                let st = status.get();
                let d = diag.get();
                let counts = st.get("counts");
                let saved_bytes = counts
                    .map(|c| i_field(c, &["saved_bytes"]))
                    .unwrap_or(0)
                    .max(0) as u64;
                let total_matched = counts
                    .map(|c| i_field(c, &["total_matched"]))
                    .unwrap_or(0)
                    .max(matches.get().len() as i64);
                let safe = b_field(&d, &["all_hardlink_safe", "ok", "safe"]);
                let link_type = s_field(&d, &["link_type"]);
                let cursor = st.get("search_cursor");
                let pending = cursor.map(|c| i_field(c, &["pending_targets"])).unwrap_or(0);
                let total_targets = cursor.map(|c| i_field(c, &["total_targets"])).unwrap_or(0);
                let enabled = app.is_module_running("cross-seed")
                    || app.is_module_running("crossseed")
                    || b_field(&st, &["enabled"]);
                let saved_det = if saved_bytes > 0 {
                    format!("{} hardlink-saved", fmt_bytes(saved_bytes))
                } else {
                    "Zero extra disk usage".to_string()
                };
                let safe_det = if link_type.is_empty() {
                    "Device boundary check".to_string()
                } else {
                    link_type.to_string()
                };
                let status_det = if total_targets > 0 {
                    format!("{pending}/{total_targets} targets pending")
                } else {
                    "Scheduler ready".to_string()
                };
                view! {
                    <div class="kpi-grid">
                        <KpiCard
                            label="Cross-Seed Matches".to_string()
                            value=total_matched.to_string()
                            detail=saved_det
                        />
                        <KpiCard
                            label="Hardlink Safety".to_string()
                            value={if safe { "Verified".to_string() } else { "Check".to_string() }}
                            detail=safe_det
                        />
                        <KpiCard
                            label="Status".to_string()
                            value={if enabled { "Active".to_string() } else { "Disabled".to_string() }}
                            detail=status_det
                        />
                    </div>
                }
            }}

            <div class="card">
                <div class="card-title">"Cross-Seed Matches"</div>
                {move || {
                    let list = matches.get();
                    if list.is_empty() {
                        return view! { <EmptyState title="No cross-seed matches logged yet".to_string() /> }.into_any();
                    }
                    view! {
                        <div class="table-wrap">
                            <table>
                                <thead><tr><th>"Release"</th><th>"Tracker"</th><th>"Mode"</th><th>"Status"</th></tr></thead>
                                <tbody>
                                    {list.into_iter().map(|m| {
                                        view! {
                                            <tr>
                                                <td><SensitiveText text=s_field(&m, &["release_title", "title"]).to_string() /></td>
                                                <td class="sensitive-text">{s_field(&m, &["tracker", "indexer"]).to_string()}</td>
                                                <td><span class="badge">{s_field(&m, &["match_mode", "mode"]).to_string()}</span></td>
                                                <td><span class="badge ok">{s_field(&m, &["status"]).to_string()}</span></td>
                                            </tr>
                                        }
                                    }).collect_view()}
                                </tbody>
                            </table>
                        </div>
                    }.into_any()
                }}
            </div>
        </div>
    }
}

#[component]
fn HistoryWorkspace() -> impl IntoView {
    let app = expect_context::<AppState>();
    let history = RwSignal::new(Vec::<Value>::new());
    let blocklist = RwSignal::new(Vec::<Value>::new());
    let mode = RwSignal::new("history".to_string());

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/activity/history").await {
                history.set(arr_field(&v, &["records", "items", "history"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/activity/blocklist").await {
                blocklist.set(arr_field(&v, &["records", "items", "blocklist"]).to_vec());
            }
        });
    });

    view! {
        <div class="page-wrap">
            <div class="segmented">
                <button class=move || if mode.get() == "history" { "seg-btn active" } else { "seg-btn" } type="button" on:click=move |_| mode.set("history".to_string())>"Grab & Import History"</button>
                <button class=move || if mode.get() == "blocklist" { "seg-btn active" } else { "seg-btn" } type="button" on:click=move |_| mode.set("blocklist".to_string())>"Blocklist"</button>
            </div>
            <div class="card">
                {move || {
                    let list = if mode.get() == "blocklist" { blocklist.get() } else { history.get() };
                    if list.is_empty() {
                        return view! { <EmptyState title="No entries recorded".to_string() /> }.into_any();
                    }
                    view! {
                        <div class="table-wrap">
                            <table>
                                <thead><tr><th>"Release"</th><th>"Indexer"</th><th>"Event / Reason"</th><th>"Time"</th></tr></thead>
                                <tbody>
                                    {list.into_iter().map(|it| {
                                        let outcome = s_field(&it, &["outcome", "event_type", "status"]);
                                        let reason = s_field(&it, &["reason"]);
                                        let ev_txt = if !outcome.is_empty() && !reason.is_empty() {
                                            format!("{outcome} · {reason}")
                                        } else if !outcome.is_empty() {
                                            outcome.to_string()
                                        } else {
                                            reason.to_string()
                                        };
                                        view! {
                                            <tr>
                                                <td><SensitiveText text=s_field(&it, &["release_title", "title"]).to_string() /></td>
                                                <td class="sensitive-text">{s_field(&it, &["indexer_id", "indexer", "indexer_name"]).to_string()}</td>
                                                <td>{ev_txt}</td>
                                                <td class="mono">{short_iso_time(s_field(&it, &["created_at", "grabbed_at", "date"]))}</td>
                                            </tr>
                                        }
                                    }).collect_view()}
                                </tbody>
                            </table>
                        </div>
                    }.into_any()
                }}
            </div>
        </div>
    }
}
