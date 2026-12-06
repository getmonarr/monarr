use crate::api::{
    api_delete, api_get, api_post, api_put, arr_field, b_field, copy_to_clipboard, f_field,
    format_event_summary, i_field, s_field, short_iso_time, url_encode, window,
};
use crate::components::icons::{Icon, IconKind};
use crate::components::primitives::{
    EmptyState, KpiCard, SensitiveText, StatusBadge, StructuredData,
};
use crate::state::{AppState, DangerConfirmReq, LiveTvSubTab, OpsTab, Route, SettingsTab};
use leptos::prelude::*;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

// ---------------------------------------------------------------------------
// Pure-Rust Fixed-Row Viewport Virtualizer (~65 LOC, ~25-30 DOM rows for 10k+)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
struct VirtualWindow {
    start: usize,
    end: usize,
    top_pad_px: f64,
    bottom_pad_px: f64,
    row_h: f64,
}

fn calc_virtual_window(
    total: usize,
    scroll_top: f64,
    viewport_h: f64,
    row_h: f64,
    overscan: usize,
) -> VirtualWindow {
    if total == 0 || row_h <= 0.0 {
        return VirtualWindow {
            start: 0,
            end: 0,
            top_pad_px: 0.0,
            bottom_pad_px: 0.0,
            row_h: row_h.max(1.0),
        };
    }
    let first_visible = (scroll_top.max(0.0) / row_h).floor() as usize;
    let visible_count = (viewport_h / row_h).ceil() as usize + 1;
    let start = first_visible.saturating_sub(overscan).min(total);
    let end = (first_visible + visible_count + overscan).min(total);
    let top_pad_px = (start as f64) * row_h;
    let bottom_pad_px = (total.saturating_sub(end) as f64) * row_h;
    VirtualWindow {
        start,
        end,
        top_pad_px,
        bottom_pad_px,
        row_h,
    }
}

fn on_virtual_scroll(sig: RwSignal<f64>) -> impl Fn(web_sys::Event) + Copy {
    move |ev: web_sys::Event| {
        if let Some(el) = ev
            .current_target()
            .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
        {
            sig.set(el.scroll_top() as f64);
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers: Bitrate, Timestamps, Adult Filtering & Priority Moves
// ---------------------------------------------------------------------------

fn fmt_bitrate(bps: u64) -> String {
    if bps == 0 {
        return "0 kbps".to_string();
    }
    if bps >= 1_000_000 {
        format!("{:.2} Mbps", (bps as f64) / 1_000_000.0)
    } else if bps >= 1_000 {
        format!("{:.0} kbps", (bps as f64) / 1_000.0)
    } else {
        format!("{bps} bps")
    }
}

fn now_epoch_secs() -> i64 {
    (js_sys::Date::now() / 1000.0).floor() as i64
}

fn fmt_epoch_hm(epoch: i64) -> String {
    let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64((epoch as f64) * 1000.0));
    format!("{:02}:{:02}", d.get_hours(), d.get_minutes())
}

fn fmt_epoch_date(epoch: i64) -> String {
    if epoch <= 0 {
        return "—".to_string();
    }
    let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64((epoch as f64) * 1000.0));
    format!(
        "{:04}-{:02}-{:02}",
        d.get_full_year(),
        d.get_month() + 1,
        d.get_date()
    )
}

fn expiry_badge(exp_epoch: i64) -> (&'static str, String) {
    if exp_epoch <= 0 {
        return ("info", "No expiry".to_string());
    }
    let diff = exp_epoch - now_epoch_secs();
    if diff <= 0 {
        ("danger", format!("Expired {}", fmt_epoch_date(exp_epoch)))
    } else if diff <= 7 * 86400 {
        let days = (diff / 86400).max(1);
        ("warn", format!("Expires in {days}d"))
    } else {
        ("ok", format!("Exp {}", fmt_epoch_date(exp_epoch)))
    }
}

fn adult_group_ids(groups: &[Value]) -> BTreeSet<String> {
    groups
        .iter()
        .filter(|g| b_field(g, &["is_adult", "adult"]))
        .map(|g| s_field(g, &["id"]).to_string())
        .filter(|id| !id.is_empty())
        .collect()
}

fn is_channel_adult(ch: &Value, adult_groups: &BTreeSet<String>) -> bool {
    if b_field(ch, &["is_adult", "adult"]) {
        return true;
    }
    let gid = s_field(ch, &["group_id"]);
    !gid.is_empty() && adult_groups.contains(gid)
}

fn reorder_vec<T>(items: &mut Vec<T>, from: usize, to: usize) {
    if from < items.len() && to < items.len() && from != to {
        let item = items.remove(from);
        items.insert(to, item);
    }
}

fn current_origin() -> String {
    window()
        .location()
        .origin()
        .unwrap_or_else(|_| "http://localhost:8787".to_string())
}

// ---------------------------------------------------------------------------
// Root Workspace: 4 Segmented Sub-Views inside Operations -> Live TV
// ---------------------------------------------------------------------------

#[component]
pub fn LiveTvWorkspace(sub: Signal<LiveTvSubTab>) -> impl IntoView {
    let app = expect_context::<AppState>();
    let module_unavail = RwSignal::new(false);

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        if !app.is_module_compiled("live-tv") {
            module_unavail.set(true);
            return;
        }
        spawn_local(async move {
            match api_get("/api/v1/livetv/telemetry").await {
                Ok(_) => module_unavail.set(false),
                Err(e) if e.status == 503 => module_unavail.set(true),
                Err(_) => {}
            }
        });
    });

    view! {
        <div class="page-wrap">
            <div class="toolbar">
                <div class="toolbar-group">
                    <div class="segmented" role="tablist" aria-label="Live TV Views">
                        {[
                            (LiveTvSubTab::Dashboard, "Dashboard"),
                            (LiveTvSubTab::Studio, "Channel & Stream Studio"),
                            (LiveTvSubTab::Guide, "EPG Guide & Matcher"),
                            (LiveTvSubTab::Endpoints, "Sources & Endpoints"),
                        ]
                        .into_iter()
                        .map(|(t, lbl)| {
                            view! {
                                <button
                                    class=move || if sub.get() == t { "seg-btn active" } else { "seg-btn" }
                                    type="button"
                                    role="tab"
                                    aria-selected=move || if sub.get() == t { "true" } else { "false" }
                                    on:click=move |_| app.navigate(Route::Ops(OpsTab::LiveTv(t)))
                                >
                                    {lbl}
                                </button>
                            }
                        })
                        .collect_view()}
                    </div>
                </div>
                <div class="toolbar-group">
                    {move || {
                        let live = app.livetv_telemetry.get();
                        let active = i_field(&live, &["active_channels"]);
                        let viewers = i_field(&live, &["active_clients"]);
                        let tone = if active > 0 { "ok" } else { "info" };
                        view! {
                            <StatusBadge tone=tone label=format!("{active} live · {viewers} viewers") />
                        }
                    }}
                    <button
                        class="btn sm"
                        type="button"
                        on:click=move |_| app.trigger_refresh()
                    >
                        <Icon kind=IconKind::Refresh size=14 />
                        <span>"Refresh"</span>
                    </button>
                </div>
            </div>

            <Show when=move || module_unavail.get()>
                <div class="banner warn" role="alert">
                    <div class="flex wrap">
                        <StatusBadge tone="warn" label="Live TV Module Unavailable".to_string() />
                        <span class="field-hint">
                            "Enable [live_tv] in configuration or start the live-tv module to manage IPTV streams, EPG, and HDHomeRun/XC endpoints."
                        </span>
                    </div>
                    <button
                        class="btn sm primary"
                        type="button"
                        on:click=move |_| app.navigate(Route::Settings(SettingsTab::Setup))
                    >
                        "Open Setup & Modules"
                    </button>
                </div>
            </Show>

            {move || match sub.get() {
                LiveTvSubTab::Dashboard => view! { <LiveTvDashboard /> }.into_any(),
                LiveTvSubTab::Studio => view! { <LiveTvStudio /> }.into_any(),
                LiveTvSubTab::Guide => view! { <LiveTvGuide /> }.into_any(),
                LiveTvSubTab::Endpoints => view! { <LiveTvEndpoints /> }.into_any(),
            }}
        </div>
    }
}

// ---------------------------------------------------------------------------
// Sub-View 1: Live Dashboard (KPIs, Provider Health & Slots, Live Sessions)
// ---------------------------------------------------------------------------

#[component]
fn LiveTvDashboard() -> impl IntoView {
    let app = expect_context::<AppState>();
    let telemetry = RwSignal::new(Value::Null);
    let sessions = RwSignal::new(Vec::<Value>::new());
    let sources = RwSignal::new(Vec::<Value>::new());
    let syncing_id = RwSignal::new(Option::<String>::None);

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let _ev = app.livetv_event_tick.get();
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/livetv/telemetry").await {
                telemetry.set(v);
            }
            if let Ok(v) = api_get("/api/v1/livetv/sessions").await {
                sessions.set(arr_field(&v, &["sessions", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/livetv/sources").await {
                sources.set(arr_field(&v, &["sources", "items"]).to_vec());
            }
        });
    });

    let kpi_stats = move || {
        let snap = telemetry.get();
        let live = app.livetv_telemetry.get();
        let srcs = sources.get();

        let active_ch = if !live.is_null() {
            i_field(&live, &["active_channels"])
        } else {
            i_field(&snap, &["active_channels"])
        };
        let max_ch = i_field(&snap, &["max_active_channels"]).max(4);

        let active_cl = if !live.is_null() {
            i_field(&live, &["active_clients"])
        } else {
            i_field(&snap, &["active_clients", "connected_clients"])
        };
        let max_cl = i_field(&snap, &["max_total_clients"]).max(16);

        let bps = if !live.is_null() {
            i_field(&live, &["total_bitrate_bps"]).max(0) as u64
        } else {
            i_field(&snap, &["total_bitrate_bps"]).max(0) as u64
        };

        let total_slots: i64 = {
            let from_snap = i_field(&snap, &["total_provider_slots", "provider_slots_total"]);
            if from_snap > 0 {
                from_snap
            } else {
                srcs.iter()
                    .filter(|s| b_field(s, &["enabled"]))
                    .map(|s| i_field(s, &["max_connections"]).max(0))
                    .sum()
            }
        };
        let used_slots =
            i_field(&snap, &["used_provider_slots", "provider_slots_used"]).max(active_ch);

        (
            active_ch,
            max_ch,
            active_cl,
            max_cl,
            bps,
            used_slots,
            total_slots,
        )
    };

    view! {
        <div class="stack">
            {move || {
                let (ach, mch, acl, mcl, bps, uslots, tslots) = kpi_stats();
                let ch_tone = if ach >= mch { "warn" } else { "" };
                let slot_tone = if tslots > 0 && uslots >= tslots { "danger" } else { "" };
                view! {
                    <div class="kpi-grid">
                        <KpiCard
                            label="Active Channels".to_string()
                            value=format!("{ach}")
                            detail=format!("Cap: {mch} concurrent channels")
                            tone=ch_tone
                        />
                        <KpiCard
                            label="Connected Viewers".to_string()
                            value=format!("{acl}")
                            detail=format!("Cap: {mcl} total client sessions")
                        />
                        <KpiCard
                            label="Aggregate Bitrate".to_string()
                            value=fmt_bitrate(bps)
                            detail="Live 1-to-N proxy fan-out".to_string()
                        />
                        <KpiCard
                            label="Provider Slots".to_string()
                            value=format!("{uslots} / {tslots}")
                            detail="Shared upstream provider semaphore".to_string()
                            tone=slot_tone
                        />
                    </div>
                }
            }}

            <section class="card">
                <div class="card-head">
                    <div>
                        <div class="card-title">"Provider Account Health & Slot Utilization"</div>
                        <div class="card-sub">"Upstream IPTV sources, expiration status, and connection semaphore headroom"</div>
                    </div>
                    <button
                        class="btn sm"
                        type="button"
                        on:click=move |_| app.navigate(Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Endpoints)))
                    >
                        "Manage Sources"
                    </button>
                </div>

                {move || {
                    let list = sources.get();
                    if list.is_empty() {
                        return view! {
                            <EmptyState
                                title="No Live TV sources configured".to_string()
                                detail="Add an M3U or Xtream Codes provider under Sources & Endpoints to ingest channels.".to_string()
                            />
                        }
                        .into_any();
                    }
                    let snap = telemetry.get();
                    let slot_map = arr_field(&snap, &["provider_slots", "sources"]);
                    view! {
                        <div class="auto-grid">
                            {list.into_iter().map(|src| {
                                let id = s_field(&src, &["id"]).to_string();
                                let id_sync = id.clone();
                                let id_cmp = id.clone();
                                let name = s_field(&src, &["name"]).to_string();
                                let kind = s_field(&src, &["kind"]).to_ascii_uppercase();
                                let host = s_field(&src, &["host_hint"]).to_string();
                                let enabled = b_field(&src, &["enabled"]);
                                let max_conn = i_field(&src, &["max_connections"]).max(1);
                                let up_max = i_field(&src, &["upstream_max_conns"]);
                                let streams = i_field(&src, &["last_sync_streams"]);
                                let exp_at = i_field(&src, &["account_expires_at"]);
                                let acc_status = s_field(&src, &["account_status"]).to_string();
                                let last_err = s_field(&src, &["last_error"]).to_string();
                                let last_sync = short_iso_time(s_field(&src, &["last_sync_at"]));

                                let used = slot_map
                                    .iter()
                                    .find(|s| s_field(s, &["source_id", "id"]) == id)
                                    .map(|s| i_field(s, &["active", "used", "in_use"]).max(0))
                                    .unwrap_or(0);
                                let pct = ((used as f64 / max_conn as f64) * 100.0).clamp(0.0, 100.0);
                                let fill_cls = if pct >= 95.0 {
                                    "progress-fill danger"
                                } else if pct >= 75.0 {
                                    "progress-fill warn"
                                } else {
                                    "progress-fill ok"
                                };
                                let (exp_tone, exp_lbl) = expiry_badge(exp_at);
                                let health_tone = if !enabled {
                                    "info"
                                } else if !last_err.is_empty()
                                    || acc_status.eq_ignore_ascii_case("expired")
                                    || acc_status.eq_ignore_ascii_case("banned")
                                {
                                    "danger"
                                } else {
                                    "ok"
                                };
                                let health_lbl = if !enabled {
                                    "Disabled".to_string()
                                } else if !last_err.is_empty() {
                                    "Error".to_string()
                                } else if !acc_status.is_empty() {
                                    acc_status
                                } else {
                                    "Healthy".to_string()
                                };

                                view! {
                                    <div class="subbox stack">
                                        <div class="row">
                                            <div class="flex" style="min-width:0;">
                                                <strong class="trunc">{name}</strong>
                                                <span class="badge mono">{kind}</span>
                                            </div>
                                            <StatusBadge tone=health_tone label=health_lbl />
                                        </div>
                                        <div class="row field-hint">
                                            <SensitiveText
                                                text={if host.is_empty() { "Vault-sealed URL".to_string() } else { host }}
                                                class="trunc mono".to_string()
                                            />
                                            <StatusBadge tone=exp_tone label=exp_lbl />
                                        </div>
                                        <div class="stack" style="gap:4px;">
                                            <div class="row" style="font-size:12px;">
                                                <span class="field-hint">"Provider Slots"</span>
                                                <span class="mono">
                                                    {if up_max > 0 {
                                                        format!("{used} / {max_conn} (upstream {up_max})")
                                                    } else {
                                                        format!("{used} / {max_conn}")
                                                    }}
                                                </span>
                                            </div>
                                            <div class="progress-track" role="progressbar" aria-valuenow=used.to_string() aria-valuemax=max_conn.to_string()>
                                                <div class=fill_cls style=format!("width:{pct:.1}%;")></div>
                                            </div>
                                        </div>
                                        <div class="row" style="font-size:12px;">
                                            <span class="field-hint">
                                                {format!("{streams} streams · synced {}", if last_sync.is_empty() { "never".to_string() } else { last_sync })}
                                            </span>
                                            <button
                                                class="btn xs"
                                                type="button"
                                                disabled=move || syncing_id.get().as_deref() == Some(id_cmp.as_str())
                                                on:click=move |_| {
                                                    let sid = id_sync.clone();
                                                    syncing_id.set(Some(sid.clone()));
                                                    spawn_local(async move {
                                                        let ep = format!("/api/v1/livetv/sources/{}/sync", url_encode(&sid));
                                                        match api_post(&ep, json!({})).await {
                                                            Ok(_) => {
                                                                app.toast("ok", "Source sync complete");
                                                                app.trigger_refresh();
                                                            }
                                                            Err(e) => app.toast("danger", format!("Sync failed: {e}")),
                                                        }
                                                        syncing_id.set(None);
                                                    });
                                                }
                                            >
                                                "Sync"
                                            </button>
                                        </div>
                                        {(!last_err.is_empty()).then(|| view! {
                                            <div class="field-hint" style="color:var(--danger-fg);">{last_err}</div>
                                        })}
                                    </div>
                                }
                            }).collect_view()}
                        </div>
                    }
                    .into_any()
                }}
            </section>

            <section class="card">
                <div class="card-head">
                    <div>
                        <div class="card-title">"Active Streaming Sessions"</div>
                        <div class="card-sub">"Real-time 1-to-N proxy channels driven by /ws/events with instant Failover, Reconnect, and 2-phase Kick/Kill"</div>
                    </div>
                </div>

                {move || {
                    let incog = app.incognito.get();
                    let list: Vec<Value> = sessions
                        .get()
                        .into_iter()
                        .filter(|s| !(incog && b_field(s, &["is_adult", "adult"])))
                        .collect();
                    if list.is_empty() {
                        return view! {
                            <EmptyState
                                title="No active Live TV streams".to_string()
                                detail="Active channels, bitrates, buffer fill, and connected clients appear here automatically when viewers tune in.".to_string()
                            />
                        }
                        .into_any();
                    }
                    view! {
                        <div class="table-wrap">
                            <table>
                                <thead>
                                    <tr>
                                        <th>"Channel"</th>
                                        <th>"Upstream / State"</th>
                                        <th>"Viewers"</th>
                                        <th>"Bitrate"</th>
                                        <th>"Buffer"</th>
                                        <th>"Failovers"</th>
                                        <th>"Controls"</th>
                                    </tr>
                                </thead>
                                <tbody>
                                    {list.into_iter().map(|sess| {
                                        let ch_id = s_field(&sess, &["channel_id", "id"]).to_string();
                                        let sess_id = s_field(&sess, &["session_id", "id", "channel_id"]).to_string();
                                        let ch_name = s_field(&sess, &["channel_name", "name"]).to_string();
                                        let stream_lbl = s_field(&sess, &["stream_name", "active_stream_id", "stream_id"]).to_string();
                                        let state_lbl = s_field(&sess, &["state", "status"]).to_string();
                                        let viewers = i_field(&sess, &["client_count", "viewers"]);
                                        let bps = i_field(&sess, &["bitrate_bps"]).max(0) as u64;
                                        let buf_pct = f_field(&sess, &["buffer_fill_pct", "buffer_pct"]).clamp(0.0, 100.0);
                                        let failovers = i_field(&sess, &["failover_count", "failovers"]);
                                        let clients = arr_field(&sess, &["clients"]).to_vec();

                                        let ch_failover = ch_id.clone();
                                        let ch_reconnect = ch_id.clone();
                                        let kick_target = sess_id.clone();
                                        let kick_name = ch_name.clone();

                                        let state_tone = match state_lbl.to_ascii_lowercase().as_str() {
                                            "streaming" | "active" => "ok",
                                            "failing_over" | "connecting" | "draining" => "warn",
                                            "exhausted" | "error" => "danger",
                                            _ => "accent",
                                        };

                                        view! {
                                            <tr>
                                                <td>
                                                    <div style="font-weight:600;">
                                                        <SensitiveText text={if ch_name.is_empty() { ch_id.clone() } else { ch_name.clone() }} />
                                                    </div>
                                                    {(!clients.is_empty()).then(|| view! {
                                                        <div class="flex wrap" style="margin-top:4px;gap:4px;">
                                                            {clients.into_iter().map(|cl| {
                                                                let cid = s_field(&cl, &["session_id", "client_session_id", "id"]).to_string();
                                                                let cip = s_field(&cl, &["client_ip", "ip", "remote_ip"]).to_string();
                                                                let cname = s_field(&cl, &["client_name", "username", "token_prefix"]).to_string();
                                                                let lbl = if !cname.is_empty() && !cip.is_empty() {
                                                                    format!("{cname} ({cip})")
                                                                } else if !cname.is_empty() {
                                                                    cname
                                                                } else if !cip.is_empty() {
                                                                    cip
                                                                } else {
                                                                    cid.clone()
                                                                };
                                                                let cid_kick = cid.clone();
                                                                let lbl_kick = lbl.clone();
                                                                view! {
                                                                    <button
                                                                        class="chip"
                                                                        type="button"
                                                                        title="Kick this client session"
                                                                        on:click=move |_| {
                                                                            app.danger_confirm.set(Some(DangerConfirmReq {
                                                                                title: "Kick Live TV Client".to_string(),
                                                                                subtitle: lbl_kick.clone(),
                                                                                blast_summary: format!("Immediately disconnects client session {cid_kick} without stopping other viewers."),
                                                                                confirm_label: "Kick Client".to_string(),
                                                                                endpoint: format!("/api/v1/livetv/sessions/{}/kick", url_encode(&cid_kick)),
                                                                                method: "POST".to_string(),
                                                                                payload: json!({}),
                                                                                on_done_msg: "Client session kicked".to_string(),
                                                                            }));
                                                                        }
                                                                    >
                                                                        <SensitiveText text=lbl />
                                                                        <span>"×"</span>
                                                                    </button>
                                                                }
                                                            }).collect_view()}
                                                        </div>
                                                    })}
                                                </td>
                                                <td>
                                                    <div class="flex wrap">
                                                        <StatusBadge tone=state_tone label={if state_lbl.is_empty() { "streaming".to_string() } else { state_lbl }} />
                                                        <SensitiveText text=stream_lbl class="field-hint mono trunc".to_string() />
                                                    </div>
                                                </td>
                                                <td class="mono">{viewers}</td>
                                                <td class="mono">{fmt_bitrate(bps)}</td>
                                                <td class="mono">{format!("{buf_pct:.0}%")}</td>
                                                <td class="mono">{failovers}</td>
                                                <td>
                                                    <div class="flex wrap">
                                                        <button
                                                            class="btn xs"
                                                            type="button"
                                                            on:click=move |_| {
                                                                let cid = ch_failover.clone();
                                                                spawn_local(async move {
                                                                    let ep = format!("/api/v1/livetv/channels/{}/failover", url_encode(&cid));
                                                                    match api_post(&ep, json!({})).await {
                                                                        Ok(_) => {
                                                                            app.toast("ok", "Triggered upstream stream failover");
                                                                            app.trigger_refresh();
                                                                        }
                                                                        Err(e) => app.toast("danger", format!("Failover failed: {e}")),
                                                                    }
                                                                });
                                                            }
                                                        >"Failover"</button>
                                                        <button
                                                            class="btn xs"
                                                            type="button"
                                                            on:click=move |_| {
                                                                let cid = ch_reconnect.clone();
                                                                spawn_local(async move {
                                                                    let ep = format!("/api/v1/livetv/channels/{}/reconnect", url_encode(&cid));
                                                                    match api_post(&ep, json!({})).await {
                                                                        Ok(_) => {
                                                                            app.toast("ok", "Upstream reconnect initiated");
                                                                            app.trigger_refresh();
                                                                        }
                                                                        Err(e) => app.toast("danger", format!("Reconnect failed: {e}")),
                                                                    }
                                                                });
                                                            }
                                                        >"Reconnect"</button>
                                                        <button
                                                            class="btn xs danger"
                                                            type="button"
                                                            on:click=move |_| {
                                                                app.danger_confirm.set(Some(DangerConfirmReq {
                                                                    title: "Kick / Kill Live Session".to_string(),
                                                                    subtitle: kick_name.clone(),
                                                                    blast_summary: format!("Terminates session {kick_target} and disconnects active viewer(s) on this channel."),
                                                                    confirm_label: "Kill Session".to_string(),
                                                                    endpoint: format!("/api/v1/livetv/sessions/{}/kick", url_encode(&kick_target)),
                                                                    method: "POST".to_string(),
                                                                    payload: json!({}),
                                                                    on_done_msg: "Live TV session terminated".to_string(),
                                                                }));
                                                            }
                                                        >"Kick / Kill"</button>
                                                    </div>
                                                </td>
                                            </tr>
                                        }
                                    }).collect_view()}
                                </tbody>
                            </table>
                        </div>
                    }
                    .into_any()
                }}
            </section>

            <section class="card">
                <div class="card-head">
                    <div class="card-title">"Live TV Event Feed"</div>
                    <span class="field-hint">"Failovers, source expiry alerts, EPG syncs, and session changes"</span>
                </div>
                {move || {
                    let evs: Vec<Value> = app
                        .events
                        .get()
                        .into_iter()
                        .filter(|e| s_field(e, &["type", "event_type", "kind"]).starts_with("live_tv_"))
                        .take(25)
                        .collect();
                    if evs.is_empty() {
                        return view! {
                            <div class="field-hint">"No Live TV events recorded yet in this session."</div>
                        }
                        .into_any();
                    }
                    view! {
                        <div class="event-feed">
                            {evs.into_iter().map(|e| {
                                let (kind, ts, msg) = format_event_summary(&e);
                                let tone = if kind.contains("unavailable") || kind.contains("alert") {
                                    "warn"
                                } else if kind.contains("failover") {
                                    "accent"
                                } else {
                                    "info"
                                };
                                view! {
                                    <div class="event-row">
                                        <div class="flex" style="min-width:0;">
                                            <StatusBadge tone=tone label=kind.replace("live_tv_", "") />
                                            <SensitiveText text=msg class="trunc".to_string() />
                                        </div>
                                        <span class="mono field-hint">{ts}</span>
                                    </div>
                                }
                            }).collect_view()}
                        </div>
                    }
                    .into_any()
                }}
            </section>
        </div>
    }
}

// ---------------------------------------------------------------------------
// Sub-View 2: Channel & Stream Studio (Virtualized 10k+, Priority DnD/Kbd, Rules)
// ---------------------------------------------------------------------------

#[component]
fn LiveTvStudio() -> impl IntoView {
    let app = expect_context::<AppState>();

    // Data state
    let groups = RwSignal::new(Vec::<Value>::new());
    let stream_profiles = RwSignal::new(Vec::<Value>::new());
    let sources = RwSignal::new(Vec::<Value>::new());

    let catalog_mode = RwSignal::new("channels".to_string()); // channels | streams | rules
    let search = RwSignal::new(String::new());
    let filter_group = RwSignal::new(String::new());
    let filter_source = RwSignal::new(String::new());

    let channels = RwSignal::new(Vec::<Value>::new());
    let channels_total = RwSignal::new(0usize);
    let ch_offset = RwSignal::new(0usize);

    let streams = RwSignal::new(Vec::<Value>::new());
    let streams_total = RwSignal::new(0usize);
    let st_offset = RwSignal::new(0usize);

    let scroll_top = RwSignal::new(0.0f64);

    // Selected channel inspector & priority failover ordering
    let selected_channel = RwSignal::new(Option::<Value>::None);
    let bound_streams = RwSignal::new(Vec::<Value>::new());
    let drag_from = RwSignal::new(Option::<usize>::None);
    let drag_over = RwSignal::new(Option::<usize>::None);
    let add_stream_id = RwSignal::new(String::new());

    // Channel edit fields
    let ed_name = RwSignal::new(String::new());
    let ed_number = RwSignal::new(String::new());
    let ed_group = RwSignal::new(String::new());
    let ed_profile = RwSignal::new(String::new());
    let ed_enabled = RwSignal::new(true);
    let ed_hd = RwSignal::new(true);

    // Quick new channel / group creation
    let new_ch_name = RwSignal::new(String::new());
    let new_ch_num = RwSignal::new(String::new());
    let new_grp_name = RwSignal::new(String::new());
    let new_grp_adult = RwSignal::new(false);

    // Curation rules + mandatory Dry-Run Preview -> DangerConfirmModal Apply
    let rules = RwSignal::new(Vec::<Value>::new());
    let rule_name = RwSignal::new(String::new());
    let rule_src = RwSignal::new(String::new());
    let rule_grp_re = RwSignal::new(String::new());
    let rule_name_re = RwSignal::new(String::new());
    let rule_action = RwSignal::new("create_channel".to_string());
    let rule_params = RwSignal::new("{}".to_string());
    let rules_preview = RwSignal::new(Value::Null);

    let load_channel_streams = move |ch_id: String| {
        spawn_local(async move {
            let ep = format!("/api/v1/livetv/channels/{}/streams", url_encode(&ch_id));
            if let Ok(v) = api_get(&ep).await {
                bound_streams.set(arr_field(&v, &["streams", "items"]).to_vec());
            } else {
                bound_streams.set(Vec::new());
            }
        });
    };

    let select_channel = move |ch: Value| {
        let id = s_field(&ch, &["id"]).to_string();
        ed_name.set(s_field(&ch, &["name"]).to_string());
        let num = f_field(&ch, &["channel_number"]);
        ed_number.set(if num > 0.0 {
            format!("{num}")
        } else {
            String::new()
        });
        ed_group.set(s_field(&ch, &["group_id"]).to_string());
        ed_profile.set(s_field(&ch, &["stream_profile_id"]).to_string());
        ed_enabled.set(b_field(&ch, &["enabled"]));
        ed_hd.set(b_field(&ch, &["is_hd"]));
        selected_channel.set(Some(ch));
        if !id.is_empty() {
            load_channel_streams(id);
        }
    };

    // Load metadata (groups, stream profiles, sources, rules)
    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let incog = app.incognito.get();
        spawn_local(async move {
            let inc_adult = if incog { "false" } else { "true" };
            if let Ok(v) = api_get(&format!(
                "/api/v1/livetv/groups?include_adult={inc_adult}&include_hidden=true"
            ))
            .await
            {
                groups.set(arr_field(&v, &["groups", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/livetv/stream-profiles").await {
                stream_profiles
                    .set(arr_field(&v, &["stream_profiles", "profiles", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/livetv/sources").await {
                sources.set(arr_field(&v, &["sources", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/livetv/rules").await {
                rules.set(arr_field(&v, &["rules", "items"]).to_vec());
            }
        });
    });

    // Server-paginated channels fetch
    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let q = search.get();
        let gid = filter_group.get();
        let off = ch_offset.get();
        let incog = app.incognito.get();
        let inc_adult = if incog { "false" } else { "true" };
        let mut url = format!(
            "/api/v1/livetv/channels/page?limit=250&offset={off}&include_adult={inc_adult}"
        );
        if !q.trim().is_empty() {
            url.push_str(&format!("&q={}", url_encode(q.trim())));
        }
        if !gid.is_empty() {
            url.push_str(&format!("&group_id={}", url_encode(&gid)));
        }
        spawn_local(async move {
            if let Ok(v) = api_get(&url).await {
                let items = arr_field(&v, &["items", "channels"]).to_vec();
                let total = i_field(&v, &["total"]).max(items.len() as i64) as usize;
                channels.set(items.clone());
                channels_total.set(total);

                // If Command Palette focused a channel, select it automatically
                if let Some(focus_id) = app.livetv_focus_channel.get_untracked() {
                    app.livetv_focus_channel.set(None);
                    if let Some(found) = items.into_iter().find(|c| s_field(c, &["id"]) == focus_id)
                    {
                        select_channel(found);
                    }
                }
            }
        });
    });

    // Server-paginated raw streams fetch
    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let q = search.get();
        let sid = filter_source.get();
        let off = st_offset.get();
        let mut url = format!("/api/v1/livetv/streams?limit=250&offset={off}");
        if !q.trim().is_empty() {
            url.push_str(&format!("&q={}", url_encode(q.trim())));
        }
        if !sid.is_empty() {
            url.push_str(&format!("&source_id={}", url_encode(&sid)));
        }
        spawn_local(async move {
            if let Ok(v) = api_get(&url).await {
                let items = arr_field(&v, &["items", "streams"]).to_vec();
                let total = i_field(&v, &["total"]).max(items.len() as i64) as usize;
                streams.set(items);
                streams_total.set(total);
            }
        });
    });

    // Clear selected adult channel immediately when entering Incognito mode
    Effect::new(move |_| {
        if app.incognito.get() {
            let adult_ids = adult_group_ids(&groups.get());
            if let Some(sel) = selected_channel.get_untracked() {
                if is_channel_adult(&sel, &adult_ids) {
                    selected_channel.set(None);
                    bound_streams.set(Vec::new());
                }
            }
        }
    });

    let save_bound_streams = move || {
        let Some(ch) = selected_channel.get_untracked() else {
            return;
        };
        let ch_id = s_field(&ch, &["id"]).to_string();
        if ch_id.is_empty() {
            return;
        }
        let current = bound_streams.get_untracked();
        let mut stream_ids = Vec::with_capacity(current.len());
        let mut items = Vec::with_capacity(current.len());
        for (idx, row) in current.iter().enumerate() {
            let sid = row
                .get("binding")
                .map(|b| s_field(b, &["stream_id"]))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| s_field(row, &["stream_id", "id"]))
                .to_string();
            if sid.is_empty() {
                continue;
            }
            let enabled = row
                .get("binding")
                .map(|b| b.get("enabled").and_then(|x| x.as_bool()).unwrap_or(true))
                .unwrap_or(true);
            let prof_ov = row
                .get("binding")
                .and_then(|b| b.get("profile_override_id"))
                .and_then(|x| x.as_str())
                .map(ToString::to_string);
            stream_ids.push(sid.clone());
            items.push(json!({
                "stream_id": sid,
                "priority": idx as i32,
                "enabled": enabled,
                "profile_override_id": prof_ov,
            }));
        }
        spawn_local(async move {
            let ep = format!("/api/v1/livetv/channels/{}/streams", url_encode(&ch_id));
            match api_put(
                &ep,
                json!({
                    "streams": items,
                    "stream_ids": stream_ids,
                }),
            )
            .await
            {
                Ok(_) => {
                    app.toast("ok", "Saved stream failover priority");
                    load_channel_streams(ch_id);
                }
                Err(e) => app.toast("danger", format!("Failed to save stream priority: {e}")),
            }
        });
    };

    view! {
        <div class="stack">
            <div class="toolbar">
                <div class="toolbar-group">
                    <div class="segmented">
                        {[
                            ("channels", "Curated Channels"),
                            ("streams", "Raw Streams (10k+)"),
                            ("rules", "Regex Curation Rules"),
                        ]
                        .into_iter()
                        .map(|(m, lbl)| {
                            let ms = m.to_string();
                            let mcmp = ms.clone();
                            view! {
                                <button
                                    class=move || if catalog_mode.get() == mcmp { "seg-btn active" } else { "seg-btn" }
                                    type="button"
                                    on:click=move |_| {
                                        catalog_mode.set(ms.clone());
                                        scroll_top.set(0.0);
                                    }
                                >
                                    {lbl}
                                </button>
                            }
                        })
                        .collect_view()}
                    </div>
                    <input
                        type="search"
                        class="input-sm"
                        placeholder="Filter channels or streams..."
                        prop:value=move || search.get()
                        on:input=move |ev| {
                            search.set(event_target_value(&ev));
                            ch_offset.set(0);
                            st_offset.set(0);
                            scroll_top.set(0.0);
                        }
                    />
                    <select
                        class="input-sm"
                        aria-label="Filter by channel group"
                        on:change=move |ev| {
                            filter_group.set(event_target_value(&ev));
                            ch_offset.set(0);
                            scroll_top.set(0.0);
                        }
                    >
                        <option value="">"All Groups"</option>
                        {move || {
                            let incog = app.incognito.get();
                            groups
                                .get()
                                .into_iter()
                                .filter(|g| !(incog && b_field(g, &["is_adult", "adult"])))
                                .map(|g| {
                                    let gid = s_field(&g, &["id"]).to_string();
                                    let gname = s_field(&g, &["name"]).to_string();
                                    view! { <option value=gid>{gname}</option> }
                                })
                                .collect_view()
                        }}
                    </select>
                </div>
                <div class="toolbar-group">
                    <span class="badge mono">
                        {move || format!("{} ch · {} raw streams", channels_total.get(), streams_total.get())}
                    </span>
                </div>
            </div>

            {move || match catalog_mode.get().as_str() {
                "rules" => view! {
                    <div class="two-col">
                        <section class="card">
                            <div class="card-head">
                                <div>
                                    <div class="card-title">"Declarative Regex Curation Rules"</div>
                                    <div class="card-sub">"Auto-create, group, or hide streams via regex — always dry-run preview before applying"</div>
                                </div>
                            </div>

                            <div class="subbox stack">
                                <div class="two-col" style="gap:8px;">
                                    <div class="field">
                                        <label class="field-label">"Rule Name"</label>
                                        <input
                                            type="text"
                                            placeholder="e.g. Sports HD Auto-Sync"
                                            prop:value=move || rule_name.get()
                                            on:input=move |ev| rule_name.set(event_target_value(&ev))
                                        />
                                    </div>
                                    <div class="field">
                                        <label class="field-label">"Action"</label>
                                        <select
                                            prop:value=move || rule_action.get()
                                            on:change=move |ev| rule_action.set(event_target_value(&ev))
                                        >
                                            <option value="create_channel">"create_channel"</option>
                                            <option value="assign_group">"assign_group"</option>
                                            <option value="hide">"hide"</option>
                                            <option value="prune_stale">"prune_stale"</option>
                                        </select>
                                    </div>
                                </div>
                                <div class="two-col" style="gap:8px;">
                                    <div class="field">
                                        <label class="field-label">"Match Group Regex"</label>
                                        <input
                                            type="text"
                                            class="mono"
                                            placeholder="^US\\|SPORTS.*"
                                            prop:value=move || rule_grp_re.get()
                                            on:input=move |ev| rule_grp_re.set(event_target_value(&ev))
                                        />
                                    </div>
                                    <div class="field">
                                        <label class="field-label">"Match Name Regex"</label>
                                        <input
                                            type="text"
                                            class="mono"
                                            placeholder="(ESPN|NFL|NBA).*(HD|4K)"
                                            prop:value=move || rule_name_re.get()
                                            on:input=move |ev| rule_name_re.set(event_target_value(&ev))
                                        />
                                    </div>
                                </div>
                                <div class="two-col" style="gap:8px;">
                                    <div class="field">
                                        <label class="field-label">"Source Scope (optional)"</label>
                                        <select
                                            prop:value=move || rule_src.get()
                                            on:change=move |ev| rule_src.set(event_target_value(&ev))
                                        >
                                            <option value="">"Any source"</option>
                                            {move || sources.get().into_iter().map(|s| {
                                                let sid = s_field(&s, &["id"]).to_string();
                                                let sn = s_field(&s, &["name"]).to_string();
                                                view! { <option value=sid>{sn}</option> }
                                            }).collect_view()}
                                        </select>
                                    </div>
                                    <div class="field">
                                        <label class="field-label">"Action Params (JSON)"</label>
                                        <input
                                            type="text"
                                            class="mono"
                                            prop:value=move || rule_params.get()
                                            on:input=move |ev| rule_params.set(event_target_value(&ev))
                                        />
                                    </div>
                                </div>
                                <div class="flex wrap">
                                    <button
                                        class="btn sm primary"
                                        type="button"
                                        on:click=move |_| {
                                            let n = rule_name.get_untracked().trim().to_string();
                                            if n.is_empty() {
                                                app.toast("warn", "Enter a rule name");
                                                return;
                                            }
                                            let src = rule_src.get_untracked();
                                            let gre = rule_grp_re.get_untracked();
                                            let nre = rule_name_re.get_untracked();
                                            let act = rule_action.get_untracked();
                                            let params_raw = rule_params.get_untracked();
                                            spawn_local(async move {
                                                let payload = json!({
                                                    "name": n,
                                                    "priority": 100,
                                                    "enabled": true,
                                                    "match_source_id": if src.is_empty() { Value::Null } else { json!(src) },
                                                    "match_group_regex": if gre.trim().is_empty() { Value::Null } else { json!(gre.trim()) },
                                                    "match_name_regex": if nre.trim().is_empty() { Value::Null } else { json!(nre.trim()) },
                                                    "action_kind": act,
                                                    "action_params_json": if params_raw.trim().is_empty() { "{}" } else { params_raw.trim() },
                                                });
                                                match api_post("/api/v1/livetv/rules", payload).await {
                                                    Ok(_) => {
                                                        rule_name.set(String::new());
                                                        rule_grp_re.set(String::new());
                                                        rule_name_re.set(String::new());
                                                        rules_preview.set(Value::Null);
                                                        app.toast("ok", "Curation rule saved");
                                                        app.trigger_refresh();
                                                    }
                                                    Err(e) => app.toast("danger", format!("Failed to save rule: {e}")),
                                                }
                                            });
                                        }
                                    >"Save Rule"</button>
                                </div>
                            </div>

                            {move || {
                                let list = rules.get();
                                if list.is_empty() {
                                    return view! { <EmptyState title="No curation rules yet".to_string() /> }.into_any();
                                }
                                view! {
                                    <div class="stack">
                                        {list.into_iter().map(|r| {
                                            let rid = s_field(&r, &["id"]).to_string();
                                            let rid_del = rid.clone();
                                            let rname = s_field(&r, &["name"]).to_string();
                                            let ract = s_field(&r, &["action_kind"]).to_string();
                                            let gre = s_field(&r, &["match_group_regex"]).to_string();
                                            let nre = s_field(&r, &["match_name_regex"]).to_string();
                                            let en = b_field(&r, &["enabled"]);
                                            view! {
                                                <div class="subbox row">
                                                    <div style="min-width:0;">
                                                        <div class="flex wrap">
                                                            <strong>{rname}</strong>
                                                            <StatusBadge tone={if en { "ok" } else { "info" }} label=ract />
                                                        </div>
                                                        <div class="field-hint mono trunc">
                                                            {format!("group: {} · name: {}", if gre.is_empty() { "*" } else { &gre }, if nre.is_empty() { "*" } else { &nre })}
                                                        </div>
                                                    </div>
                                                    <button
                                                        class="btn xs danger"
                                                        type="button"
                                                        on:click=move |_| {
                                                            let id = rid_del.clone();
                                                            spawn_local(async move {
                                                                match api_delete(&format!("/api/v1/livetv/rules/{}", url_encode(&id))).await {
                                                                    Ok(_) => {
                                                                        rules_preview.set(Value::Null);
                                                                        app.toast("ok", "Rule deleted");
                                                                        app.trigger_refresh();
                                                                    }
                                                                    Err(e) => app.toast("danger", format!("Delete failed: {e}")),
                                                                }
                                                            });
                                                        }
                                                    >"Delete"</button>
                                                </div>
                                            }
                                        }).collect_view()}
                                    </div>
                                }.into_any()
                            }}
                        </section>

                        <section class="card">
                            <div class="card-head">
                                <div>
                                    <div class="card-title">"Mandatory Dry-Run Preview & Apply"</div>
                                    <div class="card-sub">"Compute deterministic plan_hash diff before committing bulk mutations"</div>
                                </div>
                                <div class="flex wrap">
                                    <button
                                        class="btn sm"
                                        type="button"
                                        on:click=move |_| {
                                            spawn_local(async move {
                                                match api_post("/api/v1/livetv/rules/preview", json!({ "dry_run": true })).await {
                                                    Ok(v) => {
                                                        rules_preview.set(v);
                                                        app.toast("ok", "Dry-run preview generated");
                                                    }
                                                    Err(e) => app.toast("danger", format!("Preview failed: {e}")),
                                                }
                                            });
                                        }
                                    >"Dry-Run Preview"</button>
                                    {move || {
                                        let prev = rules_preview.get();
                                        let hash = s_field(&prev, &["plan_hash"]).to_string();
                                        let add_n = i_field(&prev, &["add", "added", "create_count"]);
                                        let upd_n = i_field(&prev, &["update", "updated", "update_count"]);
                                        let rem_n = i_field(&prev, &["remove", "removed", "delete_count"]);
                                        let disabled = hash.is_empty();
                                        view! {
                                            <button
                                                class="btn sm danger"
                                                type="button"
                                                disabled=disabled
                                                on:click=move |_| {
                                                    let h = hash.clone();
                                                    app.danger_confirm.set(Some(DangerConfirmReq {
                                                        title: "Apply Bulk Curation Rules".to_string(),
                                                        subtitle: format!("Plan hash: {h}"),
                                                        blast_summary: format!("Will apply +{add_n} creates, ~{upd_n} updates, -{rem_n} removals against Live TV channels."),
                                                        confirm_label: "Apply Curation Plan".to_string(),
                                                        endpoint: "/api/v1/livetv/rules/apply".to_string(),
                                                        method: "POST".to_string(),
                                                        payload: json!({ "plan_hash": h, "dry_run": false }),
                                                        on_done_msg: "Curation rules applied".to_string(),
                                                    }));
                                                }
                                            >"Apply Plan"</button>
                                        }
                                    }}
                                </div>
                            </div>

                            {move || {
                                let prev = rules_preview.get();
                                if prev.is_null() {
                                    return view! {
                                        <EmptyState
                                            title="Run Dry-Run Preview first".to_string()
                                            detail="Apply stays locked until a fresh plan_hash diff has been verified.".to_string()
                                        />
                                    }.into_any();
                                }
                                let hash = s_field(&prev, &["plan_hash"]).to_string();
                                view! {
                                    <div class="stack">
                                        {(!hash.is_empty()).then(|| view! {
                                            <div class="banner info">
                                                <span class="mono">{format!("plan_hash: {hash}")}</span>
                                                <StatusBadge tone="ok" label="Ready for 2-phase apply".to_string() />
                                            </div>
                                        })}
                                        <StructuredData value=prev />
                                    </div>
                                }.into_any()
                            }}
                        </section>
                    </div>
                }.into_any(),
                mode => {
                    let is_streams = mode == "streams";
                    view! {
                        <div class="livetv-studio-grid">
                            <section class="card">
                                <div class="card-head">
                                    <div>
                                        <div class="card-title">
                                            {if is_streams { "Virtualized Raw Streams Catalog" } else { "Virtualized Curated Channels" }}
                                        </div>
                                        <div class="card-sub">
                                            "Windowed viewport renders ~25 DOM rows for 10,000+ streams with server pagination"
                                        </div>
                                    </div>
                                    <div class="flex wrap">
                                        {is_streams.then(|| view! {
                                            <select
                                                class="input-sm"
                                                aria-label="Filter streams by source"
                                                on:change=move |ev| {
                                                    filter_source.set(event_target_value(&ev));
                                                    st_offset.set(0);
                                                }
                                            >
                                                <option value="">"All Sources"</option>
                                                {move || sources.get().into_iter().map(|s| {
                                                    let sid = s_field(&s, &["id"]).to_string();
                                                    let sn = s_field(&s, &["name"]).to_string();
                                                    view! { <option value=sid>{sn}</option> }
                                                }).collect_view()}
                                            </select>
                                        })}
                                        <button
                                            class="btn xs"
                                            type="button"
                                            disabled=move || if is_streams { st_offset.get() == 0 } else { ch_offset.get() == 0 }
                                            on:click=move |_| {
                                                if is_streams {
                                                    st_offset.update(|o| *o = o.saturating_sub(250));
                                                } else {
                                                    ch_offset.update(|o| *o = o.saturating_sub(250));
                                                }
                                                scroll_top.set(0.0);
                                            }
                                        >"Prev Page"</button>
                                        <button
                                            class="btn xs"
                                            type="button"
                                            disabled=move || {
                                                if is_streams {
                                                    st_offset.get() + 250 >= streams_total.get()
                                                } else {
                                                    ch_offset.get() + 250 >= channels_total.get()
                                                }
                                            }
                                            on:click=move |_| {
                                                if is_streams {
                                                    st_offset.update(|o| *o += 250);
                                                } else {
                                                    ch_offset.update(|o| *o += 250);
                                                }
                                                scroll_top.set(0.0);
                                            }
                                        >"Next Page"</button>
                                    </div>
                                </div>

                                {(!is_streams).then(|| view! {
                                    <div class="flex wrap">
                                        <input
                                            type="text"
                                            class="input-sm"
                                            placeholder="New channel name..."
                                            prop:value=move || new_ch_name.get()
                                            on:input=move |ev| new_ch_name.set(event_target_value(&ev))
                                        />
                                        <input
                                            type="number"
                                            class="input-sm"
                                            style="width:92px;"
                                            placeholder="Ch #"
                                            prop:value=move || new_ch_num.get()
                                            on:input=move |ev| new_ch_num.set(event_target_value(&ev))
                                        />
                                        <button
                                            class="btn sm primary"
                                            type="button"
                                            on:click=move |_| {
                                                let n = new_ch_name.get_untracked().trim().to_string();
                                                if n.is_empty() {
                                                    app.toast("warn", "Enter a channel name");
                                                    return;
                                                }
                                                let num = new_ch_num.get_untracked().parse::<f64>().ok();
                                                let gid = filter_group.get_untracked();
                                                spawn_local(async move {
                                                    let payload = json!({
                                                        "name": n,
                                                        "channel_number": num,
                                                        "group_id": if gid.is_empty() { Value::Null } else { json!(gid) },
                                                        "enabled": true,
                                                        "is_hd": true,
                                                    });
                                                    match api_post("/api/v1/livetv/channels", payload).await {
                                                        Ok(_) => {
                                                            new_ch_name.set(String::new());
                                                            new_ch_num.set(String::new());
                                                            app.toast("ok", "Channel created");
                                                            app.trigger_refresh();
                                                        }
                                                        Err(e) => app.toast("danger", format!("Create channel failed: {e}")),
                                                    }
                                                });
                                            }
                                        >"+ Channel"</button>

                                        <input
                                            type="text"
                                            class="input-sm"
                                            placeholder="New group name..."
                                            prop:value=move || new_grp_name.get()
                                            on:input=move |ev| new_grp_name.set(event_target_value(&ev))
                                        />
                                        <label class="check-row" style="font-size:12px;">
                                            <input
                                                type="checkbox"
                                                prop:checked=move || new_grp_adult.get()
                                                on:change=move |ev| new_grp_adult.set(event_target_checked(&ev))
                                            />
                                            <span>"Adult"</span>
                                        </label>
                                        <button
                                            class="btn sm"
                                            type="button"
                                            on:click=move |_| {
                                                let gn = new_grp_name.get_untracked().trim().to_string();
                                                if gn.is_empty() {
                                                    return;
                                                }
                                                let adult = new_grp_adult.get_untracked();
                                                spawn_local(async move {
                                                    match api_post("/api/v1/livetv/groups", json!({ "name": gn, "is_adult": adult, "hidden": false, "sort_order": 0 })).await {
                                                        Ok(_) => {
                                                            new_grp_name.set(String::new());
                                                            new_grp_adult.set(false);
                                                            app.toast("ok", "Group created");
                                                            app.trigger_refresh();
                                                        }
                                                        Err(e) => app.toast("danger", format!("Create group failed: {e}")),
                                                    }
                                                });
                                            }
                                        >"+ Group"</button>
                                    </div>
                                })}

                                <div
                                    class="vlist-viewport"
                                    role="listbox"
                                    aria-label=if is_streams { "Raw Streams List" } else { "Channels List" }
                                    on:scroll=on_virtual_scroll(scroll_top)
                                >
                                    {move || {
                                        let row_h = if app.density.get() == "compact" { 34.0 } else { 42.0 };
                                        let incog = app.incognito.get();
                                        let adult_ids = adult_group_ids(&groups.get());

                                        let rows: Vec<Value> = if is_streams {
                                            streams.get()
                                        } else {
                                            channels
                                                .get()
                                                .into_iter()
                                                .filter(|c| !(incog && is_channel_adult(c, &adult_ids)))
                                                .collect()
                                        };

                                        if rows.is_empty() {
                                            return view! {
                                                <EmptyState
                                                    title={if is_streams { "No raw streams in this page".to_string() } else { "No channels match filter".to_string() }}
                                                    detail="Sync an M3U/Xtream provider or adjust search filters.".to_string()
                                                />
                                            }.into_any();
                                        }

                                        let win = calc_virtual_window(rows.len(), scroll_top.get(), 440.0, row_h, 6);
                                        let sel_id = selected_channel
                                            .get()
                                            .map(|c| s_field(&c, &["id"]).to_string())
                                            .unwrap_or_default();

                                        view! {
                                            <div>
                                                <div style=format!("height:{:.0}px;", win.top_pad_px)></div>
                                                {rows[win.start..win.end].iter().cloned().map(|item| {
                                                    if is_streams {
                                                        let sid = s_field(&item, &["id"]).to_string();
                                                        let sname = s_field(&item, &["name"]).to_string();
                                                        let grp = s_field(&item, &["group_title"]).to_string();
                                                        let hint = s_field(&item, &["url_display_hint"]).to_string();
                                                        let stale = b_field(&item, &["stale"]);
                                                        let fails = i_field(&item, &["consecutive_failures"]);
                                                        let sid_bind = sid.clone();
                                                        let item_bind = item.clone();
                                                        view! {
                                                            <div class="vlist-row" style=format!("height:{:.0}px;", win.row_h)>
                                                                <div class="flex" style="min-width:0;flex:1;">
                                                                    <SensitiveText text=sname class="trunc".to_string() />
                                                                    {(!grp.is_empty()).then(|| view! { <span class="badge">{grp}</span> })}
                                                                    {stale.then(|| view! { <StatusBadge tone="warn" label="Stale".to_string() /> })}
                                                                    {(fails > 0).then(|| view! { <StatusBadge tone="danger" label=format!("{fails} fail") /> })}
                                                                </div>
                                                                <div class="flex">
                                                                    <SensitiveText text=hint class="field-hint mono trunc desktop-only".to_string() />
                                                                    <button
                                                                        class="btn xs"
                                                                        type="button"
                                                                        title="Bind stream to selected channel"
                                                                        on:click=move |_| {
                                                                            if selected_channel.get_untracked().is_none() {
                                                                                app.toast("info", "Select a channel in the inspector first");
                                                                                return;
                                                                            }
                                                                            bound_streams.update(|list| {
                                                                                let exists = list.iter().any(|r| {
                                                                                    r.get("binding").map(|b| s_field(b, &["stream_id"])).unwrap_or_else(|| s_field(r, &["stream_id", "id"])) == sid_bind
                                                                                });
                                                                                if !exists {
                                                                                    list.push(json!({
                                                                                        "binding": { "stream_id": sid_bind, "priority": list.len(), "enabled": true },
                                                                                        "stream": item_bind,
                                                                                    }));
                                                                                }
                                                                            });
                                                                            app.toast("ok", "Stream queued in priority inspector (click Save Order)");
                                                                        }
                                                                    >"+ Bind"</button>
                                                                </div>
                                                            </div>
                                                        }.into_any()
                                                    } else {
                                                        let cid = s_field(&item, &["id"]).to_string();
                                                        let cname = s_field(&item, &["name"]).to_string();
                                                        let cnum = f_field(&item, &["channel_number"]);
                                                        let en = b_field(&item, &["enabled"]);
                                                        let hd = b_field(&item, &["is_hd"]);
                                                        let epg_mode = s_field(&item, &["epg_match_mode"]).to_string();
                                                        let active = cid == sel_id;
                                                        let cls = if active { "vlist-row active clickable" } else { "vlist-row clickable" };
                                                        let ch_click = item.clone();
                                                        view! {
                                                            <div
                                                                class=cls
                                                                style=format!("height:{:.0}px;", win.row_h)
                                                                role="option"
                                                                aria-selected=if active { "true" } else { "false" }
                                                                on:click=move |_| select_channel(ch_click.clone())
                                                            >
                                                                <div class="flex" style="min-width:0;flex:1;">
                                                                    <span class="mono badge">{if cnum > 0.0 { format!("{cnum}") } else { "—".to_string() }}</span>
                                                                    <SensitiveText text=cname class="trunc".to_string() />
                                                                </div>
                                                                <div class="flex">
                                                                    {hd.then(|| view! { <span class="badge accent">"HD"</span> })}
                                                                    {(!epg_mode.is_empty()).then(|| view! { <span class="badge">{epg_mode}</span> })}
                                                                    <StatusBadge tone={if en { "ok" } else { "info" }} label={if en { "On".to_string() } else { "Off".to_string() }} />
                                                                </div>
                                                            </div>
                                                        }.into_any()
                                                    }
                                                }).collect_view()}
                                                <div style=format!("height:{:.0}px;", win.bottom_pad_px)></div>
                                            </div>
                                        }.into_any()
                                    }}
                                </div>
                            </section>

                            <section class="card">
                                <div class="card-head">
                                    <div>
                                        <div class="card-title">"Failover Priority Inspector"</div>
                                        <div class="card-sub">"Drag rows or press Alt+↑ / Alt+↓ (or touch buttons) to order failover backups"</div>
                                    </div>
                                </div>

                                {move || {
                                    let Some(ch) = selected_channel.get() else {
                                        return view! {
                                            <EmptyState
                                                title="Select a channel to inspect".to_string()
                                                detail="Click any channel in the virtualized list to edit metadata and reorder multi-stream failover priority.".to_string()
                                            />
                                        }.into_any();
                                    };
                                    let ch_id = s_field(&ch, &["id"]).to_string();
                                    let ch_id_save = ch_id.clone();
                                    let ch_id_del = ch_id.clone();
                                    let ch_title_del = s_field(&ch, &["name"]).to_string();

                                    view! {
                                        <div class="stack">
                                            <div class="two-col" style="gap:8px;">
                                                <div class="field">
                                                    <label class="field-label">"Channel Name"</label>
                                                    <input
                                                        type="text"
                                                        prop:value=move || ed_name.get()
                                                        on:input=move |ev| ed_name.set(event_target_value(&ev))
                                                    />
                                                </div>
                                                <div class="field">
                                                    <label class="field-label">"Channel Number"</label>
                                                    <input
                                                        type="number"
                                                        step="0.1"
                                                        prop:value=move || ed_number.get()
                                                        on:input=move |ev| ed_number.set(event_target_value(&ev))
                                                    />
                                                </div>
                                            </div>

                                            <div class="two-col" style="gap:8px;">
                                                <div class="field">
                                                    <label class="field-label">"Group"</label>
                                                    <select
                                                        prop:value=move || ed_group.get()
                                                        on:change=move |ev| ed_group.set(event_target_value(&ev))
                                                    >
                                                        <option value="">"Ungrouped"</option>
                                                        {move || {
                                                            let incog = app.incognito.get();
                                                            groups
                                                                .get()
                                                                .into_iter()
                                                                .filter(|g| !(incog && b_field(g, &["is_adult", "adult"])))
                                                                .map(|g| {
                                                                    let gid = s_field(&g, &["id"]).to_string();
                                                                    let gn = s_field(&g, &["name"]).to_string();
                                                                    view! { <option value=gid>{gn}</option> }
                                                                })
                                                                .collect_view()
                                                        }}
                                                    </select>
                                                </div>
                                                <div class="field">
                                                    <label class="field-label">"Stream Profile"</label>
                                                    <select
                                                        prop:value=move || ed_profile.get()
                                                        on:change=move |ev| ed_profile.set(event_target_value(&ev))
                                                    >
                                                        <option value="">"Default profile"</option>
                                                        {move || stream_profiles.get().into_iter().map(|p| {
                                                            let pid = s_field(&p, &["id"]).to_string();
                                                            let pn = s_field(&p, &["name"]).to_string();
                                                            view! { <option value=pid>{pn}</option> }
                                                        }).collect_view()}
                                                    </select>
                                                </div>
                                            </div>

                                            <div class="row">
                                                <div class="flex wrap">
                                                    <label class="check-row">
                                                        <input
                                                            type="checkbox"
                                                            prop:checked=move || ed_enabled.get()
                                                            on:change=move |ev| ed_enabled.set(event_target_checked(&ev))
                                                        />
                                                        <span>"Enabled"</span>
                                                    </label>
                                                    <label class="check-row">
                                                        <input
                                                            type="checkbox"
                                                            prop:checked=move || ed_hd.get()
                                                            on:change=move |ev| ed_hd.set(event_target_checked(&ev))
                                                        />
                                                        <span>"HD"</span>
                                                    </label>
                                                </div>
                                                <div class="flex wrap">
                                                    <button
                                                        class="btn sm primary"
                                                        type="button"
                                                        on:click=move |_| {
                                                            let id = ch_id_save.clone();
                                                            let name = ed_name.get_untracked();
                                                            let num = ed_number.get_untracked().parse::<f64>().ok();
                                                            let grp = ed_group.get_untracked();
                                                            let prof = ed_profile.get_untracked();
                                                            let en = ed_enabled.get_untracked();
                                                            let hd = ed_hd.get_untracked();
                                                            spawn_local(async move {
                                                                let ep = format!("/api/v1/livetv/channels/{}", url_encode(&id));
                                                                match api_put(&ep, json!({
                                                                    "id": id,
                                                                    "name": name,
                                                                    "channel_number": num,
                                                                    "group_id": if grp.is_empty() { Value::Null } else { json!(grp) },
                                                                    "stream_profile_id": if prof.is_empty() { Value::Null } else { json!(prof) },
                                                                    "enabled": en,
                                                                    "is_hd": hd,
                                                                })).await {
                                                                    Ok(_) => {
                                                                        app.toast("ok", "Channel updated");
                                                                        app.trigger_refresh();
                                                                    }
                                                                    Err(e) => app.toast("danger", format!("Update failed: {e}")),
                                                                }
                                                            });
                                                        }
                                                    >"Save Channel"</button>
                                                    <button
                                                        class="btn sm danger"
                                                        type="button"
                                                        on:click=move |_| {
                                                            app.danger_confirm.set(Some(DangerConfirmReq {
                                                                title: "Delete Live TV Channel".to_string(),
                                                                subtitle: ch_title_del.clone(),
                                                                blast_summary: format!("Removes curated channel {ch_id_del} and its stream priority bindings."),
                                                                confirm_label: "Delete Channel".to_string(),
                                                                endpoint: format!("/api/v1/livetv/channels/{}", url_encode(&ch_id_del)),
                                                                method: "DELETE".to_string(),
                                                                payload: json!({}),
                                                                on_done_msg: "Channel deleted".to_string(),
                                                            }));
                                                        }
                                                    >"Delete"</button>
                                                </div>
                                            </div>

                                            <div class="subbox stack">
                                                <div class="row">
                                                    <strong>"Bound Streams (Failover Priority Order)"</strong>
                                                    <button
                                                        class="btn sm primary"
                                                        type="button"
                                                        on:click=move |_| save_bound_streams()
                                                    >"Save Order"</button>
                                                </div>

                                                <div class="flex wrap">
                                                    <select
                                                        class="input-sm"
                                                        style="flex:1;min-width:160px;"
                                                        prop:value=move || add_stream_id.get()
                                                        on:change=move |ev| add_stream_id.set(event_target_value(&ev))
                                                    >
                                                        <option value="">"Add raw stream to failover chain..."</option>
                                                        {move || streams.get().into_iter().take(120).map(|s| {
                                                            let sid = s_field(&s, &["id"]).to_string();
                                                            let sn = s_field(&s, &["name"]).to_string();
                                                            view! { <option value=sid>{sn}</option> }
                                                        }).collect_view()}
                                                    </select>
                                                    <button
                                                        class="btn sm"
                                                        type="button"
                                                        on:click=move |_| {
                                                            let sid = add_stream_id.get_untracked();
                                                            if sid.is_empty() {
                                                                return;
                                                            }
                                                            let found = streams
                                                                .get_untracked()
                                                                .into_iter()
                                                                .find(|s| s_field(s, &["id"]) == sid)
                                                                .unwrap_or_else(|| json!({ "id": sid, "name": sid }));
                                                            bound_streams.update(|list| {
                                                                list.push(json!({
                                                                    "binding": { "stream_id": sid, "priority": list.len(), "enabled": true },
                                                                    "stream": found,
                                                                }));
                                                            });
                                                            add_stream_id.set(String::new());
                                                        }
                                                    >"+ Add"</button>
                                                </div>

                                                {move || {
                                                    let list = bound_streams.get();
                                                    let len = list.len();
                                                    if list.is_empty() {
                                                        return view! {
                                                            <div class="field-hint">"No streams bound yet. Add one above or switch to Raw Streams to bind."</div>
                                                        }.into_any();
                                                    }
                                                    view! {
                                                        <div class="priority-list" role="list">
                                                            {list.into_iter().enumerate().map(|(idx, row)| {
                                                                let st = row.get("stream").unwrap_or(&row);
                                                                let sname = s_field(st, &["name", "stream_id", "id"]).to_string();
                                                                let aria_lbl = format!(
                                                                    "Priority {} stream {sname}. Press Alt+Up or Alt+Down to reorder.",
                                                                    idx + 1
                                                                );
                                                                let hint = s_field(st, &["url_display_hint"]).to_string();
                                                                let fails = i_field(st, &["consecutive_failures"]);
                                                                let cls = move || {
                                                                    if drag_over.get() == Some(idx) {
                                                                        "priority-row drag-over"
                                                                    } else {
                                                                        "priority-row"
                                                                    }
                                                                };
                                                                view! {
                                                                    <div
                                                                        class=cls
                                                                        role="listitem"
                                                                        tabindex="0"
                                                                        draggable="true"
                                                                        aria-label=aria_lbl
                                                                        on:keydown=move |ev: web_sys::KeyboardEvent| {
                                                                            if ev.alt_key() && ev.key() == "ArrowUp" && idx > 0 {
                                                                                ev.prevent_default();
                                                                                bound_streams.update(|l| reorder_vec(l, idx, idx - 1));
                                                                            } else if ev.alt_key() && ev.key() == "ArrowDown" && idx + 1 < len {
                                                                                ev.prevent_default();
                                                                                bound_streams.update(|l| reorder_vec(l, idx, idx + 1));
                                                                            }
                                                                        }
                                                                        on:dragstart=move |ev: web_sys::DragEvent| {
                                                                            drag_from.set(Some(idx));
                                                                            if let Some(dt) = ev.data_transfer() {
                                                                                let _ = dt.set_data("text/plain", &idx.to_string());
                                                                            }
                                                                        }
                                                                        on:dragover=move |ev: web_sys::DragEvent| {
                                                                            ev.prevent_default();
                                                                            drag_over.set(Some(idx));
                                                                        }
                                                                        on:drop=move |ev: web_sys::DragEvent| {
                                                                            ev.prevent_default();
                                                                            if let Some(from) = drag_from.get_untracked() {
                                                                                bound_streams.update(|l| reorder_vec(l, from, idx));
                                                                            }
                                                                            drag_from.set(None);
                                                                            drag_over.set(None);
                                                                        }
                                                                        on:dragend=move |_| {
                                                                            drag_from.set(None);
                                                                            drag_over.set(None);
                                                                        }
                                                                    >
                                                                        <div class="flex" style="min-width:0;flex:1;">
                                                                            <span class="badge mono">{format!("#{}", idx + 1)}</span>
                                                                            <div style="min-width:0;">
                                                                                <SensitiveText text=sname class="trunc".to_string() />
                                                                                {(!hint.is_empty()).then(|| view! {
                                                                                    <div class="field-hint mono trunc">
                                                                                        <SensitiveText text=hint />
                                                                                    </div>
                                                                                })}
                                                                            </div>
                                                                            {(fails > 0).then(|| view! { <StatusBadge tone="warn" label=format!("{fails} err") /> })}
                                                                        </div>
                                                                        <div class="flex">
                                                                            <button
                                                                                class="btn xs touch-target"
                                                                                type="button"
                                                                                aria-label="Move stream up"
                                                                                disabled=idx == 0
                                                                                on:click=move |_| bound_streams.update(|l| reorder_vec(l, idx, idx.saturating_sub(1)))
                                                                            >"↑"</button>
                                                                            <button
                                                                                class="btn xs touch-target"
                                                                                type="button"
                                                                                aria-label="Move stream down"
                                                                                disabled=idx + 1 >= len
                                                                                on:click=move |_| bound_streams.update(|l| reorder_vec(l, idx, (idx + 1).min(l.len().saturating_sub(1))))
                                                                            >"↓"</button>
                                                                            <button
                                                                                class="btn xs danger touch-target"
                                                                                type="button"
                                                                                aria-label="Unbind stream"
                                                                                on:click=move |_| bound_streams.update(|l| {
                                                                                    if idx < l.len() {
                                                                                        l.remove(idx);
                                                                                    }
                                                                                })
                                                                            >"×"</button>
                                                                        </div>
                                                                    </div>
                                                                }
                                                            }).collect_view()}
                                                        </div>
                                                    }.into_any()
                                                }}
                                            </div>
                                        </div>
                                    }.into_any()
                                }}
                            </section>
                        </div>
                    }.into_any()
                }
            }}
        </div>
    }
}

// ---------------------------------------------------------------------------
// Sub-View 3: EPG Guide & Confidence-Tiered Auto-Matcher
// ---------------------------------------------------------------------------

#[component]
fn LiveTvGuide() -> impl IntoView {
    let app = expect_context::<AppState>();

    let window_hours = RwSignal::new(6i64); // 3 | 6 | 12
    let start_utc = RwSignal::new({
        let now = now_epoch_secs();
        now - (now % 1800)
    });
    let groups = RwSignal::new(Vec::<Value>::new());
    let filter_group = RwSignal::new(String::new());
    let guide_rows = RwSignal::new(Vec::<Value>::new());
    let scroll_top = RwSignal::new(0.0f64);
    let selected_prog = RwSignal::new(Option::<Value>::None);

    // Per-channel EPG pin / timeshift / dummy EPG editor
    let edit_ch_id = RwSignal::new(String::new());
    let edit_ch_name = RwSignal::new(String::new());
    let edit_epg_mode = RwSignal::new("auto".to_string());
    let edit_epg_ch_id = RwSignal::new(String::new());
    let edit_timeshift = RwSignal::new("0".to_string());
    let edit_dummy_mins = RwSignal::new("240".to_string());

    // Confidence-tiered auto-match preview/apply
    let automatch_val = RwSignal::new(Value::Null);
    let approved_ids = RwSignal::new(BTreeSet::<String>::new());

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let incog = app.incognito.get();
        spawn_local(async move {
            let inc_adult = if incog { "false" } else { "true" };
            if let Ok(v) = api_get(&format!(
                "/api/v1/livetv/groups?include_adult={inc_adult}&include_hidden=true"
            ))
            .await
            {
                groups.set(arr_field(&v, &["groups", "items"]).to_vec());
            }
        });
    });

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let s = start_utc.get();
        let hrs = window_hours.get();
        let gid = filter_group.get();
        let incog = app.incognito.get();
        let inc_adult = if incog { "false" } else { "true" };
        let mut url = format!(
            "/api/v1/livetv/epg/guide?start={s}&hours={hrs}&limit=250&include_adult={inc_adult}"
        );
        if !gid.is_empty() {
            url.push_str(&format!("&group_id={}", url_encode(&gid)));
        }
        spawn_local(async move {
            if let Ok(v) = api_get(&url).await {
                guide_rows.set(arr_field(&v, &["channels", "items", "guide"]).to_vec());
            }
        });
    });

    view! {
        <div class="stack">
            <div class="toolbar">
                <div class="toolbar-group">
                    <div class="segmented" aria-label="EPG Time Window">
                        {[3i64, 6, 12].into_iter().map(|h| {
                            view! {
                                <button
                                    class=move || if window_hours.get() == h { "seg-btn active" } else { "seg-btn" }
                                    type="button"
                                    on:click=move |_| window_hours.set(h)
                                >{format!("{h}h")}</button>
                            }
                        }).collect_view()}
                    </div>
                    <button
                        class="btn sm"
                        type="button"
                        on:click=move |_| start_utc.update(|s| *s -= window_hours.get_untracked() * 1800)
                    >"◀ Earlier"</button>
                    <button
                        class="btn sm"
                        type="button"
                        on:click=move |_| {
                            let now = now_epoch_secs();
                            start_utc.set(now - (now % 1800));
                        }
                    >"Now"</button>
                    <button
                        class="btn sm"
                        type="button"
                        on:click=move |_| start_utc.update(|s| *s += window_hours.get_untracked() * 1800)
                    >"Later ▶"</button>
                    <select
                        class="input-sm"
                        aria-label="Filter EPG by group"
                        on:change=move |ev| {
                            filter_group.set(event_target_value(&ev));
                            scroll_top.set(0.0);
                        }
                    >
                        <option value="">"All Groups"</option>
                        {move || {
                            let incog = app.incognito.get();
                            groups
                                .get()
                                .into_iter()
                                .filter(|g| !(incog && b_field(g, &["is_adult", "adult"])))
                                .map(|g| {
                                    let gid = s_field(&g, &["id"]).to_string();
                                    let gn = s_field(&g, &["name"]).to_string();
                                    view! { <option value=gid>{gn}</option> }
                                })
                                .collect_view()
                        }}
                    </select>
                </div>
                <div class="toolbar-group">
                    <button
                        class="btn sm primary"
                        type="button"
                        on:click=move |_| {
                            spawn_local(async move {
                                match api_post("/api/v1/livetv/epg/auto-match/preview", json!({})).await {
                                    Ok(v) => {
                                        let mut pre = BTreeSet::new();
                                        for p in arr_field(&v, &["proposals", "matches", "items"]) {
                                            let tier = s_field(p, &["tier", "match_tier", "kind"]).to_ascii_lowercase();
                                            let conf = f_field(p, &["confidence", "score"]);
                                            if tier.contains("exact") || tier.contains("normal") || conf >= 0.90 {
                                                let cid = s_field(p, &["channel_id"]).to_string();
                                                if !cid.is_empty() {
                                                    pre.insert(cid);
                                                }
                                            }
                                        }
                                        approved_ids.set(pre);
                                        automatch_val.set(v);
                                        app.toast("ok", "EPG auto-match diff ready for review");
                                    }
                                    Err(e) => app.toast("danger", format!("Auto-match preview failed: {e}")),
                                }
                            });
                        }
                    >"Preview Auto-Match"</button>
                </div>
            </div>

            <section class="card">
                <div class="card-head">
                    <div>
                        <div class="card-title">"Virtualized EPG Time Grid"</div>
                        <div class="card-sub">"Click any channel to edit timeshift/pin/Dummy EPG, or click a programme for details"</div>
                    </div>
                    <span class="mono field-hint">
                        {move || {
                            let s = start_utc.get();
                            let e = s + window_hours.get() * 3600;
                            format!("{} – {}", fmt_epoch_hm(s), fmt_epoch_hm(e))
                        }}
                    </span>
                </div>

                {move || {
                    let s = start_utc.get();
                    let hrs = window_hours.get();
                    let span_secs = (hrs * 3600) as f64;
                    let end = s + hrs * 3600;
                    let now = now_epoch_secs();
                    let now_pct = if now >= s && now <= end {
                        Some(((now - s) as f64 / span_secs) * 100.0)
                    } else {
                        None
                    };
                    let ticks: Vec<i64> = (0..=hrs).map(|i| s + i * 3600).collect();

                    let incog = app.incognito.get();
                    let adult_ids = adult_group_ids(&groups.get());
                    let rows: Vec<Value> = guide_rows
                        .get()
                        .into_iter()
                        .filter(|r| {
                            let ch = r.get("channel").unwrap_or(r);
                            !(incog && is_channel_adult(ch, &adult_ids))
                        })
                        .collect();

                    if rows.is_empty() {
                        return view! {
                            <EmptyState
                                title="No EPG guide rows in this window".to_string()
                                detail="Sync an XMLTV/Xtream EPG source under Sources & Endpoints and run Auto-Match.".to_string()
                            />
                        }.into_any();
                    }

                    let row_h = if app.density.get() == "compact" { 44.0 } else { 52.0 };
                    let win = calc_virtual_window(rows.len(), scroll_top.get(), 420.0, row_h, 5);

                    view! {
                        <div class="epg-shell">
                            <div class="epg-axis">
                                <div class="epg-ch-col field-hint">"Channel"</div>
                                <div class="epg-track-head">
                                    {ticks.into_iter().map(|t| view! {
                                        <span class="mono field-hint">{fmt_epoch_hm(t)}</span>
                                    }).collect_view()}
                                </div>
                            </div>
                            <div class="vlist-viewport" style="height:420px;" on:scroll=on_virtual_scroll(scroll_top)>
                                <div style=format!("height:{:.0}px;", win.top_pad_px)></div>
                                {rows[win.start..win.end].iter().cloned().map(|row| {
                                    let ch = row.get("channel").unwrap_or(&row);
                                    let cid = s_field(ch, &["id", "channel_id"]).to_string();
                                    let cname = s_field(ch, &["name", "channel_name"]).to_string();
                                    let cnum = f_field(ch, &["channel_number"]);
                                    let mode = s_field(ch, &["epg_match_mode"]).to_string();
                                    let epg_cid = s_field(ch, &["epg_channel_id"]).to_string();
                                    let tshift = i_field(ch, &["timeshift_mins"]);
                                    let dmins = i_field(ch, &["dummy_epg_block_mins"]).max(60);
                                    let progs = arr_field(&row, &["programmes", "programs", "items"]).to_vec();

                                    let cid_ed = cid.clone();
                                    let cname_ed = cname.clone();
                                    let mode_ed = if mode.is_empty() { "auto".to_string() } else { mode };
                                    let epg_ed = epg_cid.clone();

                                    view! {
                                        <div class="epg-row" style=format!("height:{:.0}px;", win.row_h)>
                                            <button
                                                class="epg-ch-col epg-ch-btn"
                                                type="button"
                                                on:click=move |_| {
                                                    edit_ch_id.set(cid_ed.clone());
                                                    edit_ch_name.set(cname_ed.clone());
                                                    edit_epg_mode.set(mode_ed.clone());
                                                    edit_epg_ch_id.set(epg_ed.clone());
                                                    edit_timeshift.set(tshift.to_string());
                                                    edit_dummy_mins.set(dmins.to_string());
                                                }
                                            >
                                                <span class="mono field-hint">{if cnum > 0.0 { format!("{cnum}") } else { "·".to_string() }}</span>
                                                <SensitiveText text=cname class="trunc".to_string() />
                                            </button>
                                            <div class="epg-track">
                                                {now_pct.map(|np| view! {
                                                    <div class="epg-now-line" style=format!("left:{np:.2}%;")></div>
                                                })}
                                                {progs.into_iter().map(|p| {
                                                    let pstart = i_field(&p, &["start_utc"]).max(s);
                                                    let pstop = i_field(&p, &["stop_utc"]).min(end);
                                                    if pstop <= pstart {
                                                        return view! { <span></span> }.into_any();
                                                    }
                                                    let left_pct = ((pstart - s) as f64 / span_secs) * 100.0;
                                                    let width_pct = (((pstop - pstart) as f64 / span_secs) * 100.0).max(2.0);
                                                    let title = s_field(&p, &["title"]).to_string();
                                                    let title_attr = title.clone();
                                                    let p_click = p.clone();
                                                    view! {
                                                        <button
                                                            class="epg-prog"
                                                            type="button"
                                                            style=format!("left:{left_pct:.2}%;width:{width_pct:.2}%;")
                                                            title=title_attr
                                                            on:click=move |_| selected_prog.set(Some(p_click.clone()))
                                                        >
                                                            <SensitiveText text=title class="trunc".to_string() />
                                                        </button>
                                                    }.into_any()
                                                }).collect_view()}
                                            </div>
                                        </div>
                                    }
                                }).collect_view()}
                                <div style=format!("height:{:.0}px;", win.bottom_pad_px)></div>
                            </div>
                        </div>
                    }.into_any()
                }}

                {move || selected_prog.get().map(|p| {
                    let title = s_field(&p, &["title"]).to_string();
                    let sub = s_field(&p, &["subtitle"]).to_string();
                    let cat = s_field(&p, &["category"]).to_string();
                    let desc = s_field(&p, &["description"]).to_string();
                    let t0 = fmt_epoch_hm(i_field(&p, &["start_utc"]));
                    let t1 = fmt_epoch_hm(i_field(&p, &["stop_utc"]));
                    view! {
                        <div class="subbox stack">
                            <div class="row">
                                <div class="flex wrap">
                                    <strong><SensitiveText text=title /></strong>
                                    <span class="badge mono">{format!("{t0} – {t1}")}</span>
                                    {(!cat.is_empty()).then(|| view! { <span class="badge info">{cat}</span> })}
                                </div>
                                <button class="btn xs ghost" type="button" on:click=move |_| selected_prog.set(None)>"Close"</button>
                            </div>
                            {(!sub.is_empty()).then(|| view! { <div class="field-hint">{sub}</div> })}
                            {(!desc.is_empty()).then(|| view! { <p style="font-size:13px;color:var(--ink-2);">{desc}</p> })}
                        </div>
                    }
                })}
            </section>

            <div class="two-col">
                <section class="card">
                    <div class="card-head">
                        <div>
                            <div class="card-title">"Channel EPG Pin, Timeshift & Dummy EPG"</div>
                            <div class="card-sub">"Override auto-matching per channel without DB bloat"</div>
                        </div>
                    </div>
                    {move || {
                        let cid = edit_ch_id.get();
                        if cid.is_empty() {
                            return view! {
                                <div class="field-hint">"Click a channel name on the left side of the EPG grid to edit its pin, timeshift_mins, or Dummy EPG block duration."</div>
                            }.into_any();
                        }
                        let cid_save = cid.clone();
                        view! {
                            <div class="stack">
                                <div class="row">
                                    <strong><SensitiveText text=edit_ch_name.get() /></strong>
                                    <span class="badge mono">{cid}</span>
                                </div>
                                <div class="two-col" style="gap:8px;">
                                    <div class="field">
                                        <label class="field-label">"Match Mode"</label>
                                        <select
                                            prop:value=move || edit_epg_mode.get()
                                            on:change=move |ev| edit_epg_mode.set(event_target_value(&ev))
                                        >
                                            <option value="auto">"auto"</option>
                                            <option value="manual">"manual (pinned)"</option>
                                            <option value="dummy">"dummy (synthetic blocks)"</option>
                                            <option value="none">"none"</option>
                                        </select>
                                    </div>
                                    <div class="field">
                                        <label class="field-label">"Manual EPG Channel ID"</label>
                                        <input
                                            type="text"
                                            class="mono"
                                            placeholder="xmltv / epg_channel_id"
                                            prop:value=move || edit_epg_ch_id.get()
                                            on:input=move |ev| edit_epg_ch_id.set(event_target_value(&ev))
                                        />
                                    </div>
                                </div>
                                <div class="two-col" style="gap:8px;">
                                    <div class="field">
                                        <label class="field-label">"Timeshift (minutes, UTC offset)"</label>
                                        <input
                                            type="number"
                                            step="15"
                                            prop:value=move || edit_timeshift.get()
                                            on:input=move |ev| edit_timeshift.set(event_target_value(&ev))
                                        />
                                    </div>
                                    <div class="field">
                                        <label class="field-label">"Dummy EPG Block (minutes)"</label>
                                        <input
                                            type="number"
                                            min="30"
                                            step="30"
                                            prop:value=move || edit_dummy_mins.get()
                                            on:input=move |ev| edit_dummy_mins.set(event_target_value(&ev))
                                        />
                                    </div>
                                </div>
                                <div>
                                    <button
                                        class="btn sm primary"
                                        type="button"
                                        on:click=move |_| {
                                            let id = cid_save.clone();
                                            let mode = edit_epg_mode.get_untracked();
                                            let epg_id = edit_epg_ch_id.get_untracked();
                                            let ts = edit_timeshift.get_untracked().parse::<i64>().unwrap_or(0);
                                            let dm = edit_dummy_mins.get_untracked().parse::<i64>().unwrap_or(240).max(30);
                                            spawn_local(async move {
                                                let ep = format!("/api/v1/livetv/channels/{}", url_encode(&id));
                                                match api_put(&ep, json!({
                                                    "id": id,
                                                    "epg_match_mode": mode,
                                                    "epg_channel_id": if epg_id.trim().is_empty() { Value::Null } else { json!(epg_id.trim()) },
                                                    "timeshift_mins": ts,
                                                    "dummy_epg_block_mins": dm,
                                                })).await {
                                                    Ok(_) => {
                                                        app.toast("ok", "Channel EPG settings saved");
                                                        app.trigger_refresh();
                                                    }
                                                    Err(e) => app.toast("danger", format!("Save failed: {e}")),
                                                }
                                            });
                                        }
                                    >"Save EPG Pin & Timeshift"</button>
                                </div>
                            </div>
                        }.into_any()
                    }}
                </section>

                <section class="card">
                    <div class="card-head">
                        <div>
                            <div class="card-title">"Confidence-Tiered Auto-Match Review"</div>
                            <div class="card-sub">"Exact tvg-id (1.00), Normalized (0.92), Fuzzy (0.86–0.91), Unmatched"</div>
                        </div>
                        {move || {
                            let val = automatch_val.get();
                            let count = approved_ids.get().len();
                            (!val.is_null()).then(|| view! {
                                <button
                                    class="btn sm primary"
                                    type="button"
                                    disabled=count == 0
                                    on:click=move |_| {
                                        let ids: Vec<String> = approved_ids.get_untracked().into_iter().collect();
                                        let proposals: Vec<Value> = arr_field(&automatch_val.get_untracked(), &["proposals", "matches", "items"])
                                            .iter()
                                            .filter(|p| ids.contains(&s_field(p, &["channel_id"]).to_string()))
                                            .cloned()
                                            .collect();
                                        spawn_local(async move {
                                            match api_post("/api/v1/livetv/epg/auto-match/apply", json!({
                                                "channel_ids": ids,
                                                "matches": proposals,
                                                "dry_run": false,
                                            })).await {
                                                Ok(_) => {
                                                    automatch_val.set(Value::Null);
                                                    app.toast("ok", "Approved EPG matches applied");
                                                    app.trigger_refresh();
                                                }
                                                Err(e) => app.toast("danger", format!("Apply failed: {e}")),
                                            }
                                        });
                                    }
                                >{format!("Apply Approved ({count})")}</button>
                            })
                        }}
                    </div>

                    {move || {
                        let val = automatch_val.get();
                        if val.is_null() {
                            return view! {
                                <div class="field-hint">"Click Preview Auto-Match above to inspect proposed EPG channel matches before applying."</div>
                            }.into_any();
                        }
                        let exact = i_field(&val, &["exact", "exact_tvg_id", "tier1_count"]);
                        let norm = i_field(&val, &["normalized", "tier2_count"]);
                        let fuzzy = i_field(&val, &["fuzzy", "tier3_count"]);
                        let unm = i_field(&val, &["unmatched", "unmatched_count"]);
                        let props = arr_field(&val, &["proposals", "matches", "items"]).to_vec();
                        view! {
                            <div class="stack">
                                <div class="flex wrap">
                                    <StatusBadge tone="ok" label=format!("Exact: {exact}") />
                                    <StatusBadge tone="accent" label=format!("Normalized: {norm}") />
                                    <StatusBadge tone="warn" label=format!("Fuzzy: {fuzzy}") />
                                    <StatusBadge tone="info" label=format!("Unmatched: {unm}") />
                                </div>
                                {(!props.is_empty()).then(|| view! {
                                    <div class="table-wrap" style="max-height:260px;">
                                        <table>
                                            <thead>
                                                <tr>
                                                    <th>"Use"</th>
                                                    <th>"Channel"</th>
                                                    <th>"EPG Match"</th>
                                                    <th>"Tier"</th>
                                                </tr>
                                            </thead>
                                            <tbody>
                                                {props.into_iter().take(100).map(|p| {
                                                    let cid = s_field(&p, &["channel_id"]).to_string();
                                                    let cid_chk = cid.clone();
                                                    let cid_chg = cid.clone();
                                                    let cname = s_field(&p, &["channel_name", "channel_id"]).to_string();
                                                    let ename = s_field(&p, &["epg_display_name", "xmltv_id", "epg_channel_id"]).to_string();
                                                    let tier = s_field(&p, &["tier", "match_tier", "kind"]).to_string();
                                                    let conf = f_field(&p, &["confidence", "score"]);
                                                    let tone = if tier.to_ascii_lowercase().contains("exact") || conf >= 0.99 {
                                                        "ok"
                                                    } else if tier.to_ascii_lowercase().contains("norm") || conf >= 0.91 {
                                                        "accent"
                                                    } else if conf > 0.0 {
                                                        "warn"
                                                    } else {
                                                        "info"
                                                    };
                                                    view! {
                                                        <tr>
                                                            <td>
                                                                <input
                                                                    type="checkbox"
                                                                    prop:checked=move || approved_ids.get().contains(&cid_chk)
                                                                    on:change=move |ev| {
                                                                        let checked = event_target_checked(&ev);
                                                                        let k = cid_chg.clone();
                                                                        approved_ids.update(|set| {
                                                                            if checked { set.insert(k); } else { set.remove(&k); }
                                                                        });
                                                                    }
                                                                />
                                                            </td>
                                                            <td><SensitiveText text=cname /></td>
                                                            <td class="mono"><SensitiveText text=ename /></td>
                                                            <td>
                                                                <StatusBadge tone=tone label=format!("{} ({:.2})", if tier.is_empty() { "match" } else { &tier }, conf) />
                                                            </td>
                                                        </tr>
                                                    }
                                                }).collect_view()}
                                            </tbody>
                                        </table>
                                    </div>
                                })}
                            </div>
                        }.into_any()
                    }}
                </section>
            </div>
        </div>
    }
}

// ---------------------------------------------------------------------------
// Sub-View 4: Sources (Vault Write-Only), Profiles (Plex >480), Clients & Copy Cards
// ---------------------------------------------------------------------------

#[component]
fn LiveTvEndpoints() -> impl IntoView {
    let app = expect_context::<AppState>();

    let sources = RwSignal::new(Vec::<Value>::new());
    let epg_sources = RwSignal::new(Vec::<Value>::new());
    let profiles = RwSignal::new(Vec::<Value>::new());
    let stream_profiles = RwSignal::new(Vec::<Value>::new());
    let clients = RwSignal::new(Vec::<Value>::new());
    let selected_client_id = RwSignal::new(String::new());
    let endpoints_preview = RwSignal::new(Value::Null);

    // One-time secret reveal modal on create / rotate client
    let revealed_secret = RwSignal::new(Option::<Value>::None);

    // Source form (Vault write-only)
    let src_name = RwSignal::new(String::new());
    let src_kind = RwSignal::new("m3u".to_string());
    let src_url = RwSignal::new(String::new());
    let src_user = RwSignal::new(String::new());
    let src_pass = RwSignal::new(String::new());
    let src_conns = RwSignal::new("2".to_string());
    let src_private_ip = RwSignal::new(false);

    // EPG source form (Vault write-only)
    let epg_name = RwSignal::new(String::new());
    let epg_kind = RwSignal::new("xmltv_url".to_string());
    let epg_url = RwSignal::new(String::new());
    let epg_private_ip = RwSignal::new(false);
    let epg_matched_only = RwSignal::new(true);

    // Channel Profile form
    let prof_name = RwSignal::new(String::new());
    let prof_desc = RwSignal::new(String::new());
    let prof_tuner_cap = RwSignal::new("4".to_string());
    let prof_sp_id = RwSignal::new(String::new());
    let prof_hdhr_default = RwSignal::new(false);

    // Client Token / XC Credential form
    let cl_name = RwSignal::new(String::new());
    let cl_profile = RwSignal::new(String::new());
    let cl_xc_user = RwSignal::new(String::new());
    let cl_max_streams = RwSignal::new("2".to_string());
    let cl_cidrs = RwSignal::new(String::new());
    let cl_hdhr = RwSignal::new(true);
    let cl_m3u = RwSignal::new(true);
    let cl_xc = RwSignal::new(true);
    let cl_adult = RwSignal::new(false);

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/livetv/sources").await {
                sources.set(arr_field(&v, &["sources", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/livetv/epg/sources").await {
                epg_sources.set(arr_field(&v, &["epg_sources", "sources", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/livetv/profiles").await {
                profiles.set(arr_field(&v, &["profiles", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/livetv/stream-profiles").await {
                stream_profiles
                    .set(arr_field(&v, &["stream_profiles", "profiles", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/livetv/clients").await {
                let list = arr_field(&v, &["clients", "items"]).to_vec();
                if selected_client_id.get_untracked().is_empty() {
                    if let Some(first) = list.first() {
                        selected_client_id.set(s_field(first, &["id"]).to_string());
                    }
                }
                clients.set(list);
            }
        });
    });

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let cid = selected_client_id.get();
        let origin = current_origin();
        let mut url = format!(
            "/api/v1/livetv/endpoints/preview?base_url={}",
            url_encode(&origin)
        );
        if !cid.is_empty() {
            url.push_str(&format!("&client_id={}", url_encode(&cid)));
        }
        spawn_local(async move {
            if let Ok(v) = api_get(&url).await {
                endpoints_preview.set(v);
            }
        });
    });

    view! {
        <div class="stack">
            <section class="card">
                <div class="card-head">
                    <div>
                        <div class="card-title">"One-Click Client Endpoint Cards"</div>
                        <div class="card-sub">"Scoped credentials decoupled from Monarr admin auth — ready for Plex DVR, Jellyfin, TiviMate, and Kodi"</div>
                    </div>
                    <select
                        class="input-sm"
                        aria-label="Preview endpoints for client credential"
                        prop:value=move || selected_client_id.get()
                        on:change=move |ev| selected_client_id.set(event_target_value(&ev))
                    >
                        <option value="">"Default / Placeholder Token"</option>
                        {move || clients.get().into_iter().map(|c| {
                            let id = s_field(&c, &["id"]).to_string();
                            let name = s_field(&c, &["name"]).to_string();
                            let pref = s_field(&c, &["token_prefix"]).to_string();
                            view! { <option value=id>{format!("{name} ({pref}...)")}</option> }
                        }).collect_view()}
                    </select>
                </div>

                {move || {
                    let prev = endpoints_preview.get();
                    let origin = current_origin();
                    let hdhr_url = {
                        let s = s_field(&prev, &["hdhr_url", "hdhr_base_url", "hdhr"]);
                        if s.is_empty() { format!("{origin}/hdhr/<CLIENT_TOKEN>") } else { s.to_string() }
                    };
                    let m3u_url = {
                        let s = s_field(&prev, &["m3u_url", "playlist_url", "m3u"]);
                        if s.is_empty() { format!("{origin}/livetv/m3u/<CLIENT_TOKEN>") } else { s.to_string() }
                    };
                    let xmltv_url = {
                        let s = s_field(&prev, &["epg_url", "xmltv_url", "epg"]);
                        if s.is_empty() { format!("{origin}/livetv/epg/<CLIENT_TOKEN>.xml") } else { s.to_string() }
                    };
                    let xc_url = {
                        let s = s_field(&prev, &["xc_url", "xtream_url", "xc_server_url", "xc"]);
                        if s.is_empty() { format!("{origin}/xc") } else { s.to_string() }
                    };
                    let dev_id = s_field(&prev, &["hdhr_device_id", "device_id"]).to_string();

                    let cards = [
                        ("Plex / Jellyfin HDHomeRun", "Add as Network Tuner (DVR)", hdhr_url),
                        ("M3U Playlist", "Direct / Proxy #EXTM3U feed", m3u_url),
                        ("XMLTV EPG Guide", "Streaming guide (.xml / .xml.gz)", xmltv_url),
                        ("Xtream Codes Server", "TiviMate, Sparkle TV, Kodi XC", xc_url),
                    ];
                    view! {
                        <div class="stack">
                            {(!dev_id.is_empty()).then(|| view! {
                                <div class="flex wrap">
                                    <span class="badge mono">{format!("HDHR DeviceID: {dev_id}")}</span>
                                </div>
                            })}
                            <div class="auto-grid">
                                {cards.into_iter().map(|(title, sub, url)| {
                                    let url_copy = url.clone();
                                    let t_copy = title.to_string();
                                    view! {
                                        <div class="subbox stack">
                                            <div class="row">
                                                <div style="min-width:0;">
                                                    <div style="font-weight:600;font-size:13.5px;">{title}</div>
                                                    <div class="field-hint">{sub}</div>
                                                </div>
                                                <button
                                                    class="btn sm"
                                                    type="button"
                                                    on:click=move |_| {
                                                        copy_to_clipboard(
                                                            app,
                                                            &url_copy,
                                                            format!("Copied {t_copy} URL"),
                                                        );
                                                    }
                                                >"Copy"</button>
                                            </div>
                                            <div class="endpoint-url mono">
                                                <SensitiveText text=url />
                                            </div>
                                        </div>
                                    }
                                }).collect_view()}
                            </div>
                        </div>
                    }
                }}
            </section>

            <div class="two-col">
                <section class="card">
                    <div class="card-head">
                        <div>
                            <div class="card-title">"IPTV Providers (Vault Write-Only)"</div>
                            <div class="card-sub">"URLs & Xtream passwords are sealed with AES-256-GCM and never returned by the API"</div>
                        </div>
                    </div>

                    <div class="subbox stack">
                        <div class="two-col" style="gap:8px;">
                            <div class="field">
                                <label class="field-label">"Provider Name"</label>
                                <input
                                    type="text"
                                    placeholder="e.g. Primary M3U or XC"
                                    prop:value=move || src_name.get()
                                    on:input=move |ev| src_name.set(event_target_value(&ev))
                                />
                            </div>
                            <div class="field">
                                <label class="field-label">"Kind"</label>
                                <select
                                    prop:value=move || src_kind.get()
                                    on:change=move |ev| src_kind.set(event_target_value(&ev))
                                >
                                    <option value="m3u">"M3U / M3U8 URL"</option>
                                    <option value="xtream">"Xtream Codes API"</option>
                                    <option value="custom">"Custom / Virtual"</option>
                                </select>
                            </div>
                        </div>
                        <div class="field">
                            <label class="field-label">"Provider URL (Write-Only Vault Secret)"</label>
                            <input
                                type="url"
                                autocomplete="off"
                                placeholder="https://provider.example/get.php?..."
                                prop:value=move || src_url.get()
                                on:input=move |ev| src_url.set(event_target_value(&ev))
                            />
                        </div>
                        {move || (src_kind.get() == "xtream").then(|| view! {
                            <div class="two-col" style="gap:8px;">
                                <div class="field">
                                    <label class="field-label">"XC Username (Write-Only)"</label>
                                    <input
                                        type="text"
                                        autocomplete="off"
                                        prop:value=move || src_user.get()
                                        on:input=move |ev| src_user.set(event_target_value(&ev))
                                    />
                                </div>
                                <div class="field">
                                    <label class="field-label">"XC Password (Write-Only)"</label>
                                    <input
                                        type="password"
                                        autocomplete="new-password"
                                        prop:value=move || src_pass.get()
                                        on:input=move |ev| src_pass.set(event_target_value(&ev))
                                    />
                                </div>
                            </div>
                        })}
                        <div class="row">
                            <div class="flex wrap">
                                <div class="field" style="width:110px;">
                                    <label class="field-label">"Max Conns"</label>
                                    <input
                                        type="number"
                                        min="1"
                                        prop:value=move || src_conns.get()
                                        on:input=move |ev| src_conns.set(event_target_value(&ev))
                                    />
                                </div>
                                <label class="check-row" style="margin-top:16px;">
                                    <input
                                        type="checkbox"
                                        prop:checked=move || src_private_ip.get()
                                        on:change=move |ev| src_private_ip.set(event_target_checked(&ev))
                                    />
                                    <span>"Allow Private / LAN IP"</span>
                                </label>
                                {move || src_private_ip.get().then(|| view! {
                                    <StatusBadge tone="warn" label="SSRF Caution: LAN IP enabled".to_string() />
                                })}
                            </div>
                            <button
                                class="btn sm primary"
                                type="button"
                                on:click=move |_| {
                                    let name = src_name.get_untracked().trim().to_string();
                                    let url = src_url.get_untracked().trim().to_string();
                                    if name.is_empty() || url.is_empty() {
                                        app.toast("warn", "Provide both provider name and URL");
                                        return;
                                    }
                                    let kind = src_kind.get_untracked();
                                    let user = src_user.get_untracked();
                                    let pass = src_pass.get_untracked();
                                    let conns = src_conns.get_untracked().parse::<i64>().unwrap_or(1).max(1);
                                    let priv_ip = src_private_ip.get_untracked();
                                    spawn_local(async move {
                                        let payload = json!({
                                            "name": name,
                                            "kind": kind,
                                            "url": url,
                                            "username": if user.is_empty() { Value::Null } else { json!(user) },
                                            "password": if pass.is_empty() { Value::Null } else { json!(pass) },
                                            "max_connections": conns,
                                            "allow_private_ip": priv_ip,
                                            "enabled": true,
                                        });
                                        match api_post("/api/v1/livetv/sources", payload).await {
                                            Ok(_) => {
                                                src_name.set(String::new());
                                                src_url.set(String::new());
                                                src_user.set(String::new());
                                                src_pass.set(String::new());
                                                src_private_ip.set(false);
                                                app.toast("ok", "Source saved (credentials sealed in Vault)");
                                                app.trigger_refresh();
                                            }
                                            Err(e) => app.toast("danger", format!("Failed to save source: {e}")),
                                        }
                                    });
                                }
                            >"Add Source"</button>
                        </div>
                    </div>

                    <div class="stack">
                        {move || sources.get().into_iter().map(|s| {
                            let id = s_field(&s, &["id"]).to_string();
                            let id_sync = id.clone();
                            let id_del = id.clone();
                            let name = s_field(&s, &["name"]).to_string();
                            let name_del = name.clone();
                            let kind = s_field(&s, &["kind"]).to_ascii_uppercase();
                            let host = s_field(&s, &["host_hint"]).to_string();
                            let priv_ip = b_field(&s, &["allow_private_ip"]);
                            view! {
                                <div class="subbox row">
                                    <div class="stack" style="gap:3px;min-width:0;flex:1;">
                                        <div class="flex wrap">
                                            <strong>{name}</strong>
                                            <span class="badge mono">{kind}</span>
                                            <StatusBadge tone="violet" label="Vault Sealed".to_string() />
                                            {priv_ip.then(|| view! { <StatusBadge tone="warn" label="LAN IP Caution".to_string() /> })}
                                        </div>
                                        <SensitiveText text=host class="field-hint mono trunc".to_string() />
                                    </div>
                                    <div class="flex wrap">
                                        <button
                                            class="btn xs"
                                            type="button"
                                            on:click=move |_| {
                                                let sid = id_sync.clone();
                                                spawn_local(async move {
                                                    match api_post(&format!("/api/v1/livetv/sources/{}/sync", url_encode(&sid)), json!({})).await {
                                                        Ok(_) => {
                                                            app.toast("ok", "Source sync complete");
                                                            app.trigger_refresh();
                                                        }
                                                        Err(e) => app.toast("danger", format!("Sync failed: {e}")),
                                                    }
                                                });
                                            }
                                        >"Sync"</button>
                                        <button
                                            class="btn xs danger"
                                            type="button"
                                            on:click=move |_| {
                                                app.danger_confirm.set(Some(DangerConfirmReq {
                                                    title: "Delete IPTV Source".to_string(),
                                                    subtitle: name_del.clone(),
                                                    blast_summary: format!("Deletes source {id_del} and its vaulted credentials."),
                                                    confirm_label: "Delete Source".to_string(),
                                                    endpoint: format!("/api/v1/livetv/sources/{}", url_encode(&id_del)),
                                                    method: "DELETE".to_string(),
                                                    payload: json!({}),
                                                    on_done_msg: "Source deleted".to_string(),
                                                }));
                                            }
                                        >"Delete"</button>
                                    </div>
                                </div>
                            }
                        }).collect_view()}
                    </div>
                </section>

                <section class="card">
                    <div class="card-head">
                        <div>
                            <div class="card-title">"EPG Sources (Streaming XMLTV / XC / SD)"</div>
                            <div class="card-sub">"O(1) RAM chunked ingestion; Vault write-only URLs"</div>
                        </div>
                    </div>
                    <div class="subbox stack">
                        <div class="two-col" style="gap:8px;">
                            <div class="field">
                                <label class="field-label">"EPG Name"</label>
                                <input
                                    type="text"
                                    placeholder="e.g. US XMLTV.gz"
                                    prop:value=move || epg_name.get()
                                    on:input=move |ev| epg_name.set(event_target_value(&ev))
                                />
                            </div>
                            <div class="field">
                                <label class="field-label">"Kind"</label>
                                <select
                                    prop:value=move || epg_kind.get()
                                    on:change=move |ev| epg_kind.set(event_target_value(&ev))
                                >
                                    <option value="xmltv_url">"XMLTV URL (.xml / .xml.gz)"</option>
                                    <option value="xtream_epg">"Xtream EPG"</option>
                                    <option value="schedules_direct">"Schedules Direct"</option>
                                </select>
                            </div>
                        </div>
                        <div class="field">
                            <label class="field-label">"EPG URL (Write-Only)"</label>
                            <input
                                type="url"
                                autocomplete="off"
                                placeholder="https://epg.example/guide.xml.gz"
                                prop:value=move || epg_url.get()
                                on:input=move |ev| epg_url.set(event_target_value(&ev))
                            />
                        </div>
                        <div class="row">
                            <div class="flex wrap">
                                <label class="check-row">
                                    <input
                                        type="checkbox"
                                        prop:checked=move || epg_matched_only.get()
                                        on:change=move |ev| epg_matched_only.set(event_target_checked(&ev))
                                    />
                                    <span>"Ingest Matched Only"</span>
                                </label>
                                <label class="check-row">
                                    <input
                                        type="checkbox"
                                        prop:checked=move || epg_private_ip.get()
                                        on:change=move |ev| epg_private_ip.set(event_target_checked(&ev))
                                    />
                                    <span>"Allow LAN IP"</span>
                                </label>
                                {move || epg_private_ip.get().then(|| view! {
                                    <StatusBadge tone="warn" label="SSRF Caution".to_string() />
                                })}
                            </div>
                            <button
                                class="btn sm primary"
                                type="button"
                                on:click=move |_| {
                                    let n = epg_name.get_untracked().trim().to_string();
                                    let u = epg_url.get_untracked().trim().to_string();
                                    if n.is_empty() {
                                        app.toast("warn", "Enter an EPG source name");
                                        return;
                                    }
                                    let k = epg_kind.get_untracked();
                                    let mo = epg_matched_only.get_untracked();
                                    let pi = epg_private_ip.get_untracked();
                                    spawn_local(async move {
                                        match api_post("/api/v1/livetv/epg/sources", json!({
                                            "name": n,
                                            "kind": k,
                                            "url": u,
                                            "ingest_matched_only": mo,
                                            "allow_private_ip": pi,
                                            "enabled": true,
                                        })).await {
                                            Ok(_) => {
                                                epg_name.set(String::new());
                                                epg_url.set(String::new());
                                                epg_private_ip.set(false);
                                                app.toast("ok", "EPG source saved");
                                                app.trigger_refresh();
                                            }
                                            Err(e) => app.toast("danger", format!("Save EPG source failed: {e}")),
                                        }
                                    });
                                }
                            >"Add EPG Source"</button>
                        </div>
                    </div>

                    <div class="stack">
                        {move || epg_sources.get().into_iter().map(|es| {
                            let id = s_field(&es, &["id"]).to_string();
                            let id_sync = id.clone();
                            let id_del = id.clone();
                            let name = s_field(&es, &["name"]).to_string();
                            let hint = s_field(&es, &["url_hint"]).to_string();
                            let progs = i_field(&es, &["last_programme_count"]);
                            let chs = i_field(&es, &["last_channel_count"]);
                            let priv_ip = b_field(&es, &["allow_private_ip"]);
                            view! {
                                <div class="subbox row">
                                    <div class="stack" style="gap:3px;min-width:0;flex:1;">
                                        <div class="flex wrap">
                                            <strong>{name}</strong>
                                            <span class="badge mono">{format!("{chs} ch · {progs} progs")}</span>
                                            {priv_ip.then(|| view! { <StatusBadge tone="warn" label="LAN IP".to_string() /> })}
                                        </div>
                                        <SensitiveText text=hint class="field-hint mono trunc".to_string() />
                                    </div>
                                    <div class="flex wrap">
                                        <button
                                            class="btn xs"
                                            type="button"
                                            on:click=move |_| {
                                                let eid = id_sync.clone();
                                                spawn_local(async move {
                                                    match api_post(&format!("/api/v1/livetv/epg/sources/{}/sync", url_encode(&eid)), json!({})).await {
                                                        Ok(_) => {
                                                            app.toast("ok", "EPG sync complete");
                                                            app.trigger_refresh();
                                                        }
                                                        Err(e) => app.toast("danger", format!("EPG sync failed: {e}")),
                                                    }
                                                });
                                            }
                                        >"Sync"</button>
                                        <button
                                            class="btn xs danger"
                                            type="button"
                                            on:click=move |_| {
                                                let eid = id_del.clone();
                                                spawn_local(async move {
                                                    match api_delete(&format!("/api/v1/livetv/epg/sources/{}", url_encode(&eid))).await {
                                                        Ok(_) => {
                                                            app.toast("ok", "EPG source deleted");
                                                            app.trigger_refresh();
                                                        }
                                                        Err(e) => app.toast("danger", format!("Delete failed: {e}")),
                                                    }
                                                });
                                            }
                                        >"Delete"</button>
                                    </div>
                                </div>
                            }
                        }).collect_view()}
                    </div>
                </section>
            </div>

            <div class="two-col">
                <section class="card">
                    <div class="card-head">
                        <div>
                            <div class="card-title">"Channel Profiles & Stream Profiles"</div>
                            <div class="card-sub">"Plex DVR enforces a hard 480-channel cap per HDHomeRun lineup"</div>
                        </div>
                    </div>

                    {move || {
                        let over_plex = profiles.get().iter().any(|p| {
                            i_field(p, &["channel_count", "channels_count"]) > 480
                                || b_field(p, &["plex_channel_limit_warning", "exceeds_plex_limit"])
                        });
                        over_plex.then(|| view! {
                            <div class="banner warn" role="alert">
                                <StatusBadge tone="warn" label="Plex >480 Channel Warning".to_string() />
                                <span>"One or more HDHomeRun profiles exceed Plex DVR's 480-channel lineup limit. Trim channels or split profiles for Plex."</span>
                            </div>
                        })
                    }}

                    <div class="subbox stack">
                        <div class="two-col" style="gap:8px;">
                            <div class="field">
                                <label class="field-label">"Channel Profile Name"</label>
                                <input
                                    type="text"
                                    placeholder="e.g. Plex Living Room"
                                    prop:value=move || prof_name.get()
                                    on:input=move |ev| prof_name.set(event_target_value(&ev))
                                />
                            </div>
                            <div class="field">
                                <label class="field-label">"HDHR Tuner Cap"</label>
                                <input
                                    type="number"
                                    min="1"
                                    prop:value=move || prof_tuner_cap.get()
                                    on:input=move |ev| prof_tuner_cap.set(event_target_value(&ev))
                                />
                            </div>
                        </div>
                        <div class="two-col" style="gap:8px;">
                            <div class="field">
                                <label class="field-label">"Default Stream Profile"</label>
                                <select
                                    prop:value=move || prof_sp_id.get()
                                    on:change=move |ev| prof_sp_id.set(event_target_value(&ev))
                                >
                                    <option value="">"Use global default"</option>
                                    {move || stream_profiles.get().into_iter().map(|sp| {
                                        let id = s_field(&sp, &["id"]).to_string();
                                        let label = format!("{} ({})", s_field(&sp, &["name"]), s_field(&sp, &["kind"]));
                                        view! { <option value=id>{label}</option> }
                                    }).collect_view()}
                                </select>
                            </div>
                            <div class="field">
                                <label class="field-label">"Description"</label>
                                <input
                                    type="text"
                                    placeholder="Optional notes"
                                    prop:value=move || prof_desc.get()
                                    on:input=move |ev| prof_desc.set(event_target_value(&ev))
                                />
                            </div>
                        </div>
                        <div class="row">
                            <label class="check-row">
                                <input
                                    type="checkbox"
                                    prop:checked=move || prof_hdhr_default.get()
                                    on:change=move |ev| prof_hdhr_default.set(event_target_checked(&ev))
                                />
                                <span>"Default HDHomeRun Profile"</span>
                            </label>
                            <button
                                class="btn sm primary"
                                type="button"
                                on:click=move |_| {
                                    let n = prof_name.get_untracked().trim().to_string();
                                    if n.is_empty() {
                                        app.toast("warn", "Enter a profile name");
                                        return;
                                    }
                                    let desc = prof_desc.get_untracked();
                                    let cap = prof_tuner_cap.get_untracked().parse::<i64>().ok();
                                    let sp = prof_sp_id.get_untracked();
                                    let def = prof_hdhr_default.get_untracked();
                                    spawn_local(async move {
                                        match api_post("/api/v1/livetv/profiles", json!({
                                            "name": n,
                                            "description": if desc.is_empty() { Value::Null } else { json!(desc) },
                                            "default_stream_profile_id": if sp.is_empty() { Value::Null } else { json!(sp) },
                                            "hdhr_tuner_cap": cap,
                                            "is_hdhr_default": def,
                                        })).await {
                                            Ok(_) => {
                                                prof_name.set(String::new());
                                                prof_desc.set(String::new());
                                                app.toast("ok", "Channel profile created");
                                                app.trigger_refresh();
                                            }
                                            Err(e) => app.toast("danger", format!("Create profile failed: {e}")),
                                        }
                                    });
                                }
                            >"Create Profile"</button>
                        </div>
                    </div>

                    <div class="stack">
                        {move || profiles.get().into_iter().map(|p| {
                            let id = s_field(&p, &["id"]).to_string();
                            let id_del = id.clone();
                            let name = s_field(&p, &["name"]).to_string();
                            let cnt = i_field(&p, &["channel_count", "channels_count"]);
                            let cap = i_field(&p, &["hdhr_tuner_cap"]);
                            let is_def = b_field(&p, &["is_hdhr_default"]);
                            let warn_480 = cnt > 480 || b_field(&p, &["plex_channel_limit_warning", "exceeds_plex_limit"]);
                            view! {
                                <div class="subbox row">
                                    <div class="flex wrap">
                                        <strong>{name}</strong>
                                        <span class="badge mono">{format!("{cnt} ch")}</span>
                                        {(cap > 0).then(|| view! { <span class="badge mono">{format!("{cap} tuners")}</span> })}
                                        {is_def.then(|| view! { <StatusBadge tone="accent" label="HDHR Default".to_string() /> })}
                                        {warn_480.then(|| view! { <StatusBadge tone="warn" label=">480 Plex Cap".to_string() /> })}
                                    </div>
                                    <button
                                        class="btn xs danger"
                                        type="button"
                                        on:click=move |_| {
                                            let pid = id_del.clone();
                                            spawn_local(async move {
                                                match api_delete(&format!("/api/v1/livetv/profiles/{}", url_encode(&pid))).await {
                                                    Ok(_) => {
                                                        app.toast("ok", "Profile deleted");
                                                        app.trigger_refresh();
                                                    }
                                                    Err(e) => app.toast("danger", format!("Delete failed: {e}")),
                                                }
                                            });
                                        }
                                    >"Delete"</button>
                                </div>
                            }
                        }).collect_view()}
                    </div>

                    <div class="flex wrap" style="padding-top:4px;min-width:0;">
                        <span class="field-hint">"Stream Profiles:"</span>
                        {move || stream_profiles.get().into_iter().map(|sp| {
                            let n = s_field(&sp, &["name"]).to_string();
                            let k = s_field(&sp, &["kind"]).to_string();
                            let fmt = s_field(&sp, &["output_format"]).to_string();
                            view! { <span class="badge mono">{format!("{n} · {k}/{fmt}")}</span> }
                        }).collect_view()}
                    </div>
                </section>

                <section class="card">
                    <div class="card-head">
                        <div>
                            <div class="card-title">"Scoped Client Tokens & Xtream Credentials"</div>
                            <div class="card-sub">"Generated tokens & XC passwords are shown exactly once on creation or rotation"</div>
                        </div>
                    </div>

                    <div class="subbox stack">
                        <div class="two-col" style="gap:8px;">
                            <div class="field">
                                <label class="field-label">"Client Label"</label>
                                <input
                                    type="text"
                                    placeholder="e.g. Apple TV TiviMate"
                                    prop:value=move || cl_name.get()
                                    on:input=move |ev| cl_name.set(event_target_value(&ev))
                                />
                            </div>
                            <div class="field">
                                <label class="field-label">"Channel Profile"</label>
                                <select
                                    prop:value=move || cl_profile.get()
                                    on:change=move |ev| cl_profile.set(event_target_value(&ev))
                                >
                                    <option value="">"All Channels"</option>
                                    {move || profiles.get().into_iter().map(|p| {
                                        let id = s_field(&p, &["id"]).to_string();
                                        let n = s_field(&p, &["name"]).to_string();
                                        view! { <option value=id>{n}</option> }
                                    }).collect_view()}
                                </select>
                            </div>
                        </div>
                        <div class="three-col" style="gap:8px;">
                            <div class="field">
                                <label class="field-label">"XC Username"</label>
                                <input
                                    type="text"
                                    placeholder="optional"
                                    prop:value=move || cl_xc_user.get()
                                    on:input=move |ev| cl_xc_user.set(event_target_value(&ev))
                                />
                            </div>
                            <div class="field">
                                <label class="field-label">"Max Streams"</label>
                                <input
                                    type="number"
                                    min="1"
                                    prop:value=move || cl_max_streams.get()
                                    on:input=move |ev| cl_max_streams.set(event_target_value(&ev))
                                />
                            </div>
                            <div class="field">
                                <label class="field-label">"CIDR Allowlist"</label>
                                <input
                                    type="text"
                                    class="mono"
                                    placeholder="192.168.1.0/24"
                                    prop:value=move || cl_cidrs.get()
                                    on:input=move |ev| cl_cidrs.set(event_target_value(&ev))
                                />
                            </div>
                        </div>
                        <div class="row">
                            <div class="flex wrap">
                                <label class="check-row"><input type="checkbox" prop:checked=move || cl_hdhr.get() on:change=move |ev| cl_hdhr.set(event_target_checked(&ev)) /><span>"HDHR"</span></label>
                                <label class="check-row"><input type="checkbox" prop:checked=move || cl_m3u.get() on:change=move |ev| cl_m3u.set(event_target_checked(&ev)) /><span>"M3U"</span></label>
                                <label class="check-row"><input type="checkbox" prop:checked=move || cl_xc.get() on:change=move |ev| cl_xc.set(event_target_checked(&ev)) /><span>"XC"</span></label>
                                <label class="check-row"><input type="checkbox" prop:checked=move || cl_adult.get() on:change=move |ev| cl_adult.set(event_target_checked(&ev)) /><span>"Adult"</span></label>
                            </div>
                            <button
                                class="btn sm primary"
                                type="button"
                                on:click=move |_| {
                                    let n = cl_name.get_untracked().trim().to_string();
                                    if n.is_empty() {
                                        app.toast("warn", "Enter a client label");
                                        return;
                                    }
                                    let prof = cl_profile.get_untracked();
                                    let xcu = cl_xc_user.get_untracked();
                                    let max_s = cl_max_streams.get_untracked().parse::<i64>().unwrap_or(2).max(1);
                                    let cidrs: Vec<String> = cl_cidrs
                                        .get_untracked()
                                        .split(',')
                                        .map(|s| s.trim().to_string())
                                        .filter(|s| !s.is_empty())
                                        .collect();
                                    let a_hdhr = cl_hdhr.get_untracked();
                                    let a_m3u = cl_m3u.get_untracked();
                                    let a_xc = cl_xc.get_untracked();
                                    let a_adult = cl_adult.get_untracked();
                                    spawn_local(async move {
                                        match api_post("/api/v1/livetv/clients", json!({
                                            "name": n,
                                            "profile_id": if prof.is_empty() { Value::Null } else { json!(prof) },
                                            "xc_username": if xcu.trim().is_empty() { Value::Null } else { json!(xcu.trim()) },
                                            "max_concurrent_streams": max_s,
                                            "allowed_cidrs": cidrs,
                                            "allow_hdhr": a_hdhr,
                                            "allow_m3u": a_m3u,
                                            "allow_xc": a_xc,
                                            "allow_adult_groups": a_adult,
                                            "enabled": true,
                                        })).await {
                                            Ok(v) => {
                                                cl_name.set(String::new());
                                                cl_xc_user.set(String::new());
                                                cl_cidrs.set(String::new());
                                                revealed_secret.set(Some(v));
                                                app.toast("ok", "Client credential created");
                                                app.trigger_refresh();
                                            }
                                            Err(e) => app.toast("danger", format!("Create client failed: {e}")),
                                        }
                                    });
                                }
                            >"Issue Token"</button>
                        </div>
                    </div>

                    <div class="stack">
                        {move || clients.get().into_iter().map(|c| {
                            let id = s_field(&c, &["id"]).to_string();
                            let id_rot = id.clone();
                            let id_del = id.clone();
                            let name = s_field(&c, &["name"]).to_string();
                            let name_del = name.clone();
                            let prefix = s_field(&c, &["token_prefix"]).to_string();
                            let xcu = s_field(&c, &["xc_username"]).to_string();
                            let last_ip = s_field(&c, &["last_ip"]).to_string();
                            let max_s = i_field(&c, &["max_concurrent_streams"]);
                            let revoked = !s_field(&c, &["revoked_at"]).is_empty();
                            view! {
                                <div class="subbox row">
                                    <div class="stack" style="gap:3px;min-width:0;flex:1;">
                                        <div class="flex wrap">
                                            <strong>{name}</strong>
                                            <span class="badge mono"><SensitiveText text=format!("{prefix}...") /></span>
                                            {(!xcu.is_empty()).then(|| view! {
                                                <span class="badge"><SensitiveText text=format!("xc:{xcu}") /></span>
                                            })}
                                            <span class="badge mono">{format!("max {max_s}")}</span>
                                            {revoked.then(|| view! { <StatusBadge tone="danger" label="Revoked".to_string() /> })}
                                        </div>
                                        {(!last_ip.is_empty()).then(|| view! {
                                            <div class="field-hint mono">
                                                "Last IP: "<SensitiveText text=last_ip />
                                            </div>
                                        })}
                                    </div>
                                    <div class="flex wrap">
                                        <button
                                            class="btn xs"
                                            type="button"
                                            on:click=move |_| {
                                                let cid = id_rot.clone();
                                                spawn_local(async move {
                                                    match api_post(&format!("/api/v1/livetv/clients/{}/rotate", url_encode(&cid)), json!({})).await {
                                                        Ok(v) => {
                                                            revealed_secret.set(Some(v));
                                                            app.toast("ok", "Client token & XC password rotated");
                                                            app.trigger_refresh();
                                                        }
                                                        Err(e) => app.toast("danger", format!("Rotate failed: {e}")),
                                                    }
                                                });
                                            }
                                        >"Rotate"</button>
                                        <button
                                            class="btn xs danger"
                                            type="button"
                                            on:click=move |_| {
                                                app.danger_confirm.set(Some(DangerConfirmReq {
                                                    title: "Revoke & Delete Client Credential".to_string(),
                                                    subtitle: name_del.clone(),
                                                    blast_summary: format!("Immediately invalidates token {prefix}... and disconnects players using it."),
                                                    confirm_label: "Revoke Client".to_string(),
                                                    endpoint: format!("/api/v1/livetv/clients/{}", url_encode(&id_del)),
                                                    method: "DELETE".to_string(),
                                                    payload: json!({}),
                                                    on_done_msg: "Client credential revoked".to_string(),
                                                }));
                                            }
                                        >"Revoke"</button>
                                    </div>
                                </div>
                            }
                        }).collect_view()}
                    </div>
                </section>
            </div>

            <Show when=move || revealed_secret.get().is_some()>
                {move || {
                    let sec = revealed_secret.get().unwrap();
                    let raw_tok = s_field(&sec, &["token", "raw_token", "client_token"]).to_string();
                    let xc_u = s_field(&sec, &["xc_username"]).to_string();
                    let xc_p = s_field(&sec, &["xc_password", "raw_xc_password"]).to_string();
                    let tok_copy = raw_tok.clone();
                    let xcp_copy = xc_p.clone();
                    view! {
                        <div class="backdrop confirm-layer" on:click=move |_| revealed_secret.set(None)>
                            <div class="modal-card narrow" role="dialog" aria-modal="true" aria-label="One-Time Client Secret" on:click=move |ev| ev.stop_propagation()>
                                <div class="modal-head">
                                    <div>
                                        <div class="flex">
                                            <Icon kind=IconKind::Lock size=17 />
                                            <h3>"One-Time Secret Reveal"</h3>
                                        </div>
                                        <div class="card-sub">"Copy these credentials now — Monarr only stores salted cryptographic hashes."</div>
                                    </div>
                                    <button class="btn sm ghost" type="button" on:click=move |_| revealed_secret.set(None)>
                                        <Icon kind=IconKind::Close size=15 />
                                    </button>
                                </div>
                                <div class="modal-body">
                                    <div class="banner warn">
                                        <span>"This secret will never be shown again once you close this dialog."</span>
                                    </div>
                                    {(!raw_tok.is_empty()).then(|| view! {
                                        <div class="subbox stack">
                                            <div class="row">
                                                <span class="field-label">"Scoped Stream Token (HDHR / M3U / XMLTV)"</span>
                                                <button class="btn xs primary" type="button" on:click=move |_| {
                                                    copy_to_clipboard(app, &tok_copy, "Stream token copied");
                                                }>"Copy Token"</button>
                                            </div>
                                            <div class="endpoint-url mono">{raw_tok}</div>
                                        </div>
                                    })}
                                    {(!xc_p.is_empty()).then(|| view! {
                                        <div class="subbox stack">
                                            <div class="row">
                                                <span class="field-label">{format!("Xtream Codes Password ({xc_u})")}</span>
                                                <button class="btn xs primary" type="button" on:click=move |_| {
                                                    copy_to_clipboard(app, &xcp_copy, "XC password copied");
                                                }>"Copy XC Password"</button>
                                            </div>
                                            <div class="endpoint-url mono">{xc_p}</div>
                                        </div>
                                    })}
                                </div>
                                <div class="modal-foot">
                                    <button class="btn primary" type="button" on:click=move |_| revealed_secret.set(None)>"I Saved These Credentials"</button>
                                </div>
                            </div>
                        </div>
                    }
                }}
            </Show>
        </div>
    }
}
