use crate::api::{
    api_get, api_patch, api_post, api_post_form, api_post_urlencoded, api_req, arr_field, b_field,
    document_is_visible, f_field, fmt_bytes, fmt_duration, fmt_speed, format_indexer_badge,
    format_local_time_parts, i_field, s_field, schedule_date_str, schedule_detail_str,
    short_iso_time, spawn_mutation, url_encode, window,
};
use crate::components::icons::{Icon, IconKind};
use crate::components::modals::ui_kit as k;
use crate::components::primitives::{
    calc_virtual_window, on_virtual_scroll, EmptyState, KpiCard, SensitiveText, StatusBadge,
};
use crate::state::{
    AppState, DetailTarget, ISearchTarget, PipelineTab, Route, SettingsTab, TransferRemoveTarget,
};
use leptos::prelude::*;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::{spawn_local, JsFuture};

const MAX_TORRENT_FILE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, PartialEq)]
struct TransferRow {
    hash: String,
    name: String,
    tracker: String,
    state: String,
    client_state: String,
    tracker_status: String,
    backend: String,
    category: String,
    tags: Vec<String>,
    is_private: bool,
    pct: f64,
    dl: u64,
    ul: u64,
    total_bytes: u64,
    downloaded_bytes: u64,
    uploaded_bytes: u64,
    ratio: f64,
    seed_secs: i64,
    added_at: String,
    last_activity_at: String,
}

impl TransferRow {
    fn from_value(t: &Value) -> Self {
        let raw_p = f_field(t, &["progress"]);
        let pct = (raw_p * if raw_p <= 1.0 { 100.0 } else { 1.0 }).clamp(0.0, 100.0);
        Self {
            hash: s_field(t, &["info_hash", "hash"]).to_string(),
            name: s_field(t, &["name"]).to_string(),
            tracker: s_field(t, &["tracker_domain", "tracker_host"]).to_string(),
            state: s_field(t, &["state"]).to_string(),
            client_state: s_field(t, &["client_state"]).to_string(),
            tracker_status: s_field(t, &["tracker_status"]).to_string(),
            backend: s_field(t, &["backend", "client"]).to_string(),
            category: s_field(t, &["category"]).to_string(),
            tags: arr_field(t, &["tags"])
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect(),
            is_private: b_field(t, &["is_private"]),
            pct,
            dl: i_field(t, &["download_rate_bps", "dl_speed_bps", "download_rate"]).max(0) as u64,
            ul: i_field(t, &["upload_rate_bps", "ul_speed_bps", "upload_rate"]).max(0) as u64,
            total_bytes: i_field(t, &["total_bytes", "size_bytes", "total_size"]).max(0) as u64,
            downloaded_bytes: i_field(t, &["downloaded_bytes", "completed_bytes"]).max(0) as u64,
            uploaded_bytes: i_field(t, &["uploaded_bytes"]).max(0) as u64,
            ratio: f_field(t, &["ratio"]),
            seed_secs: i_field(t, &["seeding_time_secs", "seed_time_secs"]),
            added_at: s_field(t, &["added_at"]).to_string(),
            last_activity_at: s_field(t, &["last_activity_at"]).to_string(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TransferBucket {
    Error,
    Checking,
    Queued,
    StalledDl,
    Downloading,
    Seeding,
    Paused,
}

fn transfer_bucket(state: &str, client_state: &str) -> TransferBucket {
    let st = state.to_ascii_lowercase();
    let cs = client_state.to_ascii_lowercase();
    if st.contains("err") || cs.contains("missing") || cs.contains("error") {
        TransferBucket::Error
    } else if st.contains("check")
        || cs.contains("check")
        || st.contains("meta")
        || cs.contains("metadl")
    {
        TransferBucket::Checking
    } else if st.contains("queue") || cs.contains("queued") {
        TransferBucket::Queued
    } else if cs == "stalledup" || (st.contains("seed") && cs.contains("stall")) {
        TransferBucket::Seeding
    } else if cs.contains("stall") || st.contains("stall") {
        TransferBucket::StalledDl
    } else if st.contains("pause")
        || st.contains("stop")
        || st.contains("complet")
        || cs.contains("paused")
        || cs.contains("stopped")
    {
        TransferBucket::Paused
    } else if st.contains("seed") || cs.contains("up") {
        TransferBucket::Seeding
    } else if st.contains("down") || cs.contains("dl") {
        TransferBucket::Downloading
    } else {
        TransferBucket::Paused
    }
}

fn transfer_matches_state(t: &TransferRow, filter: &str) -> bool {
    let b = transfer_bucket(&t.state, &t.client_state);
    match filter {
        "all" => true,
        "active" => t.dl > 0 || t.ul > 0,
        "downloading" => matches!(b, TransferBucket::Downloading | TransferBucket::StalledDl),
        "seeding" => b == TransferBucket::Seeding,
        "stalled_dl" | "stalled" => b == TransferBucket::StalledDl,
        "paused" => b == TransferBucket::Paused,
        "queued" => b == TransferBucket::Queued,
        "checking" => b == TransferBucket::Checking,
        "error" => b == TransferBucket::Error,
        other => {
            t.state.to_ascii_lowercase().contains(other)
                || t.client_state.to_ascii_lowercase().contains(other)
        }
    }
}

fn transfer_status_visual(state: &str, client_state: &str) -> (&'static str, IconKind, String) {
    let st = state.to_ascii_lowercase();
    let cs = client_state.to_ascii_lowercase();
    if st.contains("err") || cs.contains("missing") || cs.contains("error") {
        let lbl = if !client_state.is_empty() {
            client_state.to_string()
        } else {
            "error".to_string()
        };
        ("danger", IconKind::Alert, lbl)
    } else if cs == "stalledup" || (st.contains("seed") && cs.contains("stall")) {
        ("ok", IconKind::Check, "seeding (idle)".to_string())
    } else if cs.contains("stall") || st.contains("stall") {
        ("warn", IconKind::Warn, "stalled".to_string())
    } else if st.contains("meta") || cs.contains("metadl") {
        ("accent", IconKind::Search, "fetching metadata".to_string())
    } else if st.contains("check") || cs.contains("check") {
        ("violet", IconKind::Refresh, "checking".to_string())
    } else if st.contains("queue") || cs.contains("queued") {
        ("info", IconKind::Clock, "queued".to_string())
    } else if st.contains("pause")
        || st.contains("stop")
        || st.contains("complet")
        || cs.contains("paused")
        || cs.contains("stopped")
    {
        ("info", IconKind::Pause, "paused".to_string())
    } else if st.contains("seed") || cs.contains("up") {
        ("ok", IconKind::Check, "seeding".to_string())
    } else if st.contains("down") || cs.contains("dl") {
        ("accent", IconKind::Play, "downloading".to_string())
    } else {
        ("info", IconKind::Info, state.to_string())
    }
}

fn dial_presets() -> Vec<(&'static str, &'static str, Value)> {
    vec![
        (
            "NAS 256MiB Safe",
            "Low-RAM conservative buffers for NAS / 256 MiB containers",
            json!({
                "in_flight_mem_budget_mib": 32,
                "max_in_flight_pieces_cap": 96,
                "write_queue_max_mib": 16,
                "disk_backpressure_threshold_mib": 12,
                "write_workers_target": 2,
                "max_peers_per_torrent": 35,
                "max_global_peers": 200,
                "max_pipeline_depth": 512,
                "max_unchoked_peers": 4
            }),
        ),
        (
            "Balanced",
            "Recommended default throughput & safety envelope",
            json!({
                "in_flight_mem_budget_mib": 128,
                "max_in_flight_pieces_cap": 384,
                "write_queue_max_mib": 48,
                "disk_backpressure_threshold_mib": 32,
                "write_workers_target": 4,
                "max_peers_per_torrent": 50,
                "max_global_peers": 500,
                "max_pipeline_depth": 1024,
                "max_unchoked_peers": 5
            }),
        ),
        (
            "High-BDP Seedbox",
            "High concurrency, deep pipeline & large write queues for 1-10 Gbps links",
            json!({
                "in_flight_mem_budget_mib": 256,
                "max_in_flight_pieces_cap": 512,
                "write_queue_max_mib": 128,
                "disk_backpressure_threshold_mib": 96,
                "write_workers_target": 8,
                "max_peers_per_torrent": 150,
                "max_global_peers": 1500,
                "max_pipeline_depth": 1536,
                "bdp_window_max_ms": 4000,
                "max_unchoked_peers": 16
            }),
        ),
    ]
}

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
    let transfers = RwSignal::new(Vec::<TransferRow>::new());
    let search_raw = RwSignal::new(String::new());
    let search_debounced = RwSignal::new(String::new());
    let search_seq = RwSignal::new(0u64);
    let state_filter = RwSignal::new("all".to_string());
    let backend_filter = RwSignal::new("all".to_string());
    let tracker_filter = RwSignal::new("all".to_string());
    let category_filter = RwSignal::new("all".to_string());
    let sort_col = RwSignal::new("activity".to_string());
    let sort_asc = RwSignal::new(true);
    let scroll_top = RwSignal::new(0.0f64);
    let selected_hashes = RwSignal::new(BTreeSet::<String>::new());
    let focused_idx = RwSignal::new(Option::<usize>::None);
    let batch_busy = RwSignal::new(false);

    // Inspector signals
    let inspected_hash = RwSignal::new(Option::<String>::None);
    let inspect_data = RwSignal::new(Value::Null);
    let inspect_diag = RwSignal::new(Value::Null);
    let inspect_tab = RwSignal::new("general".to_string()); // general | files | peers | trackers | limits

    // BT Health & Dials signals
    let bt_telemetry = RwSignal::new(Value::Null);
    let bt_diagnose = RwSignal::new(Value::Null);
    let bt_dials = RwSignal::new(Value::Null);
    let compliance_open = RwSignal::new(false);
    let draft_dials = RwSignal::new(BTreeMap::<String, u64>::new());
    let dials_busy = RwSignal::new(false);

    // Add Transfer modal signals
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
                        let _ = torrent_b64.try_set(None);
                        let _ = torrent_filename.try_set(String::new());
                        app.toast("warn", "Selected .torrent file is empty");
                    } else {
                        let _ = torrent_b64.try_set(Some(encode_base64(&bytes)));
                        let _ = torrent_filename.try_set(fname);
                    }
                }
                Err(e) => {
                    let _ = torrent_b64.try_set(None);
                    let _ = torrent_filename.try_set(String::new());
                    app.toast("danger", format!("Failed to read .torrent file: {e:?}"));
                }
            }
            let _ = torrent_reading.try_set(false);
        });
    };

    let fetch_transfers = move || {
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/transfers").await {
                let items: Vec<TransferRow> = arr_field(&v, &["transfers", "items"])
                    .iter()
                    .map(TransferRow::from_value)
                    .collect();
                let mut dl = 0u64;
                let mut ul = 0u64;
                for t in &items {
                    dl = dl.saturating_add(t.dl);
                    ul = ul.saturating_add(t.ul);
                }
                let _ = app.dl_rate_bps.try_set(dl);
                let _ = app.ul_rate_bps.try_set(ul);
                let _ = transfers.try_set(items);
            }
        });
    };

    let fetch_bt_health = move || {
        if !app.is_module_running("bt-native") {
            return;
        }
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/transfers/bt-telemetry?include_torrents=false").await {
                let _ = bt_telemetry.try_set(v);
            }
            if let Ok(v) = api_get("/api/v1/transfers/bt-diagnose").await {
                let _ = bt_diagnose.try_set(v);
            }
        });
    };

    let load_bt_dials = move || {
        if !app.is_module_running("bt-native") {
            return;
        }
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/transfers/bt-dials").await {
                let _ = bt_dials.try_set(v);
                let _ = draft_dials.try_set(BTreeMap::new());
            }
        });
    };

    let refresh_inspector = move |hash: String| {
        spawn_local(async move {
            let enc = url_encode(&hash);
            if let Ok(v) = api_get(&format!("/api/v1/transfers/{enc}")).await {
                if inspected_hash
                    .try_get_untracked()
                    .and_then(|o| o)
                    .as_deref()
                    == Some(hash.as_str())
                {
                    let _ = inspect_data.try_set(v);
                }
            }
            if let Ok(v) = api_get(&format!("/api/v1/transfers/{enc}/diagnose")).await {
                if inspected_hash
                    .try_get_untracked()
                    .and_then(|o| o)
                    .as_deref()
                    == Some(hash.as_str())
                {
                    let _ = inspect_diag.try_set(v);
                }
            }
        });
    };

    let open_inspector = move |hash: String| {
        if inspected_hash.try_set(Some(hash.clone())).is_some() {
            return;
        }
        let _ = inspect_data.try_set(Value::Null);
        let _ = inspect_diag.try_set(Value::Null);
        let _ = inspect_tab.try_set("general".to_string());
        refresh_inspector(hash);
    };

    // Initial load + manual refresh trigger
    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        fetch_transfers();
        fetch_bt_health();
        if app.transfer_dials_open.get_untracked() {
            load_bt_dials();
        }
        if let Some(h) = inspected_hash.get_untracked() {
            refresh_inspector(h);
        }
    });

    // Load dials when Dials Drawer opens (including via Cmd+K)
    Effect::new(move |_| {
        if app.transfer_dials_open.get() {
            load_bt_dials();
            fetch_bt_health();
        }
    });

    // Focus transfer requested by Command Palette (⌘K)
    Effect::new(move |_| {
        if let Some(hash) = app.focus_transfer_hash.get() {
            app.focus_transfer_hash.set(None);
            open_inspector(hash);
        }
    });

    // Close local inspector/popovers when global Escape fires
    let last_esc = RwSignal::new(app.escape_tick.get_untracked());
    Effect::new(move |_| {
        let cur = app.escape_tick.get();
        if cur != last_esc.get_untracked() {
            last_esc.set(cur);
            inspected_hash.set(None);
            compliance_open.set(false);
        }
    });

    // 150ms debounced search
    Effect::new(move |_| {
        let val = search_raw.get();
        let seq = search_seq.get_untracked().wrapping_add(1);
        search_seq.set(seq);
        let cb = Closure::once(move || {
            if search_seq.try_get_untracked() == Some(seq) {
                let _ = search_debounced.try_set(val);
                let _ = scroll_top.try_set(0.0);
                let _ = focused_idx.try_set(None);
            }
        });
        let _ = window().set_timeout_with_callback_and_timeout_and_arguments_0(
            cb.as_ref().unchecked_ref(),
            150,
        );
        cb.forget();
    });

    // Visibility-gated 2s live polling (cleaned up on unmount!)
    {
        let poll_tick = RwSignal::new(0u64);
        let poll_cb = Closure::<dyn FnMut()>::new(move || {
            if !document_is_visible() {
                return;
            }
            let Some(prev) = poll_tick.try_get_untracked() else {
                return;
            };
            let n = prev.wrapping_add(1);
            let _ = poll_tick.try_set(n);
            fetch_transfers();
            if n % 3 == 0 {
                fetch_bt_health();
                if app.transfer_dials_open.get_untracked() {
                    load_bt_dials();
                }
            }
            if let Some(Some(h)) = inspected_hash.try_get_untracked() {
                refresh_inspector(h);
            }
        });
        let poll_stored = StoredValue::new_local(poll_cb);
        let poll_id = poll_stored
            .with_value(|c| {
                window().set_interval_with_callback_and_timeout_and_arguments_0(
                    c.as_ref().unchecked_ref(),
                    2000,
                )
            })
            .ok();
        on_cleanup(move || {
            if let Some(id) = poll_id {
                window().clear_interval_with_handle(id);
            }
            poll_stored.dispose();
        });
    }

    // Filtered & sorted list memo
    let filtered_rows = Memo::new(move |_| -> Vec<TransferRow> {
        let q = search_debounced.get().trim().to_lowercase();
        let sf = state_filter.get();
        let bf = backend_filter.get();
        let tf = tracker_filter.get();
        let cf = category_filter.get();
        let col = sort_col.get();
        let asc = sort_asc.get();
        let mut out: Vec<TransferRow> = transfers
            .get()
            .into_iter()
            .filter(|t| {
                if !transfer_matches_state(t, &sf) {
                    return false;
                }
                if bf != "all" && !t.backend.to_lowercase().contains(&bf) {
                    return false;
                }
                if tf != "all" && t.tracker != tf {
                    return false;
                }
                if cf != "all" && t.category != cf {
                    return false;
                }
                if !q.is_empty() {
                    let hit = t.name.to_lowercase().contains(&q)
                        || t.hash.to_lowercase().contains(&q)
                        || t.tracker.to_lowercase().contains(&q)
                        || t.category.to_lowercase().contains(&q)
                        || t.client_state.to_lowercase().contains(&q)
                        || t.tags.iter().any(|tg| tg.to_lowercase().contains(&q));
                    if !hit {
                        return false;
                    }
                }
                true
            })
            .collect();

        out.sort_by(|a, b| {
            let ord = match col.as_str() {
                "activity" => {
                    let rank = |t: &TransferRow| -> (u8, std::cmp::Reverse<u64>) {
                        if t.dl > 0 || t.ul > 0 {
                            return (0, std::cmp::Reverse(t.dl.saturating_add(t.ul)));
                        }
                        let tier = match transfer_bucket(&t.state, &t.client_state) {
                            TransferBucket::Checking => 1,
                            TransferBucket::Queued => 2,
                            TransferBucket::StalledDl | TransferBucket::Error => 3,
                            TransferBucket::Downloading => 3,
                            TransferBucket::Seeding => 4,
                            TransferBucket::Paused => 5,
                        };
                        (tier, std::cmp::Reverse(0))
                    };
                    rank(a)
                        .cmp(&rank(b))
                        .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                }
                "state" => a
                    .state
                    .cmp(&b.state)
                    .then_with(|| a.client_state.cmp(&b.client_state)),
                "progress" => a.pct.total_cmp(&b.pct),
                "speed" => (a.dl + a.ul).cmp(&(b.dl + b.ul)),
                "size" => a.total_bytes.cmp(&b.total_bytes),
                "ratio" => a.ratio.total_cmp(&b.ratio),
                _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            };
            if asc {
                ord
            } else {
                ord.reverse()
            }
        });
        out
    });

    // O(1) map by hash for live cell updates without DOM churn
    let row_by_hash = Memo::new(move |_| -> HashMap<String, TransferRow> {
        transfers
            .get()
            .into_iter()
            .map(|r| (r.hash.clone(), r))
            .collect()
    });

    // Virtual window tied to density & dynamic viewport height
    let vwin = Memo::new(move |_| {
        let total = filtered_rows.with(|v| v.len());
        let row_h = if app.density.get() == "compact" {
            46.0
        } else {
            58.0
        };
        let vp_h = window()
            .inner_height()
            .ok()
            .and_then(|v| v.as_f64())
            .filter(|h| *h > 0.0)
            .unwrap_or(720.0);
        let table_vp = (vp_h - 290.0).max(420.0);
        calc_virtual_window(total, scroll_top.get(), table_vp, row_h, 6)
    });

    // Keyboard row navigation (j/k/Space/Enter), cleaned up on unmount
    {
        let on_key =
            Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new(move |ev: web_sys::KeyboardEvent| {
                if app.cmd_open.get_untracked()
                    || app.transfer_add_open.get_untracked()
                    || app.transfer_remove_target.get_untracked().is_some()
                    || app.danger_confirm.get_untracked().is_some()
                    || inspected_hash.get_untracked().is_some()
                {
                    return;
                }
                if let Some(target) = ev
                    .target()
                    .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
                {
                    let tag = target.tag_name().to_ascii_uppercase();
                    if matches!(tag.as_str(), "INPUT" | "TEXTAREA" | "SELECT" | "BUTTON") {
                        return;
                    }
                }
                let list = filtered_rows.get_untracked();
                if list.is_empty() {
                    return;
                }
                match ev.key().as_str() {
                    "j" | "ArrowDown" => {
                        ev.prevent_default();
                        let next = match focused_idx.get_untracked() {
                            Some(i) => (i + 1).min(list.len() - 1),
                            None => 0,
                        };
                        focused_idx.set(Some(next));
                    }
                    "k" | "ArrowUp" => {
                        ev.prevent_default();
                        let next = match focused_idx.get_untracked() {
                            Some(i) => i.saturating_sub(1),
                            None => 0,
                        };
                        focused_idx.set(Some(next));
                    }
                    " " => {
                        if let Some(idx) = focused_idx.get_untracked() {
                            if let Some(row) = list.get(idx) {
                                ev.prevent_default();
                                let h = row.hash.clone();
                                selected_hashes.update(|set| {
                                    if !set.remove(&h) {
                                        set.insert(h);
                                    }
                                });
                            }
                        }
                    }
                    "Enter" => {
                        if let Some(idx) = focused_idx.get_untracked() {
                            if let Some(row) = list.get(idx) {
                                ev.prevent_default();
                                open_inspector(row.hash.clone());
                            }
                        }
                    }
                    _ => {}
                }
            });
        let key_stored = StoredValue::new_local(on_key);
        if let Some(doc) = window().document() {
            let _ = key_stored.with_value(|c| {
                doc.add_event_listener_with_callback("keydown", c.as_ref().unchecked_ref())
            });
        }
        on_cleanup(move || {
            if let Some(doc) = window().document() {
                let _ = key_stored.with_value(|c| {
                    doc.remove_event_listener_with_callback("keydown", c.as_ref().unchecked_ref())
                });
            }
            key_stored.dispose();
        });
    }

    let toggle_sort = move |col: &'static str| {
        if sort_col.get_untracked() == col {
            sort_asc.update(|a| *a = !*a);
        } else {
            sort_col.set(col.to_string());
            sort_asc.set(true);
        }
        scroll_top.set(0.0);
    };

    let run_batch_control = move |action: &'static str, ok_label: &'static str| {
        let hashes: Vec<String> = selected_hashes.get_untracked().into_iter().collect();
        if hashes.is_empty() {
            return;
        }
        batch_busy.set(true);
        spawn_local(async move {
            let mut ok = 0usize;
            let mut errs = Vec::new();
            for h in &hashes {
                match api_post(
                    &format!("/api/v1/transfers/{}/control", url_encode(h)),
                    json!({ "action": action }),
                )
                .await
                {
                    Ok(_) => ok += 1,
                    Err(e) => errs.push(e.to_string()),
                }
            }
            let _ = batch_busy.try_set(false);
            if errs.is_empty() {
                app.toast("ok", format!("{ok_label} ({ok} transfer(s))"));
            } else {
                app.toast(
                    "danger",
                    format!(
                        "{ok_label}: {ok}/{} succeeded; error: {}",
                        hashes.len(),
                        errs[0]
                    ),
                );
            }
            app.trigger_refresh();
        });
    };

    view! {
        <div class="page-wrap">
            // BT Health & Safety Strip (4 CVD-safe status pills + live bottleneck banner)
            <Show when=move || app.is_module_running("bt-native")>
                {move || {
                    let tel = bt_telemetry.get();
                    let diag = bt_diagnose.get();
                    let dials_v = bt_dials.get();

                    // 1. VPN / Proxy Guard
                    let ng = tel.get("network_guard");
                    let iface = ng.map(|x| s_field(x, &["bind_interface"])).unwrap_or("");
                    let iface_up = ng.map(|x| b_field(x, &["interface_up"])).unwrap_or(false);
                    let proxy_on = ng.map(|x| b_field(x, &["proxy_configured"])).unwrap_or(false);
                    let ks_tripped = ng.map(|x| b_field(x, &["kill_switch_tripped"])).unwrap_or(false);
                    let ks_blocks = ng
                        .map(|x| i_field(x, &["kill_switch_blocks"]))
                        .unwrap_or(0)
                        .max(tel.get("counters").map(|c| i_field(c, &["vpn_kill_switch_blocks"])).unwrap_or(0));
                    let (vpn_tone, vpn_icon, vpn_lbl) = if tel.is_null() {
                        ("info", IconKind::Shield, "VPN Guard: Loading...".to_string())
                    } else if ks_tripped {
                        ("danger", IconKind::Alert, format!("VPN Kill Switch: Blocked ({iface} down · {ks_blocks} blk)"))
                    } else if !iface.is_empty() && iface_up {
                        ("ok", IconKind::Shield, format!("VPN Guard: {iface} Bound"))
                    } else if proxy_on {
                        ("ok", IconKind::Shield, "Proxy Guard: Active".to_string())
                    } else if ks_blocks > 0 {
                        ("warn", IconKind::Warn, format!("VPN Guard: {ks_blocks} blk"))
                    } else {
                        ("info", IconKind::Info, "Network: Direct".to_string())
                    };

                    // 2. Port Reachability
                    let pm = tel.get("port_mapping");
                    let pm_active = pm.map(|x| b_field(x, &["active"])).unwrap_or(false);
                    let pm_proto = pm.map(|x| s_field(x, &["protocol"])).unwrap_or("");
                    let pm_port = pm.map(|x| i_field(x, &["mapped_external_port"])).unwrap_or(0);
                    let pm_err = pm.map(|x| s_field(x, &["last_error"])).unwrap_or("");
                    let listen_port = i_field(&tel, &["listen_port"]);
                    let listener_on = b_field(&tel, &["listener_running"]);
                    let inbound_cnt = tel
                        .get("counters")
                        .map(|c| i_field(c, &["inbound_connections_accepted"]))
                        .unwrap_or(0);
                    let (port_tone, port_icon, port_lbl) = if tel.is_null() {
                        ("info", IconKind::Info, "Port: Checking...".to_string())
                    } else if pm_active {
                        let p = if pm_port > 0 { pm_port } else { listen_port };
                        ("ok", IconKind::Check, format!("Port {p} Open ({pm_proto} · {inbound_cnt} in)"))
                    } else if inbound_cnt > 0 {
                        ("ok", IconKind::Check, format!("Port {listen_port} Reachable ({inbound_cnt} in)"))
                    } else if !pm_err.is_empty() {
                        ("warn", IconKind::Warn, format!("Port {listen_port}: {pm_err}"))
                    } else if listener_on {
                        ("info", IconKind::Info, format!("Port {listen_port} Listening (0 in)"))
                    } else {
                        ("warn", IconKind::Warn, "Port Listener Off".to_string())
                    };

                    // 3. BTN/PTP Gate
                    let strict = b_field(&tel, &["strict_private_mode_active"]);
                    let audit = tel.get("compliance_audit");
                    let compliant = audit.map(|a| b_field(a, &["overall_compliant"])).unwrap_or(true);
                    let checks_passed = audit
                        .and_then(Value::as_object)
                        .map(|m| {
                            m.iter()
                                .filter(|(k, v)| k.as_str() != "overall_compliant" && v.as_bool() == Some(true))
                                .count()
                        })
                        .unwrap_or(0);
                    let wl_blocks = tel
                        .get("counters")
                        .map(|c| i_field(c, &["strict_whitelist_blocks"]))
                        .unwrap_or(0);
                    let (gate_tone, gate_icon, gate_lbl) = if tel.is_null() {
                        ("info", IconKind::Shield, "BTN/PTP Gate: Loading...".to_string())
                    } else if !compliant {
                        ("danger", IconKind::Alert, format!("BTN/PTP Gate: Violation ({checks_passed}/13)"))
                    } else if strict {
                        ("ok", IconKind::Shield, format!("BTN/PTP Gate: Fail-Closed · {checks_passed}/13 ({wl_blocks} blk)"))
                    } else {
                        ("warn", IconKind::Warn, format!("BTN/PTP Gate: Strict Off · {checks_passed}/13"))
                    };

                    // 4. Memory / Autopilot
                    let rss_bytes = tel
                        .get("host_memory")
                        .map(|h| i_field(h, &["process_rss_bytes"]))
                        .unwrap_or(0)
                        .max(i_field(&tel, &["process_rss_bytes"]))
                        .max(0) as u64;
                    let rss_mib = rss_bytes / (1024 * 1024);
                    let pressure = tel
                        .get("host_memory")
                        .map(|h| s_field(h, &["pressure_level"]))
                        .filter(|s| !s.is_empty())
                        .unwrap_or("normal");
                    let auto_on = if !dials_v.is_null() {
                        b_field(&dials_v, &["auto_tune_enabled"])
                    } else {
                        b_field(&diag, &["auto_tune_enabled"])
                    };
                    let (mem_tone, mem_icon) = match pressure.to_ascii_lowercase().as_str() {
                        "high" | "critical" => ("danger", IconKind::Alert),
                        "elevated" => ("warn", IconKind::Warn),
                        _ => ("ok", IconKind::Sliders),
                    };
                    let mem_lbl = format!(
                        "RSS {rss_mib} MiB · {pressure} · Auto-Tune {}",
                        if auto_on { "On" } else { "Off" }
                    );

                    // Bottlenecks from /api/v1/transfers/bt-diagnose
                    let bottlenecks = arr_field(&diag, &["bottlenecks"]).to_vec();
                    let top_bn = bottlenecks.first().cloned();
                    let bn_count = bottlenecks.len();

                    view! {
                        <div class="stack" style="gap:8px;">
                            <div class="bt-health-strip" role="region" aria-label="BitTorrent Health and Safety Strip">
                                <span class="bt-health-pill" title="Network Guard / VPN Kill-Switch status">
                                    <StatusBadge tone=vpn_tone icon=vpn_icon label=vpn_lbl />
                                </span>
                                <span class="bt-health-pill" title="Listener & NAT-PMP/UPnP Port Reachability">
                                    <StatusBadge tone=port_tone icon=port_icon label=port_lbl />
                                </span>
                                <button
                                    class="bt-health-btn"
                                    type="button"
                                    title="Click to inspect Private Tracker Compliance Audit & Whitelist Gate"
                                    on:click=move |_| compliance_open.update(|v| *v = !*v)
                                >
                                    <StatusBadge tone=gate_tone icon=gate_icon label=gate_lbl />
                                </button>
                                <button
                                    class="bt-health-btn"
                                    type="button"
                                    title="Click to open BT Tuning Dials & RL Autopilot Drawer"
                                    on:click=move |_| app.transfer_dials_open.update(|v| *v = !*v)
                                >
                                    <StatusBadge tone=mem_tone icon=mem_icon label=mem_lbl />
                                </button>
                            </div>

                            {top_bn.map(|bn| {
                                let sev = s_field(&bn, &["severity"]).to_string();
                                let sum = s_field(&bn, &["summary"]).to_string();
                                let act = s_field(&bn, &["suggested_action"]).to_string();
                                let cls = if sev.eq_ignore_ascii_case("high") { "banner danger" } else { "banner warn" };
                                view! {
                                    <div class=cls role="status">
                                        <div class="flex wrap" style="min-width:0;flex:1;">
                                            <StatusBadge
                                                tone={if sev.eq_ignore_ascii_case("high") { "danger" } else { "warn" }}
                                                label=format!("BT Bottleneck ({bn_count})")
                                            />
                                            <span style="font-weight:600;">{sum}</span>
                                            {(!act.is_empty()).then(|| view! { <span class="field-hint">{act}</span> })}
                                        </div>
                                        <button
                                            class="btn xs"
                                            type="button"
                                            on:click=move |_| app.transfer_dials_open.set(true)
                                        >"Open Dials"</button>
                                    </div>
                                }
                            })}

                            <Show when=move || compliance_open.get()>
                                {move || {
                                    let t = bt_telemetry.get();
                                    let audit_obj = t.get("compliance_audit").and_then(Value::as_object).cloned();
                                    let violations = t
                                        .get("compliance_audit")
                                        .map(|a| arr_field(a, &["violations"]).to_vec())
                                        .unwrap_or_default();
                                    let ssrf = t.get("counters").map(|c| i_field(c, &["ssrf_blocks"])).unwrap_or(0);
                                    let wl = t.get("counters").map(|c| i_field(c, &["strict_whitelist_blocks"])).unwrap_or(0);
                                    let bep27 = t.get("counters").map(|c| i_field(c, &["bep27_private_guards_enforced"])).unwrap_or(0);
                                    view! {
                                        <div class="card">
                                            <div class="card-head">
                                                <div>
                                                    <div class="card-title">"Private Tracker Compliance Audit & BTN/PTP Gate"</div>
                                                    <div class="card-sub">{format!("Whitelist blocks: {wl} · SSRF blocks: {ssrf} · BEP-27 guards: {bep27}")}</div>
                                                </div>
                                                <button class="btn xs" type="button" on:click=move |_| compliance_open.set(false)>"Close"</button>
                                            </div>
                                            {(!violations.is_empty()).then(|| view! {
                                                <div class="banner danger">
                                                    <span>{format!("Violations: {}", violations.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("; "))}</span>
                                                </div>
                                            })}
                                            <div class="flex wrap">
                                                {audit_obj.unwrap_or_default().into_iter().filter_map(|(k, v)| {
                                                    v.as_bool().map(|ok| {
                                                        view! {
                                                            <StatusBadge
                                                                tone={if ok { "ok" } else { "danger" }}
                                                                label=k.replace('_', " ")
                                                            />
                                                        }
                                                    })
                                                }).collect_view()}
                                            </div>
                                        </div>
                                    }
                                }}
                            </Show>
                        </div>
                    }
                }}
            </Show>

            <div class="toolbar">
                <div class="toolbar-group">
                    <button class="btn sm primary" type="button" on:click=move |_| {
                        app.transfer_add_open.set(true);
                        if bt_telemetry.get_untracked().is_null() {
                            fetch_bt_health();
                        }
                    }>
                        <Icon kind=IconKind::Plus size=14 />
                        <span>"Add Transfer"</span>
                    </button>
                    <Show when=move || app.is_module_running("bt-native")>
                        <button
                            class=move || if app.transfer_dials_open.get() { "btn sm primary" } else { "btn sm" }
                            type="button"
                            on:click=move |_| app.transfer_dials_open.update(|v| *v = !*v)
                        >
                            <Icon kind=IconKind::Sliders size=14 />
                            <span>"BT Dials & RL"</span>
                        </button>
                    </Show>
                    <button class="btn sm" type="button" on:click=move |_| app.navigate(Route::Globe)>
                        <Icon kind=IconKind::Globe size=14 />
                        <span>"Swarm Globe"</span>
                    </button>
                </div>
                <div class="toolbar-group">
                    <input
                        type="search"
                        class="input-sm"
                        style="width:220px;"
                        placeholder="Filter name, hash, tracker, tag..."
                        prop:value=move || search_raw.get()
                        on:input=move |ev| search_raw.set(event_target_value(&ev))
                    />
                    <select
                        class="input-sm"
                        prop:value=move || state_filter.get()
                        on:change=move |ev| { state_filter.set(event_target_value(&ev)); scroll_top.set(0.0); }
                    >
                        <option value="all">"All States"</option>
                        <option value="active">"Active"</option>
                        <option value="downloading">"Downloading"</option>
                        <option value="seeding">"Seeding"</option>
                        <option value="stalled_dl">"Stalled DL"</option>
                        <option value="paused">"Paused"</option>
                        <option value="queued">"Queued"</option>
                        <option value="checking">"Checking"</option>
                        <option value="error">"Error"</option>
                    </select>
                    <select class="input-sm" on:change=move |ev| { backend_filter.set(event_target_value(&ev)); scroll_top.set(0.0); }>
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
                    <Show when=move || sort_col.get() != "activity">
                        <button
                            class="btn xs"
                            type="button"
                            title="Reset sort to active speed / activity order"
                            on:click=move |_| {
                                sort_col.set("activity".to_string());
                                sort_asc.set(true);
                                scroll_top.set(0.0);
                            }
                        >"Sort: Activity"</button>
                    </Show>
                    <span class="badge mono" title="Filtered / total transfers">
                        {move || format!("{}/{}", filtered_rows.with(|v| v.len()), transfers.with(|v| v.len()))}
                    </span>
                </div>
            </div>

            // Fleet Summary & Status Filter Strip
            {move || {
                let all = transfers.get();
                let mut c_active = 0usize;
                let mut c_dl = 0usize;
                let mut c_seed = 0usize;
                let mut c_stalled = 0usize;
                let mut c_paused = 0usize;
                let mut c_err = 0usize;
                let mut total_sz = 0u64;
                let mut total_dl = 0u64;
                let mut total_ul = 0u64;
                let mut trackers = BTreeSet::<String>::new();
                let mut cats = BTreeSet::<String>::new();
                for t in &all {
                    total_sz = total_sz.saturating_add(t.total_bytes);
                    total_dl = total_dl.saturating_add(t.dl);
                    total_ul = total_ul.saturating_add(t.ul);
                    if t.dl > 0 || t.ul > 0 {
                        c_active += 1;
                    }
                    match transfer_bucket(&t.state, &t.client_state) {
                        TransferBucket::Downloading => c_dl += 1,
                        TransferBucket::StalledDl => { c_dl += 1; c_stalled += 1; }
                        TransferBucket::Seeding => c_seed += 1,
                        TransferBucket::Paused => c_paused += 1,
                        TransferBucket::Error => c_err += 1,
                        TransferBucket::Checking | TransferBucket::Queued => {}
                    }
                    if !t.tracker.is_empty() {
                        trackers.insert(t.tracker.clone());
                    }
                    if !t.category.is_empty() {
                        cats.insert(t.category.clone());
                    }
                }
                let chips = [
                    ("all", "All", all.len()),
                    ("active", "Active", c_active),
                    ("downloading", "Downloading", c_dl),
                    ("seeding", "Seeding", c_seed),
                    ("stalled_dl", "Stalled DL", c_stalled),
                    ("paused", "Paused", c_paused),
                    ("error", "Error", c_err),
                ];
                view! {
                    <div class="transfers-summary-bar" role="region" aria-label="Fleet Summary and Filters">
                        <div class="chip-bar">
                            {chips.into_iter().map(|(id, lbl, cnt)| {
                                view! {
                                    <button
                                        class=move || if state_filter.get() == id { "chip active" } else { "chip" }
                                        type="button"
                                        on:click=move |_| {
                                            state_filter.set(id.to_string());
                                            scroll_top.set(0.0);
                                        }
                                    >
                                        <span>{lbl}</span>
                                        <span class="mono">{cnt.to_string()}</span>
                                    </button>
                                }
                            }).collect_view()}
                        </div>
                        <div class="toolbar-group">
                            <select
                                class="input-sm"
                                aria-label="Filter by tracker"
                                prop:value=move || tracker_filter.get()
                                on:change=move |ev| { tracker_filter.set(event_target_value(&ev)); scroll_top.set(0.0); }
                            >
                                <option value="all">"All Trackers"</option>
                                {trackers.into_iter().map(|tr| view! { <option value=tr.clone()>{tr.clone()}</option> }).collect_view()}
                            </select>
                            <select
                                class="input-sm"
                                aria-label="Filter by category"
                                prop:value=move || category_filter.get()
                                on:change=move |ev| { category_filter.set(event_target_value(&ev)); scroll_top.set(0.0); }
                            >
                                <option value="all">"All Categories"</option>
                                {cats.into_iter().map(|c| view! { <option value=c.clone()>{c.clone()}</option> }).collect_view()}
                            </select>
                            <span class="badge mono" title="Fleet total size & live transfer speed">
                                {format!("{} · ↓ {} · ↑ {}", fmt_bytes(total_sz), fmt_speed(total_dl), fmt_speed(total_ul))}
                            </span>
                        </div>
                    </div>
                }
            }}

            // Sticky Batch Action Toolbar
            <Show when=move || !selected_hashes.with(|s| s.is_empty())>
                <div class="batch-bar" role="toolbar" aria-label="Batch Transfer Actions">
                    <span class="badge accent mono">
                        {move || format!("{} selected", selected_hashes.with(|s| s.len()))}
                    </span>
                    <div class="flex wrap">
                        <button
                            class="btn sm"
                            type="button"
                            disabled=move || batch_busy.get()
                            on:click=move |_| run_batch_control("pause", "Paused")
                        >"Pause"</button>
                        <button
                            class="btn sm primary"
                            type="button"
                            disabled=move || batch_busy.get()
                            on:click=move |_| run_batch_control("resume", "Resumed")
                        >"Resume"</button>
                        <button
                            class="btn sm"
                            type="button"
                            disabled=move || batch_busy.get()
                            on:click=move |_| run_batch_control("recheck", "Recheck started")
                        >"Recheck"</button>
                        <button
                            class="btn sm danger"
                            type="button"
                            disabled=move || batch_busy.get()
                            on:click=move |_| {
                                let hashes: Vec<String> = selected_hashes.get_untracked().into_iter().collect();
                                let map = row_by_hash.get_untracked();
                                let any_priv = hashes.iter().any(|h| map.get(h).map(|r| r.is_private).unwrap_or(false));
                                let label = if hashes.len() == 1 {
                                    map.get(&hashes[0]).map(|r| r.name.clone()).unwrap_or_else(|| hashes[0].clone())
                                } else {
                                    format!("{} selected transfers", hashes.len())
                                };
                                let tracker = if hashes.len() == 1 {
                                    map.get(&hashes[0]).map(|r| r.tracker.clone()).unwrap_or_default()
                                } else {
                                    "Multiple trackers".to_string()
                                };
                                app.transfer_remove_target.set(Some(TransferRemoveTarget {
                                    hashes,
                                    label,
                                    is_private: any_priv,
                                    tracker,
                                }));
                            }
                        >"Remove"</button>
                        <button
                            class="btn sm ghost"
                            type="button"
                            on:click=move |_| selected_hashes.set(BTreeSet::new())
                        >"Clear"</button>
                    </div>
                </div>
            </Show>

            // 3-Layer Server-Driven BT Dials Drawer
            <Show when=move || app.transfer_dials_open.get()>
                {move || {
                    let dv = bt_dials.get();
                    let epoch = i_field(&dv, &["tuning_epoch"]);
                    let auto_on = b_field(&dv, &["auto_tune_enabled"]);
                    let pressure = s_field(&dv, &["pressure_level"]).to_string();
                    let specs = arr_field(&dv, &["specs"]).to_vec();
                    let current_dials = dv.get("dials").and_then(Value::as_object).cloned().unwrap_or_default();
                    let canary = dv.get("canary").filter(|c| b_field(c, &["active"])).cloned();

                    let macro_specs: Vec<Value> = specs
                        .iter()
                        .filter(|s| s_field(s, &["tier"]) == "macro")
                        .cloned()
                        .collect();
                    let adv_specs: Vec<Value> = specs
                        .iter()
                        .filter(|s| s_field(s, &["tier"]) != "macro")
                        .cloned()
                        .collect();
                    let macro_cnt = macro_specs.len();
                    let adv_cnt = adv_specs.len();

                    let render_dial_list = move |list: Vec<Value>, cur_map: serde_json::Map<String, Value>| {
                        view! {
                            <div class="dial-grid">
                                {list.into_iter().map(|spec| {
                                    let key = s_field(&spec, &["key"]).to_string();
                                    let unit = s_field(&spec, &["unit"]).to_string();
                                    let subsys = s_field(&spec, &["subsystem"]).to_string();
                                    let desc = s_field(&spec, &["description"]).to_string();
                                    let hmin = i_field(&spec, &["hard_min"]).max(0) as u64;
                                    let hmax = i_field(&spec, &["hard_max"]).max(0) as u64;
                                    let cur_val = cur_map
                                        .get(&key)
                                        .and_then(Value::as_u64)
                                        .unwrap_or_else(|| i_field(&spec, &["default"]).max(0) as u64);
                                    let k_val = key.clone();
                                    let k_rng = key.clone();
                                    let k_num = key.clone();
                                    let k_dirty = key.clone();
                                    let label = key.replace('_', " ");
                                    view! {
                                        <div class="subbox dial-item">
                                            <div class="row" style="gap:6px;">
                                                <span class="field-label">{label}</span>
                                                <span class="badge mono">{format!("{subsys} · {hmin}..{hmax} {unit}")}</span>
                                            </div>
                                            <div class="field-hint">{desc}</div>
                                            <div class="flex" style="gap:8px;margin-top:4px;">
                                                <input
                                                    type="range"
                                                    min=hmin.to_string()
                                                    max=hmax.to_string()
                                                    style="flex:1;"
                                                    prop:value=move || {
                                                        draft_dials
                                                            .get()
                                                            .get(&k_val)
                                                            .copied()
                                                            .unwrap_or(cur_val)
                                                            .to_string()
                                                    }
                                                    on:input=move |ev| {
                                                        if let Ok(n) = event_target_value(&ev).trim().parse::<u64>() {
                                                            let clamped = n.clamp(hmin, hmax);
                                                            draft_dials.update(|m| {
                                                                if clamped == cur_val {
                                                                    m.remove(&k_rng);
                                                                } else {
                                                                    m.insert(k_rng.clone(), clamped);
                                                                }
                                                            });
                                                        }
                                                    }
                                                />
                                                <input
                                                    type="number"
                                                    class="input-sm mono"
                                                    style="width:92px;"
                                                    min=hmin.to_string()
                                                    max=hmax.to_string()
                                                    prop:value=move || {
                                                        draft_dials
                                                            .get()
                                                            .get(&k_dirty)
                                                            .copied()
                                                            .unwrap_or(cur_val)
                                                            .to_string()
                                                    }
                                                    on:input=move |ev| {
                                                        if let Ok(n) = event_target_value(&ev).trim().parse::<u64>() {
                                                            let clamped = n.clamp(hmin, hmax);
                                                            draft_dials.update(|m| {
                                                                if clamped == cur_val {
                                                                    m.remove(&k_num);
                                                                } else {
                                                                    m.insert(k_num.clone(), clamped);
                                                                }
                                                            });
                                                        }
                                                    }
                                                />
                                            </div>
                                        </div>
                                    }
                                }).collect_view()}
                            </div>
                        }
                    };

                    view! {
                        <div class="drawer-backdrop" on:click=move |_| app.transfer_dials_open.set(false)>
                            <aside class="drawer-panel wide" role="dialog" aria-modal="true" aria-label="Native BT Dials and Autopilot" on:click=move |ev| ev.stop_propagation()>
                                <div class="drawer-head">
                                    <div>
                                        <h3>"Native BT Engine — 3-Layer Tuning Dials"</h3>
                                        <div class="field-hint mono">{format!("Epoch #{epoch} · Pressure: {pressure} · {} server specs", specs.len())}</div>
                                    </div>
                                    <div class="flex">
                                        <button class="btn sm" type="button" on:click=move |_| load_bt_dials()>"Refresh"</button>
                                        <button class="btn sm" type="button" on:click=move |_| app.transfer_dials_open.set(false)>"Close"</button>
                                    </div>
                                </div>
                                <div class="drawer-body">
                                    // Layer 1: Safe Presets, RL Auto-Tune & Active Canary Banner
                                    <div class="subbox stack">
                                        <div class="row">
                                            <span class="field-label">"Layer 1 · Safe Presets & RL Autopilot"</span>
                                            <div class="flex wrap">
                                                <button
                                                    class=if auto_on { "btn sm primary" } else { "btn sm" }
                                                    type="button"
                                                    disabled=move || dials_busy.get()
                                                    on:click=move |_| {
                                                        dials_busy.set(true);
                                                        let next = !auto_on;
                                                        spawn_local(async move {
                                                            let res = api_post(
                                                                "/api/v1/transfers/bt-rl",
                                                                json!({ "action": "set_enabled", "enabled": next }),
                                                            )
                                                            .await;
                                                            let _ = dials_busy.try_set(false);
                                                            match res {
                                                                Ok(v) => {
                                                                    let _ = bt_dials.try_set(v);
                                                                    app.toast("ok", if next { "RL Auto-Tune enabled" } else { "RL Auto-Tune paused" });
                                                                }
                                                                Err(e) => app.toast("danger", format!("RL toggle failed: {e}")),
                                                            }
                                                        });
                                                    }
                                                >{if auto_on { "RL Auto-Tune: ON" } else { "RL Auto-Tune: OFF" }}</button>
                                                <button
                                                    class="btn sm"
                                                    type="button"
                                                    disabled=move || dials_busy.get()
                                                    on:click=move |_| {
                                                        dials_busy.set(true);
                                                        spawn_local(async move {
                                                            let res = api_post(
                                                                "/api/v1/transfers/bt-rl",
                                                                json!({ "action": "reset_all" }),
                                                            )
                                                            .await;
                                                            let _ = dials_busy.try_set(false);
                                                            match res {
                                                                Ok(v) => {
                                                                    let _ = bt_dials.try_set(v);
                                                                    app.toast("ok", "RL bandit state reset");
                                                                }
                                                                Err(e) => app.toast("danger", format!("RL reset failed: {e}")),
                                                            }
                                                        });
                                                    }
                                                >"Reset RL"</button>
                                            </div>
                                        </div>
                                        <div class="flex wrap">
                                            {dial_presets().into_iter().map(|(name, tip, patch)| {
                                                let p_name = name.to_string();
                                                view! {
                                                    <button
                                                        class="btn sm"
                                                        type="button"
                                                        title=tip
                                                        disabled=move || dials_busy.get()
                                                        on:click=move |_| {
                                                            dials_busy.set(true);
                                                            let payload = json!({
                                                                "patch": patch.clone(),
                                                                "canary_ttl_secs": 180,
                                                                "reason": format!("preset:{p_name}")
                                                            });
                                                            let lbl = p_name.clone();
                                                            spawn_local(async move {
                                                                let res = api_post("/api/v1/transfers/bt-dials", payload).await;
                                                                let _ = dials_busy.try_set(false);
                                                                match res {
                                                                    Ok(v) => {
                                                                        let _ = bt_dials.try_set(v);
                                                                        let _ = draft_dials.try_set(BTreeMap::new());
                                                                        app.toast("ok", format!("Applied preset '{lbl}' (180s canary)"));
                                                                    }
                                                                    Err(e) => app.toast("danger", format!("Preset apply failed: {e}")),
                                                                }
                                                            });
                                                        }
                                                    >{name}</button>
                                                }
                                            }).collect_view()}
                                        </div>
                                    </div>

                                    {canary.map(|c| {
                                        let ttl = i_field(&c, &["ttl_secs"]);
                                        let exp = short_iso_time(s_field(&c, &["expires_at_utc"]));
                                        let reason = s_field(&c, &["reason"]).to_string();
                                        let prev = c.get("previous_dials").and_then(Value::as_object).cloned().unwrap_or_default();
                                        let patch = c.get("applied_patch").and_then(Value::as_object).cloned().unwrap_or_default();
                                        let diffs: Vec<String> = patch
                                            .iter()
                                            .map(|(k, v)| {
                                                let old = prev.get(k).and_then(Value::as_u64).map(|x| x.to_string()).unwrap_or_else(|| "?".to_string());
                                                let new = v.as_u64().map(|x| x.to_string()).unwrap_or_else(|| v.to_string());
                                                format!("{k}: {old} → {new}")
                                            })
                                            .collect();
                                        view! {
                                            <div class="banner warn" role="status">
                                                <div class="stack" style="gap:4px;flex:1;min-width:0;">
                                                    <div class="flex wrap">
                                                        <StatusBadge tone="warn" label=format!("Canary Active · TTL {ttl}s (exp {exp})") />
                                                        <span class="field-hint">{reason}</span>
                                                    </div>
                                                    <div class="mono field-hint">{diffs.join(" · ")}</div>
                                                </div>
                                                <div class="flex">
                                                    <button class="btn sm primary" type="button" on:click=move |_| {
                                                        spawn_local(async move {
                                                            match api_post("/api/v1/transfers/bt-dials/commit", json!({})).await {
                                                                Ok(v) => {
                                                                    let _ = bt_dials.try_set(v);
                                                                    app.toast("ok", "Canary dials committed");
                                                                }
                                                                Err(e) => app.toast("danger", format!("Commit failed: {e}")),
                                                            }
                                                        });
                                                    }>"Commit"</button>
                                                    <button class="btn sm danger" type="button" on:click=move |_| {
                                                        spawn_local(async move {
                                                            match api_post("/api/v1/transfers/bt-dials/rollback", json!({})).await {
                                                                Ok(v) => {
                                                                    let _ = bt_dials.try_set(v);
                                                                    let _ = draft_dials.try_set(BTreeMap::new());
                                                                    app.toast("ok", "Canary rolled back");
                                                                }
                                                                Err(e) => app.toast("danger", format!("Rollback failed: {e}")),
                                                            }
                                                        });
                                                    }>"Rollback"</button>
                                                </div>
                                            </div>
                                        }
                                    })}

                                    <Show when=move || !draft_dials.with(|m| m.is_empty())>
                                        <div class="banner info">
                                            <span>{move || format!("{} pending dial change(s) ready to apply as a 180s canary.", draft_dials.with(|m| m.len()))}</span>
                                            <div class="flex">
                                                <button class="btn sm ghost" type="button" on:click=move |_| draft_dials.set(BTreeMap::new())>"Discard"</button>
                                                <button
                                                    class="btn sm primary"
                                                    type="button"
                                                    disabled=move || dials_busy.get()
                                                    on:click=move |_| {
                                                        let patch_map = draft_dials.get_untracked();
                                                        if patch_map.is_empty() {
                                                            return;
                                                        }
                                                        dials_busy.set(true);
                                                        spawn_local(async move {
                                                            let res = api_post(
                                                                "/api/v1/transfers/bt-dials",
                                                                json!({
                                                                    "patch": patch_map,
                                                                    "canary_ttl_secs": 180,
                                                                    "reason": "ui_dials_drawer"
                                                                }),
                                                            )
                                                            .await;
                                                            let _ = dials_busy.try_set(false);
                                                            match res {
                                                                Ok(v) => {
                                                                    let _ = bt_dials.try_set(v);
                                                                    let _ = draft_dials.try_set(BTreeMap::new());
                                                                    app.toast("ok", "Applied dial changes (180s canary)");
                                                                }
                                                                Err(e) => app.toast("danger", format!("Dial update failed: {e}")),
                                                            }
                                                        });
                                                    }
                                                >"Apply Canary"</button>
                                            </div>
                                        </div>
                                    </Show>

                                    // Layer 2: 18 Macro Dials rendered dynamically from server specs
                                    <div class="stack" style="gap:8px;">
                                        <div class="row">
                                            <span class="field-label">{format!("Layer 2 · Macro Dials ({macro_cnt})")}</span>
                                            <span class="field-hint">"Server-driven schema from /api/v1/transfers/bt-dials"</span>
                                        </div>
                                        {if specs.is_empty() {
                                            view! { <div class="field-hint">"Loading tuning dials..."</div> }.into_any()
                                        } else {
                                            render_dial_list(macro_specs, current_dials.clone()).into_any()
                                        }}
                                    </div>

                                    // Layer 3: Collapsible Advanced (36) Accordion
                                    {(!adv_specs.is_empty()).then(|| view! {
                                        <details class="subbox">
                                            <summary style="cursor:pointer;font-weight:600;font-size:13px;">
                                                {format!("Layer 3 · Advanced Dials ({adv_cnt})")}
                                            </summary>
                                            <div style="margin-top:10px;">
                                                {render_dial_list(adv_specs, current_dials.clone())}
                                            </div>
                                        </details>
                                    })}
                                </div>
                            </aside>
                        </div>
                    }
                }}
            </Show>

            // Virtualized Transfers Table (<=40 rendered <tr> rows at 1,500+ transfers)
            {move || {
                let total_filtered = filtered_rows.with(|v| v.len());
                if total_filtered == 0 {
                    return view! { <EmptyState title="No transfers match filters".to_string() /> }.into_any();
                }
                let sort_arrow = move |col: &'static str| -> &'static str {
                    if sort_col.get() == col {
                        if sort_asc.get() { " ▲" } else { " ▼" }
                    } else {
                        ""
                    }
                };
                view! {
                    <div
                        class="table-wrap vscroll-table"
                        on:scroll=on_virtual_scroll(scroll_top)
                    >
                        <table>
                            <thead>
                                <tr>
                                    <th style="width:36px;">
                                        <input
                                            type="checkbox"
                                            aria-label="Select all visible transfers"
                                            prop:checked=move || {
                                                let list = filtered_rows.get();
                                                !list.is_empty()
                                                    && selected_hashes.with(|s| list.iter().all(|r| s.contains(&r.hash)))
                                            }
                                            on:change=move |ev| {
                                                let checked = event_target_checked(&ev);
                                                let list = filtered_rows.get_untracked();
                                                selected_hashes.update(|s| {
                                                    if checked {
                                                        for r in list {
                                                            s.insert(r.hash);
                                                        }
                                                    } else {
                                                        s.clear();
                                                    }
                                                });
                                            }
                                        />
                                    </th>
                                    <th class="sortable-th" on:click=move |_| toggle_sort("name")>{move || format!("Name & Tracker{}", sort_arrow("name"))}</th>
                                    <th class="sortable-th" on:click=move |_| toggle_sort("state")>{move || format!("State{}", sort_arrow("state"))}</th>
                                    <th class="sortable-th" on:click=move |_| toggle_sort("progress")>{move || format!("Progress{}", sort_arrow("progress"))}</th>
                                    <th class="sortable-th" on:click=move |_| toggle_sort("speed")>{move || format!("Speed (↓ / ↑){}", sort_arrow("speed"))}</th>
                                    <th class="sortable-th" on:click=move |_| toggle_sort("size")>{move || format!("Size{}", sort_arrow("size"))}</th>
                                    <th class="sortable-th" on:click=move |_| toggle_sort("ratio")>{move || format!("Ratio / Up{}", sort_arrow("ratio"))}</th>
                                    <th>"Actions"</th>
                                </tr>
                            </thead>
                            <tbody>
                                {move || {
                                    let top = vwin.get().top_pad_px;
                                    (top > 0.0).then(|| view! {
                                        <tr aria-hidden="true" class="vpad-row">
                                            <td colspan="8" style=format!("height:{top:.0}px;padding:0;border:none;")></td>
                                        </tr>
                                    })
                                }}
                                <For
                                    each=move || {
                                        let w = vwin.get();
                                        let list = filtered_rows.get();
                                        let start = w.start.min(list.len());
                                        let end = w.end.min(list.len());
                                        (start..end)
                                            .map(|idx| (idx, list[idx].hash.clone()))
                                            .collect::<Vec<_>>()
                                    }
                                    key=|(_idx, hash)| hash.clone()
                                    children=move |(idx, hash)| {
                                        let h_cls = hash.clone();
                                        let h_foc = hash.clone();
                                        let h_chk = hash.clone();
                                        let h_chk_val = hash.clone();
                                        let h_open = hash.clone();
                                        let h_cell = hash.clone();
                                        let h_st = hash.clone();
                                        let h_pct = hash.clone();
                                        let h_spd = hash.clone();
                                        let h_sz = hash.clone();
                                        let h_rat = hash.clone();
                                        let h_act = hash.clone();
                                        let row_h_style = move || {
                                            let h = if app.density.get() == "compact" { 46 } else { 58 };
                                            format!("height:{h}px;")
                                        };
                                        view! {
                                            <tr
                                                class=move || {
                                                    let mut cls = "clickable".to_string();
                                                    if selected_hashes.with(|s| s.contains(&h_cls)) {
                                                        cls.push_str(" row-selected");
                                                    }
                                                    if focused_idx.get().and_then(|fi| {
                                                        filtered_rows.with(|v| v.get(fi).map(|r| r.hash == h_foc))
                                                    }) == Some(true) {
                                                        cls.push_str(" row-focused");
                                                    }
                                                    cls
                                                }
                                                style=row_h_style
                                                on:click=move |_| {
                                                    focused_idx.set(Some(idx));
                                                    open_inspector(h_open.clone());
                                                }
                                            >
                                                <td on:click=move |ev| ev.stop_propagation()>
                                                    <input
                                                        type="checkbox"
                                                        aria-label="Select transfer"
                                                        prop:checked=move || selected_hashes.with(|s| s.contains(&h_chk_val))
                                                        on:change=move |ev| {
                                                            let checked = event_target_checked(&ev);
                                                            let h = h_chk.clone();
                                                            selected_hashes.update(|s| {
                                                                if checked { s.insert(h); } else { s.remove(&h); }
                                                            });
                                                        }
                                                    />
                                                </td>
                                                <td>
                                                    {move || {
                                                        let Some(r) = row_by_hash.with(|m| m.get(&h_cell).cloned()) else {
                                                            return view! { <span></span> }.into_any();
                                                        };
                                                        let show_err_hint = !r.tracker_status.is_empty()
                                                            && (r.client_state.to_ascii_lowercase().contains("stall")
                                                                || r.state.to_ascii_lowercase().contains("err")
                                                                || r.tracker_status.to_ascii_lowercase().contains("err")
                                                                || r.tracker_status.to_ascii_lowercase().contains("unregistered"));
                                                        let tracker_line = if show_err_hint && !r.tracker.is_empty() {
                                                            format!("{} · {}", r.tracker, r.tracker_status)
                                                        } else if show_err_hint {
                                                            r.tracker_status.clone()
                                                        } else {
                                                            r.tracker.clone()
                                                        };
                                                        view! {
                                                            <div class="flex" style="gap:6px;min-width:0;">
                                                                <span class="sensitive-text trunc" style="font-weight:600;">{r.name}</span>
                                                                {r.is_private.then(|| view! {
                                                                    <span class="badge violet" title="Private tracker (BEP-27 locked)">
                                                                        <Icon kind=IconKind::Shield size=11 />
                                                                        <span>"Priv"</span>
                                                                    </span>
                                                                })}
                                                            </div>
                                                            <div class="flex" style="gap:4px;min-width:0;overflow:hidden;">
                                                                {(!tracker_line.is_empty()).then(|| view! {
                                                                    <span class="field-hint sensitive-text trunc">{tracker_line}</span>
                                                                })}
                                                                {(!r.category.is_empty()).then(|| view! {
                                                                    <span class="badge info">{r.category}</span>
                                                                })}
                                                                {r.tags.into_iter().take(2).map(|tg| view! {
                                                                    <span class="badge">{tg}</span>
                                                                }).collect_view()}
                                                            </div>
                                                        }.into_any()
                                                    }}
                                                </td>
                                                <td>
                                                    {move || {
                                                        let Some(r) = row_by_hash.with(|m| m.get(&h_st).cloned()) else {
                                                            return view! { <span></span> }.into_any();
                                                        };
                                                        let (tone, icon, lbl) = transfer_status_visual(&r.state, &r.client_state);
                                                        let tip = if r.tracker_status.is_empty() {
                                                            format!("state={} client_state={}", r.state, r.client_state)
                                                        } else {
                                                            format!("{} · {}", r.client_state, r.tracker_status)
                                                        };
                                                        view! {
                                                            <span title=tip>
                                                                <StatusBadge tone=tone icon=icon label=lbl />
                                                            </span>
                                                        }.into_any()
                                                    }}
                                                </td>
                                                <td style="min-width:120px;">
                                                    {move || {
                                                        let Some(r) = row_by_hash.with(|m| m.get(&h_pct).cloned()) else {
                                                            return view! { <span></span> }.into_any();
                                                        };
                                                        let eta = if r.pct < 100.0 && r.dl > 0 && r.total_bytes > r.downloaded_bytes {
                                                            let secs = ((r.total_bytes - r.downloaded_bytes) / r.dl) as i64;
                                                            format!(" · ETA {}", fmt_duration(secs))
                                                        } else {
                                                            String::new()
                                                        };
                                                        let fill_cls = match transfer_bucket(&r.state, &r.client_state) {
                                                            TransferBucket::Error => "progress-fill danger",
                                                            TransferBucket::StalledDl => "progress-fill warn",
                                                            TransferBucket::Seeding => "progress-fill ok",
                                                            _ if r.pct >= 100.0 => "progress-fill ok",
                                                            _ => "progress-fill",
                                                        };
                                                        view! {
                                                            <div class="mono" style="font-size:12px;">{format!("{:.1}%{eta}", r.pct)}</div>
                                                            <div class="progress-track"><div class=fill_cls style=format!("width:{:.1}%;", r.pct)></div></div>
                                                        }.into_any()
                                                    }}
                                                </td>
                                                <td class="mono nowrap">
                                                    {move || {
                                                        let (dl, ul) = row_by_hash.with(|m| m.get(&h_spd).map(|r| (r.dl, r.ul)).unwrap_or((0, 0)));
                                                        view! {
                                                            <div>{format!("↓ {}", fmt_speed(dl))}</div>
                                                            <div class="field-hint">{format!("↑ {}", fmt_speed(ul))}</div>
                                                        }
                                                    }}
                                                </td>
                                                <td class="mono nowrap">
                                                    {move || fmt_bytes(row_by_hash.with(|m| m.get(&h_sz).map(|r| r.total_bytes).unwrap_or(0)))}
                                                </td>
                                                <td class="mono nowrap sensitive-text">
                                                    {move || {
                                                        let (ratio, seed_secs, up_b) = row_by_hash.with(|m| {
                                                            m.get(&h_rat)
                                                                .map(|r| (r.ratio, r.seed_secs, r.uploaded_bytes))
                                                                .unwrap_or((0.0, 0, 0))
                                                        });
                                                        let top = if seed_secs > 0 {
                                                            format!("{ratio:.2} · {}", fmt_duration(seed_secs))
                                                        } else {
                                                            format!("{ratio:.2}")
                                                        };
                                                        let tip = row_by_hash.with(|m| {
                                                            m.get(&h_rat).map(|r| {
                                                                format!(
                                                                    "Added: {} · Last active: {}",
                                                                    if r.added_at.is_empty() { "—".to_string() } else { short_iso_time(&r.added_at) },
                                                                    if r.last_activity_at.is_empty() { "—".to_string() } else { short_iso_time(&r.last_activity_at) },
                                                                )
                                                            }).unwrap_or_default()
                                                        });
                                                        view! {
                                                            <div title=tip>
                                                                <div>{top}</div>
                                                                <div class="field-hint">{format!("↑ {}", fmt_bytes(up_b))}</div>
                                                            </div>
                                                        }
                                                    }}
                                                </td>
                                                <td>
                                                    {move || {
                                                        let is_paused = row_by_hash.with(|m| {
                                                            m.get(&h_act)
                                                                .is_some_and(|r| transfer_bucket(&r.state, &r.client_state) == TransferBucket::Paused)
                                                        });
                                                        let act_busy = RwSignal::new(false);
                                                        let h_i = h_act.clone();
                                                        let h_c = h_act.clone();
                                                        let h_g = h_act.clone();
                                                        let act = if is_paused { "resume" } else { "pause" };
                                                        let act_lbl = if is_paused { "Resume" } else { "Pause" };
                                                        view! {
                                                            <div class="flex" style="gap:4px;">
                                                                <button
                                                                    class="btn xs"
                                                                    type="button"
                                                                    on:click=move |ev| {
                                                                        ev.stop_propagation();
                                                                        focused_idx.set(Some(idx));
                                                                        open_inspector(h_i.clone());
                                                                    }
                                                                >"Inspect"</button>
                                                                <button
                                                                    class="btn xs"
                                                                    type="button"
                                                                    disabled=move || act_busy.get()
                                                                    on:click=move |ev| {
                                                                        ev.stop_propagation();
                                                                        act_busy.set(true);
                                                                        let h = h_c.clone();
                                                                        spawn_local(async move {
                                                                            let res = api_post(
                                                                                &format!("/api/v1/transfers/{}/control", url_encode(&h)),
                                                                                json!({ "action": act }),
                                                                            ).await;
                                                                            let _ = act_busy.try_set(false);
                                                                            match res {
                                                                                Ok(_) => {
                                                                                    app.toast("ok", format!("Transfer {act}d"));
                                                                                    fetch_transfers();
                                                                                }
                                                                                Err(e) => app.toast("danger", e.to_string()),
                                                                            }
                                                                        });
                                                                    }
                                                                >{act_lbl}</button>
                                                                <button
                                                                    class="btn xs"
                                                                    type="button"
                                                                    on:click=move |ev| {
                                                                        ev.stop_propagation();
                                                                        app.globe_hash_filter.set(Some(h_g.clone()));
                                                                        app.navigate(Route::Globe);
                                                                    }
                                                                >"Globe"</button>
                                                            </div>
                                                        }
                                                    }}
                                                </td>
                                            </tr>
                                        }
                                    }
                                />
                                {move || {
                                    let bot = vwin.get().bottom_pad_px;
                                    (bot > 0.0).then(|| view! {
                                        <tr aria-hidden="true" class="vpad-row">
                                            <td colspan="8" style=format!("height:{bot:.0}px;padding:0;border:none;")></td>
                                        </tr>
                                    })
                                }}
                            </tbody>
                        </table>
                    </div>
                }.into_any()
            }}

            // 5-Tab Transfer Inspector Drawer
            <Show when=move || inspected_hash.get().is_some()>
                {move || {
                    let hash = inspected_hash.get().unwrap();
                    view! {
                        <TransferInspectorDrawer
                            hash=hash
                            inspect_data=inspect_data
                            inspect_diag=inspect_diag
                            inspect_tab=inspect_tab
                            on_close=Callback::new(move |_| inspected_hash.set(None))
                            on_refresh=Callback::new(move |h: String| refresh_inspector(h))
                        />
                    }
                }}
            </Show>

            // Add Transfer Modal
            <Show when=move || app.transfer_add_open.get()>
                {move || {
                    let public_disc_off = bt_telemetry
                        .get()
                        .get("public_discovery_compiled")
                        .and_then(Value::as_bool)
                        == Some(false);
                    view! {
                        <div class="backdrop" on:click=move |_| app.transfer_add_open.set(false)>
                            <div class="modal-card narrow" role="dialog" aria-modal="true" on:click=move |ev| ev.stop_propagation()>
                                <div class="modal-head">
                                    <h3>{if public_disc_off { "Add .torrent File (Primary)" } else { "Add Torrent or Magnet" }}</h3>
                                    <button class="btn sm" type="button" on:click=move |_| app.transfer_add_open.set(false)>"Close"</button>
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
                                                        app.transfer_add_open.set(false);
                                                        let _ = magnet_in.try_set(String::new());
                                                        let _ = cat_in.try_set(String::new());
                                                        let _ = paused_in.try_set(false);
                                                        let _ = torrent_b64.try_set(None);
                                                        let _ = torrent_filename.try_set(String::new());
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
fn TransferInspectorDrawer(
    hash: String,
    inspect_data: RwSignal<Value>,
    inspect_diag: RwSignal<Value>,
    inspect_tab: RwSignal<String>,
    on_close: Callback<()>,
    on_refresh: Callback<String>,
) -> impl IntoView {
    let app = expect_context::<AppState>();
    let selected_files = RwSignal::new(BTreeSet::<usize>::new());
    let batch_prio = RwSignal::new("1".to_string());
    let file_policy_err = RwSignal::new(Option::<String>::None);
    let armed_ban_peer = RwSignal::new(Option::<String>::None);

    // Limits & Relocate form state (initialized once when detail loads)
    let form_inited = RwSignal::new(false);
    let ratio_in = RwSignal::new(String::new());
    let seed_mins_in = RwSignal::new(String::new());
    let inactive_mins_in = RwSignal::new(String::new());
    let dl_kib_in = RwSignal::new(String::new());
    let ul_kib_in = RwSignal::new(String::new());
    let auto_tmm_in = RwSignal::new(false);
    let seq_in = RwSignal::new(false);
    let fl_prio_in = RwSignal::new(false);
    let super_seed_in = RwSignal::new(false);
    let loc_in = RwSignal::new(String::new());

    Effect::new(move |_| {
        let d = inspect_data.get();
        if !d.is_null() && !form_inited.get_untracked() {
            form_inited.set(true);
            ratio_in.set(
                d.get("ratio_limit")
                    .and_then(Value::as_f64)
                    .map(|v| format!("{v:.2}"))
                    .unwrap_or_default(),
            );
            seed_mins_in.set(
                d.get("seeding_time_limit_mins")
                    .and_then(Value::as_i64)
                    .map(|v| v.to_string())
                    .unwrap_or_default(),
            );
            inactive_mins_in.set(
                d.get("inactive_seeding_time_limit_mins")
                    .and_then(Value::as_i64)
                    .map(|v| v.to_string())
                    .unwrap_or_default(),
            );
            let dl = i_field(&d, &["download_limit_bps"]).max(0);
            let ul = i_field(&d, &["upload_limit_bps"]).max(0);
            dl_kib_in.set((dl / 1024).to_string());
            ul_kib_in.set((ul / 1024).to_string());
            auto_tmm_in.set(b_field(&d, &["auto_tmm"]));
            seq_in.set(b_field(&d, &["sequential_download"]));
            fl_prio_in.set(b_field(&d, &["first_last_piece_prio"]));
            super_seed_in.set(b_field(&d, &["super_seeding"]));
            let sp = d
                .get("info")
                .map(|inf| s_field(inf, &["save_path"]))
                .unwrap_or("");
            loc_in.set(sp.to_string());
        }
    });

    let h_p = hash.clone();
    let h_r = hash.clone();
    let h_c = hash.clone();
    let h_rm = hash.clone();
    let h_b = hash.clone();
    let h_g = hash.clone();
    let h_body = hash.clone();

    view! {
        <div class="drawer-backdrop" on:click=move |_| on_close.run(())>
            <aside class="drawer-panel wide" role="dialog" aria-modal="true" aria-label="Transfer Inspector" on:click=move |ev| ev.stop_propagation()>
                <div class="drawer-head">
                    <div style="min-width:0;">
                        <h3 class="sensitive-text trunc">
                            {move || {
                                let n = inspect_data
                                    .get()
                                    .get("info")
                                    .map(|i| s_field(i, &["name"]).to_string())
                                    .unwrap_or_default();
                                if n.is_empty() { "Transfer Inspector".to_string() } else { n }
                            }}
                        </h3>
                        <div class="mono field-hint sensitive-text">{hash.clone()}</div>
                    </div>
                    <button class="btn sm" type="button" on:click=move |_| on_close.run(())>"Close"</button>
                </div>

                <div class="drawer-body">
                    <div class="flex wrap">
                        <button class="btn sm" type="button" on:click=move |_| {
                            let h = h_p.clone();
                            spawn_local(async move {
                                match api_post(&format!("/api/v1/transfers/{}/control", url_encode(&h)), json!({ "action": "pause" })).await {
                                    Ok(_) => { app.toast("ok", "Transfer paused"); app.trigger_refresh(); let _ = on_refresh.try_run(h); }
                                    Err(e) => app.toast("danger", format!("Pause failed: {e}")),
                                }
                            });
                        }>"Pause"</button>
                        <button class="btn sm primary" type="button" on:click=move |_| {
                            let h = h_r.clone();
                            spawn_local(async move {
                                match api_post(&format!("/api/v1/transfers/{}/control", url_encode(&h)), json!({ "action": "resume" })).await {
                                    Ok(_) => { app.toast("ok", "Transfer resumed"); app.trigger_refresh(); let _ = on_refresh.try_run(h); }
                                    Err(e) => app.toast("danger", format!("Resume failed: {e}")),
                                }
                            });
                        }>"Resume"</button>
                        <button class="btn sm" type="button" on:click=move |_| {
                            let h = h_c.clone();
                            spawn_local(async move {
                                match api_post(&format!("/api/v1/transfers/{}/control", url_encode(&h)), json!({ "action": "recheck" })).await {
                                    Ok(_) => { app.toast("ok", "Recheck started"); app.trigger_refresh(); let _ = on_refresh.try_run(h); }
                                    Err(e) => app.toast("danger", format!("Recheck failed: {e}")),
                                }
                            });
                        }>"Recheck"</button>
                        <button class="btn sm danger" type="button" on:click=move |_| {
                            let d = inspect_data.get_untracked();
                            let inf = d.get("info");
                            let name = inf.map(|i| s_field(i, &["name"]).to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| h_rm.clone());
                            let is_priv = inf.map(|i| b_field(i, &["is_private"])).unwrap_or(false);
                            let tracker = inf.map(|i| s_field(i, &["tracker_domain", "tracker_host"]).to_string()).unwrap_or_default();
                            app.transfer_remove_target.set(Some(TransferRemoveTarget {
                                hashes: vec![h_rm.clone()],
                                label: name,
                                is_private: is_priv,
                                tracker,
                            }));
                        }>"Remove"</button>
                        <button class="btn sm danger" type="button" on:click=move |_| {
                            app.danger_confirm.set(Some(crate::state::DangerConfirmReq {
                                title: "Blocklist & Remove Transfer".to_string(),
                                subtitle: h_b.clone(),
                                blast_summary: "Marks release blocklisted so it is never re-grabbed and removes transfer.".to_string(),
                                confirm_label: "Blocklist Transfer".to_string(),
                                ack_label: Some("I understand this will blocklist the release and remove the transfer.".to_string()),
                                endpoint: format!("/api/v1/transfers/{}/blocklist", url_encode(&h_b)),
                                method: "POST".to_string(),
                                payload: json!({ "reason": "manual_blocklist" }),
                                on_done_msg: "Transfer blocklisted".to_string(),
                            }));
                        }>"Blocklist"</button>
                        <button class="btn sm" type="button" on:click=move |_| {
                            app.globe_hash_filter.set(Some(h_g.clone()));
                            on_close.run(());
                            app.navigate(Route::Globe);
                        }>"Globe"</button>
                    </div>

                    <div class="segmented" role="tablist" aria-label="Transfer Inspector Sections">
                        {[
                            ("general", "General & Diagnosis"),
                            ("files", "Files & Priorities"),
                            ("peers", "Peers"),
                            ("trackers", "Trackers"),
                            ("limits", "Limits & Relocate"),
                        ]
                        .into_iter()
                        .map(|(id, lbl)| {
                            let id_s = id.to_string();
                            let id_cmp = id_s.clone();
                            view! {
                                <button
                                    class=move || if inspect_tab.get() == id_cmp { "seg-btn active" } else { "seg-btn" }
                                    type="button"
                                    role="tab"
                                    on:click=move |_| inspect_tab.set(id_s.clone())
                                >{lbl}</button>
                            }
                        })
                        .collect_view()}
                    </div>

                    {move || {
                        let d = inspect_data.get();
                        if d.is_null() {
                            return view! { <div class="field-hint">"Loading transfer details..."</div> }.into_any();
                        }
                        let inf = d.get("info").unwrap_or(&d);
                        let is_private = b_field(inf, &["is_private"]);
                        let tab = inspect_tab.get();
                        let h_tab = h_body.clone();

                        match tab.as_str() {
                            "files" => {
                                let files = arr_field(inf, &["files"]).to_vec();
                                let total_sz: u64 = files.iter().map(|f| i_field(f, &["size_bytes"]).max(0) as u64).sum();
                                let skipped_sz: u64 = files
                                    .iter()
                                    .filter(|f| {
                                        let p = f.get("priority");
                                        p.and_then(Value::as_u64) == Some(0)
                                            || p.and_then(Value::as_str) == Some("do_not_download")
                                    })
                                    .map(|f| i_field(f, &["size_bytes"]).max(0) as u64)
                                    .sum();
                                let active_pct = if total_sz > 0 {
                                    ((total_sz.saturating_sub(skipped_sz)) as f64 / total_sz as f64) * 100.0
                                } else {
                                    100.0
                                };
                                let partial_warn = is_private && (10.0..100.0).contains(&active_pct);
                                let h_batch = h_tab.clone();
                                let file_indices: Vec<usize> = files
                                    .iter()
                                    .enumerate()
                                    .map(|(i, f)| i_field(f, &["index"]).max(i as i64) as usize)
                                    .collect();
                                view! {
                                    <div class="stack">
                                        {partial_warn.then(|| view! {
                                            <div class="banner warn" role="alert">
                                                <span>{format!("Private tracker partial-pack notice: {active_pct:.1}% selected. Some private trackers (e.g. BTN) prohibit partial season-pack downloads between 10% and <100%.")}</span>
                                            </div>
                                        })}
                                        {move || file_policy_err.get().map(|err| view! {
                                            <div class="banner danger" role="alert">
                                                <span>{err}</span>
                                                <button class="btn xs" type="button" on:click=move |_| file_policy_err.set(None)>"Dismiss"</button>
                                            </div>
                                        })}
                                        <div class="row">
                                            <span class="field-label">{format!("{} file(s) · Total {}", files.len(), fmt_bytes(total_sz))}</span>
                                            <div class="flex wrap">
                                                <select class="input-sm" prop:value=move || batch_prio.get() on:change=move |ev| batch_prio.set(event_target_value(&ev))>
                                                    <option value="0">"0 · Skip"</option>
                                                    <option value="1">"1 · Normal"</option>
                                                    <option value="6">"6 · High"</option>
                                                    <option value="7">"7 · Maximal"</option>
                                                </select>
                                                <button
                                                    class="btn sm primary"
                                                    type="button"
                                                    disabled=move || selected_files.with(|s| s.is_empty())
                                                    on:click=move |_| {
                                                        let ids: Vec<usize> = selected_files.get_untracked().into_iter().collect();
                                                        let prio: u8 = batch_prio.get_untracked().parse().unwrap_or(1);
                                                        let h = h_batch.clone();
                                                        file_policy_err.set(None);
                                                        spawn_local(async move {
                                                            match api_post(
                                                                &format!("/api/v1/transfers/{}/file-priority", url_encode(&h)),
                                                                json!({ "file_ids": ids, "priority": prio }),
                                                            ).await {
                                                                Ok(_) => {
                                                                    app.toast("ok", "Updated file priorities");
                                                                    let _ = selected_files.try_set(BTreeSet::new());
                                                                    let _ = on_refresh.try_run(h);
                                                                }
                                                                Err(e) => {
                                                                    let _ = file_policy_err.try_set(Some(e.to_string()));
                                                                    app.toast("danger", e.to_string());
                                                                }
                                                            }
                                                        });
                                                    }
                                                >"Apply to Selected"</button>
                                            </div>
                                        </div>
                                        <div class="table-wrap" style="max-height:46vh;overflow-y:auto;">
                                            <table>
                                                <thead>
                                                    <tr>
                                                        <th style="width:32px;">
                                                            <input
                                                                type="checkbox"
                                                                aria-label="Select all files"
                                                                on:change=move |ev| {
                                                                    let chk = event_target_checked(&ev);
                                                                    let all_ids = file_indices.clone();
                                                                    selected_files.update(|s| {
                                                                        if chk {
                                                                            for id in all_ids { s.insert(id); }
                                                                        } else {
                                                                            s.clear();
                                                                        }
                                                                    });
                                                                }
                                                            />
                                                        </th>
                                                        <th>"File Path"</th>
                                                        <th>"Size"</th>
                                                        <th>"Progress"</th>
                                                        <th>"Priority"</th>
                                                    </tr>
                                                </thead>
                                                <tbody>
                                                    {files.into_iter().enumerate().map(|(i, f)| {
                                                        let fidx = f.get("index").and_then(Value::as_u64).map(|x| x as usize).unwrap_or(i);
                                                        let path = s_field(&f, &["path"]).to_string();
                                                        let sz = i_field(&f, &["size_bytes"]).max(0) as u64;
                                                        let raw_p = f_field(&f, &["progress"]);
                                                        let pct = (raw_p * if raw_p <= 1.0 { 100.0 } else { 1.0 }).clamp(0.0, 100.0);
                                                        let prio_num = match f.get("priority") {
                                                            Some(Value::Number(n)) => n.as_u64().unwrap_or(1),
                                                            Some(Value::String(s)) => match s.as_str() {
                                                                "do_not_download" | "skip" | "0" => 0,
                                                                "high" | "6" => 6,
                                                                "maximal" | "7" => 7,
                                                                _ => 1,
                                                            },
                                                            _ => 1,
                                                        };
                                                        let h_one = h_tab.clone();
                                                        view! {
                                                            <tr>
                                                                <td>
                                                                    <input
                                                                        type="checkbox"
                                                                        prop:checked=move || selected_files.with(|s| s.contains(&fidx))
                                                                        on:change=move |ev| {
                                                                            let chk = event_target_checked(&ev);
                                                                            selected_files.update(|s| {
                                                                                if chk { s.insert(fidx); } else { s.remove(&fidx); }
                                                                            });
                                                                        }
                                                                    />
                                                                </td>
                                                                <td class="sensitive-text" style="word-break:break-all;">{path}</td>
                                                                <td class="mono nowrap">{fmt_bytes(sz)}</td>
                                                                <td class="mono nowrap">{format!("{pct:.1}%")}</td>
                                                                <td>
                                                                    <select
                                                                        class="input-sm"
                                                                        prop:value=prio_num.to_string()
                                                                        on:change=move |ev| {
                                                                            let p: u8 = event_target_value(&ev).parse().unwrap_or(1);
                                                                            let h = h_one.clone();
                                                                            file_policy_err.set(None);
                                                                            spawn_local(async move {
                                                                                match api_post(
                                                                                    &format!("/api/v1/transfers/{}/file-priority", url_encode(&h)),
                                                                                    json!({ "file_ids": [fidx], "priority": p }),
                                                                                ).await {
                                                                                    Ok(_) => { app.toast("ok", "Priority updated"); let _ = on_refresh.try_run(h); }
                                                                                    Err(e) => {
                                                                                        let _ = file_policy_err.try_set(Some(e.to_string()));
                                                                                        app.toast("danger", e.to_string());
                                                                                    }
                                                                                }
                                                                            });
                                                                        }
                                                                    >
                                                                        <option value="0" selected=prio_num == 0>"0 · Skip"</option>
                                                                        <option value="1" selected=prio_num == 1>"1 · Normal"</option>
                                                                        <option value="6" selected=prio_num == 6>"6 · High"</option>
                                                                        <option value="7" selected=prio_num == 7>"7 · Maximal"</option>
                                                                    </select>
                                                                </td>
                                                            </tr>
                                                        }
                                                    }).collect_view()}
                                                </tbody>
                                            </table>
                                        </div>
                                    </div>
                                }.into_any()
                            }
                            "peers" => {
                                let peers = arr_field(&d, &["peers"]).to_vec();
                                if peers.is_empty() {
                                    return view! { <EmptyState title="No connected peers".to_string() /> }.into_any();
                                }
                                view! {
                                    <div class="stack">
                                        <div class="field-label">{format!("{} connected peer(s)", peers.len())}</div>
                                        <div class="table-wrap" style="max-height:48vh;overflow-y:auto;">
                                            <table>
                                                <thead>
                                                    <tr>
                                                        <th>"Peer"</th>
                                                        <th>"Client"</th>
                                                        <th>"Proto / Flags"</th>
                                                        <th>"↓ / ↑"</th>
                                                        <th>"RTT"</th>
                                                        <th>"Action"</th>
                                                    </tr>
                                                </thead>
                                                <tbody>
                                                    {peers.into_iter().map(|p| {
                                                        let ip = s_field(&p, &["ip"]).to_string();
                                                        let port = i_field(&p, &["port"]);
                                                        let addr = if port > 0 { format!("{ip}:{port}") } else { ip.clone() };
                                                        let client = s_field(&p, &["client"]).to_string();
                                                        let flags = s_field(&p, &["flags"]).to_string();
                                                        let conn = s_field(&p, &["connection"]).to_string();
                                                        let is_utp = conn.to_ascii_lowercase().contains("utp");
                                                        let is_mse = flags.contains('E') || flags.contains('e') || conn.to_ascii_lowercase().contains("mse") || conn.to_ascii_lowercase().contains("enc");
                                                        let dl = i_field(&p, &["download_rate_bps"]).max(0) as u64;
                                                        let ul = i_field(&p, &["upload_rate_bps"]).max(0) as u64;
                                                        let rtt = p.get("rtt_ms").and_then(Value::as_u64).map(|r| format!("{r} ms")).unwrap_or_else(|| "—".to_string());
                                                        let addr_cmp = addr.clone();
                                                        let addr_act = addr.clone();
                                                        let h_peer = h_tab.clone();
                                                        view! {
                                                            <tr>
                                                                <td class="mono sensitive-text nowrap">{addr}</td>
                                                                <td class="sensitive-text">{client}</td>
                                                                <td>
                                                                    <div class="flex wrap" style="gap:4px;">
                                                                        {is_utp.then(|| view! { <span class="badge accent">"uTP"</span> })}
                                                                        {is_mse.then(|| view! { <span class="badge violet">"MSE"</span> })}
                                                                        {(!flags.is_empty()).then(|| view! { <span class="badge mono">{flags}</span> })}
                                                                    </div>
                                                                </td>
                                                                <td class="mono nowrap">
                                                                    <div>{format!("↓ {}", fmt_speed(dl))}</div>
                                                                    <div class="field-hint">{format!("↑ {}", fmt_speed(ul))}</div>
                                                                </td>
                                                                <td class="mono nowrap">{rtt}</td>
                                                                <td>
                                                                    <button
                                                                        class="btn xs danger"
                                                                        type="button"
                                                                        on:click=move |_| {
                                                                            let target = addr_act.clone();
                                                                            if armed_ban_peer.get_untracked().as_deref() == Some(target.as_str()) {
                                                                                armed_ban_peer.set(None);
                                                                                let h = h_peer.clone();
                                                                                spawn_local(async move {
                                                                                    match api_post("/api/v1/transfers/ban-peers", json!({ "peers": [target] })).await {
                                                                                        Ok(_) => { app.toast("ok", "Peer banned"); let _ = on_refresh.try_run(h); }
                                                                                        Err(e) => app.toast("danger", format!("Ban failed: {e}")),
                                                                                    }
                                                                                });
                                                                            } else {
                                                                                armed_ban_peer.set(Some(target.clone()));
                                                                                let cb = Closure::once(move || {
                                                                                    if armed_ban_peer
                                                                                        .try_get_untracked()
                                                                                        .and_then(|o| o)
                                                                                        .as_deref()
                                                                                        == Some(target.as_str())
                                                                                    {
                                                                                        let _ = armed_ban_peer.try_set(None);
                                                                                    }
                                                                                });
                                                                                let _ = window().set_timeout_with_callback_and_timeout_and_arguments_0(cb.as_ref().unchecked_ref(), 4000);
                                                                                cb.forget();
                                                                            }
                                                                        }
                                                                    >
                                                                        {move || if armed_ban_peer.get().as_deref() == Some(addr_cmp.as_str()) { "Confirm Ban" } else { "Ban" }}
                                                                    </button>
                                                                </td>
                                                            </tr>
                                                        }
                                                    }).collect_view()}
                                                </tbody>
                                            </table>
                                        </div>
                                    </div>
                                }.into_any()
                            }
                            "trackers" => {
                                let trackers = arr_field(&d, &["trackers"]).to_vec();
                                let h_re = h_tab.clone();
                                view! {
                                    <div class="stack">
                                        <div class="row">
                                            <div class="flex wrap">
                                                <span class="field-label">{format!("{} tracker(s)", trackers.len())}</span>
                                                {is_private.then(|| view! {
                                                    <StatusBadge tone="violet" icon=IconKind::Shield label="BEP-27 Private Lock".to_string() />
                                                })}
                                            </div>
                                            <button class="btn sm primary" type="button" on:click=move |_| {
                                                let h = h_re.clone();
                                                spawn_local(async move {
                                                    let body = format!("hashes={}", url_encode(&h));
                                                    match api_post_urlencoded("/qbit/api/v2/torrents/reannounce", &body).await {
                                                        Ok(_) => { app.toast("ok", "Tracker reannounce triggered"); let _ = on_refresh.try_run(h); }
                                                        Err(e) => app.toast("danger", format!("Reannounce failed: {e}")),
                                                    }
                                                });
                                            }>"Reannounce"</button>
                                        </div>
                                        {is_private.then(|| view! {
                                            <div class="field-hint">"BEP-27 lock active: DHT, PEX, LPD, and unauthorized tracker injection are disabled for this private torrent."</div>
                                        })}
                                        <div class="table-wrap" style="max-height:46vh;overflow-y:auto;">
                                            <table>
                                                <thead>
                                                    <tr>
                                                        <th>"Tier"</th>
                                                        <th>"Tracker URL"</th>
                                                        <th>"Status"</th>
                                                        <th>"S / L / P"</th>
                                                        <th>"Message"</th>
                                                    </tr>
                                                </thead>
                                                <tbody>
                                                    {trackers.into_iter().map(|tr| {
                                                        let tier = tr.get("tier").and_then(Value::as_i64).map(|x| x.to_string()).unwrap_or_else(|| "—".to_string());
                                                        let url = s_field(&tr, &["url"]).to_string();
                                                        let status = s_field(&tr, &["status"]).to_string();
                                                        let msg = s_field(&tr, &["msg"]).to_string();
                                                        let s = tr.get("num_seeds").and_then(Value::as_i64).unwrap_or(0);
                                                        let l = tr.get("num_leeches").and_then(Value::as_i64).unwrap_or(0);
                                                        let p = tr.get("num_peers").and_then(Value::as_i64).unwrap_or(0);
                                                        let tone = match status.to_ascii_lowercase().as_str() {
                                                            st if st.contains("work") || st.contains("ok") => "ok",
                                                            st if st.contains("err") || st.contains("fail") => "danger",
                                                            _ => "info",
                                                        };
                                                        view! {
                                                            <tr>
                                                                <td class="mono">{tier}</td>
                                                                <td class="sensitive-text" style="word-break:break-all;">{url}</td>
                                                                <td><StatusBadge tone=tone label=status /></td>
                                                                <td class="mono nowrap">{format!("{s} / {l} / {p}")}</td>
                                                                <td class="sensitive-text field-hint">{msg}</td>
                                                            </tr>
                                                        }
                                                    }).collect_view()}
                                                </tbody>
                                            </table>
                                        </div>
                                    </div>
                                }.into_any()
                            }
                            "limits" => {
                                let h_tune = h_tab.clone();
                                let h_loc = h_tab.clone();
                                view! {
                                    <div class="stack">
                                        <div class="subbox stack">
                                            <div class="field-label">"Per-Torrent Rate & Share Limits"</div>
                                            <div class="two-col">
                                                <div class="field">
                                                    <label class="field-label">"Ratio Limit"</label>
                                                    <input type="number" step="0.1" placeholder="Default" prop:value=move || ratio_in.get() on:input=move |ev| ratio_in.set(event_target_value(&ev)) />
                                                </div>
                                                <div class="field">
                                                    <label class="field-label">"Seeding Time Limit (mins)"</label>
                                                    <input type="number" placeholder="Default" prop:value=move || seed_mins_in.get() on:input=move |ev| seed_mins_in.set(event_target_value(&ev)) />
                                                </div>
                                                <div class="field">
                                                    <label class="field-label">"Inactive Seed Limit (mins)"</label>
                                                    <input type="number" placeholder="Default" prop:value=move || inactive_mins_in.get() on:input=move |ev| inactive_mins_in.set(event_target_value(&ev)) />
                                                </div>
                                                <div class="field">
                                                    <label class="field-label">"Download Cap (KiB/s, 0 = Unlimited)"</label>
                                                    <input type="number" min="0" prop:value=move || dl_kib_in.get() on:input=move |ev| dl_kib_in.set(event_target_value(&ev)) />
                                                </div>
                                                <div class="field">
                                                    <label class="field-label">"Upload Cap (KiB/s, 0 = Unlimited)"</label>
                                                    <input type="number" min="0" prop:value=move || ul_kib_in.get() on:input=move |ev| ul_kib_in.set(event_target_value(&ev)) />
                                                </div>
                                            </div>
                                            <label class="check-row">
                                                <input type="checkbox" prop:checked=move || auto_tmm_in.get() on:change=move |ev| auto_tmm_in.set(event_target_checked(&ev)) />
                                                <span>"Auto Torrent Management (auto_tmm)"</span>
                                            </label>
                                            <div class="subbox stack" style="gap:6px;">
                                                <div class="row">
                                                    <span class="field-label">"Swarm Piece Policies"</span>
                                                    {is_private.then(|| view! { <span class="badge warn">"Disabled on Private Trackers"</span> })}
                                                </div>
                                                {is_private.then(|| view! {
                                                    <div class="field-hint">"Sequential download, first/last piece priority, and super-seeding are disabled on private torrents to protect rarest-first swarm health and tracker rules."</div>
                                                })}
                                                <label class="check-row">
                                                    <input type="checkbox" disabled=is_private prop:checked=move || seq_in.get() on:change=move |ev| seq_in.set(event_target_checked(&ev)) />
                                                    <span>"Sequential download"</span>
                                                </label>
                                                <label class="check-row">
                                                    <input type="checkbox" disabled=is_private prop:checked=move || fl_prio_in.get() on:change=move |ev| fl_prio_in.set(event_target_checked(&ev)) />
                                                    <span>"First & last piece priority"</span>
                                                </label>
                                                <label class="check-row">
                                                    <input type="checkbox" disabled=is_private prop:checked=move || super_seed_in.get() on:change=move |ev| super_seed_in.set(event_target_checked(&ev)) />
                                                    <span>"Super-seeding"</span>
                                                </label>
                                            </div>
                                            <button class="btn sm primary" type="button" on:click=move |_| {
                                                let mut patch = serde_json::Map::new();
                                                if let Ok(r) = ratio_in.get_untracked().trim().parse::<f64>() {
                                                    patch.insert("ratio_limit".into(), json!(r));
                                                }
                                                if let Ok(m) = seed_mins_in.get_untracked().trim().parse::<i64>() {
                                                    patch.insert("seeding_time_limit_mins".into(), json!(m));
                                                }
                                                if let Ok(im) = inactive_mins_in.get_untracked().trim().parse::<i64>() {
                                                    patch.insert("inactive_seeding_time_limit_mins".into(), json!(im));
                                                }
                                                if let Ok(dl) = dl_kib_in.get_untracked().trim().parse::<i64>() {
                                                    patch.insert("download_limit_bps".into(), json!(dl.max(0) * 1024));
                                                }
                                                if let Ok(ul) = ul_kib_in.get_untracked().trim().parse::<i64>() {
                                                    patch.insert("upload_limit_bps".into(), json!(ul.max(0) * 1024));
                                                }
                                                patch.insert("auto_tmm".into(), json!(auto_tmm_in.get_untracked()));
                                                if !is_private {
                                                    patch.insert("sequential_download".into(), json!(seq_in.get_untracked()));
                                                    patch.insert("first_last_piece_prio".into(), json!(fl_prio_in.get_untracked()));
                                                    patch.insert("super_seeding".into(), json!(super_seed_in.get_untracked()));
                                                }
                                                let h = h_tune.clone();
                                                spawn_local(async move {
                                                    match api_patch(&format!("/api/v1/transfers/{}/tune", url_encode(&h)), Value::Object(patch)).await {
                                                        Ok(_) => { app.toast("ok", "Transfer tuning updated"); let _ = on_refresh.try_run(h); }
                                                        Err(e) => app.toast("danger", format!("Tune failed: {e}")),
                                                    }
                                                });
                                            }>"Save Tuning"</button>
                                        </div>

                                        <div class="subbox stack">
                                            <div class="field-label">"Relocate Save Path (Hardlink-Safe)"</div>
                                            <div class="flex">
                                                <input type="text" class="sensitive-text" style="flex:1;" prop:value=move || loc_in.get() on:input=move |ev| loc_in.set(event_target_value(&ev)) />
                                                <button class="btn sm primary" type="button" on:click=move |_| {
                                                    let path = loc_in.get_untracked().trim().to_string();
                                                    if path.is_empty() {
                                                        app.toast("warn", "Enter a target directory path");
                                                        return;
                                                    }
                                                    let h = h_loc.clone();
                                                    spawn_local(async move {
                                                        match api_post(&format!("/api/v1/transfers/{}/location", url_encode(&h)), json!({ "location": path })).await {
                                                            Ok(_) => { app.toast("ok", "Transfer relocated"); let _ = on_refresh.try_run(h); app.trigger_refresh(); }
                                                            Err(e) => app.toast("danger", format!("Relocate failed: {e}")),
                                                        }
                                                    });
                                                }>"Relocate"</button>
                                            </div>
                                        </div>
                                    </div>
                                }.into_any()
                            }
                            _ => {
                                // Tab 1: General & Diagnosis
                                let diag = inspect_diag.get();
                                let cause = s_field(&diag, &["cause", "stall_cause"]).to_string();
                                let dsum = s_field(&diag, &["summary"]).to_string();
                                let dact = s_field(&diag, &["suggested_action", "recommended_action"]).to_string();
                                let diag_tone = match cause.as_str() {
                                    "healthy" => "ok",
                                    "paused" | "queued" | "" => "info",
                                    "disk_full_auto_paused" | "vpn_kill_switch_blocked" | "tracker_rejected" => "danger",
                                    _ => "warn",
                                };
                                let st = s_field(inf, &["state"]).to_string();
                                let cs = s_field(inf, &["client_state"]).to_string();
                                let (st_tone, st_icon, st_lbl) = transfer_status_visual(&st, &cs);
                                let save_path = s_field(inf, &["save_path"]).to_string();
                                let content_path = s_field(&d, &["content_path"]).to_string();
                                let tracker_dom = s_field(inf, &["tracker_domain", "tracker_host"]).to_string();
                                let tracker_st = s_field(inf, &["tracker_status"]).to_string();
                                let backend = s_field(inf, &["backend"]).to_string();
                                let v2_hash = s_field(&d, &["info_hash_v2"]).to_string();
                                let total = i_field(inf, &["total_bytes"]).max(0) as u64;
                                let dl_b = i_field(inf, &["downloaded_bytes"]).max(0) as u64;
                                let ul_b = i_field(inf, &["uploaded_bytes"]).max(0) as u64;
                                let ratio = f_field(inf, &["ratio"]);
                                let seed_s = i_field(inf, &["seed_time_secs", "seeding_time_secs"]);
                                let files_cnt = arr_field(inf, &["files"]).len();
                                let peers_cnt = arr_field(&d, &["peers"]).len();
                                view! {
                                    <div class="stack">
                                        {(!cause.is_empty()).then(|| view! {
                                            <div class=format!("banner {diag_tone}") role="status">
                                                <div class="stack" style="gap:4px;">
                                                    <div class="flex wrap">
                                                        <StatusBadge tone=diag_tone label=format!("Diagnosis: {}", cause.replace('_', " ")) />
                                                        <span class="sensitive-text" style="font-weight:600;">{dsum}</span>
                                                    </div>
                                                    {(!dact.is_empty()).then(|| view! { <div class="field-hint sensitive-text">{dact}</div> })}
                                                </div>
                                            </div>
                                        })}
                                        <div class="kv-grid">
                                            <div class="kv-item">
                                                <div class="kv-key">"State"</div>
                                                <StatusBadge tone=st_tone icon=st_icon label=st_lbl />
                                            </div>
                                            <div class="kv-item">
                                                <div class="kv-key">"Backend / Privacy"</div>
                                                <div class="kv-val">{format!("{backend} · {}", if is_private { "Private (BEP-27)" } else { "Public" })}</div>
                                            </div>
                                            <div class="kv-item">
                                                <div class="kv-key">"Size / Down / Up"</div>
                                                <div class="kv-val mono">{format!("{} · ↓{} · ↑{}", fmt_bytes(total), fmt_bytes(dl_b), fmt_bytes(ul_b))}</div>
                                            </div>
                                            <div class="kv-item">
                                                <div class="kv-key">"Ratio / Seed Time"</div>
                                                <div class="kv-val mono">{format!("{ratio:.2} · {}", fmt_duration(seed_s))}</div>
                                            </div>
                                            <div class="kv-item">
                                                <div class="kv-key">"Tracker"</div>
                                                <div class="kv-val sensitive-text">{if tracker_dom.is_empty() { "—".to_string() } else { tracker_dom }}</div>
                                            </div>
                                            <div class="kv-item">
                                                <div class="kv-key">"Files / Peers"</div>
                                                <div class="kv-val mono">{format!("{files_cnt} files · {peers_cnt} peers")}</div>
                                            </div>
                                        </div>
                                        <div class="subbox stack" style="gap:6px;">
                                            <div>
                                                <span class="kv-key">"Save Path: "</span>
                                                <span class="mono sensitive-text" style="word-break:break-all;">{save_path}</span>
                                            </div>
                                            {(!content_path.is_empty()).then(|| view! {
                                                <div>
                                                    <span class="kv-key">"Content Path: "</span>
                                                    <span class="mono sensitive-text" style="word-break:break-all;">{content_path}</span>
                                                </div>
                                            })}
                                            {(!v2_hash.is_empty()).then(|| view! {
                                                <div>
                                                    <span class="kv-key">"InfoHash v2: "</span>
                                                    <span class="mono sensitive-text" style="word-break:break-all;">{v2_hash}</span>
                                                </div>
                                            })}
                                            {(!tracker_st.is_empty()).then(|| view! {
                                                <div>
                                                    <span class="kv-key">"Tracker Status: "</span>
                                                    <span class="sensitive-text">{tracker_st}</span>
                                                </div>
                                            })}
                                        </div>
                                    </div>
                                }.into_any()
                            }
                        }
                    }}
                </div>
            </aside>
        </div>
    }
}

fn is_youtube_wanted(v: &Value) -> bool {
    if b_field(v, &["is_youtube"]) {
        return true;
    }
    let kind = s_field(v, &["kind", "media_kind"]);
    if kind.eq_ignore_ascii_case("channel_feed") || kind.eq_ignore_ascii_case("youtube") {
        return true;
    }
    if s_field(v, &["network"]).eq_ignore_ascii_case("youtube") {
        return true;
    }
    if let Some(meta) = v.get("metadata_json") {
        if b_field(meta, &["is_youtube"])
            || s_field(meta, &["network"]).eq_ignore_ascii_case("youtube")
        {
            return true;
        }
    }
    let rp = s_field(v, &["root_path", "path"]).to_ascii_lowercase();
    rp.contains("/youtube/")
        || rp.contains("\\youtube\\")
        || rp.ends_with("/youtube")
        || rp.ends_with("\\youtube")
}

fn wanted_yt_query(r: &Value) -> String {
    let series = s_field(r, &["series_title"]);
    let title = s_field(r, &["title"]);
    let s = i_field(r, &["season"]);
    let e = i_field(r, &["episode"]);
    if !series.is_empty() && !title.is_empty() && !series.eq_ignore_ascii_case(title) {
        format!("{series} {title}")
    } else if !series.is_empty() && (s > 0 || e > 0) {
        format!("{series} S{s:02}E{e:02}")
    } else if !series.is_empty() {
        series.to_string()
    } else {
        title.to_string()
    }
}

fn parse_ep_code_str(r: &Value) -> String {
    let direct = s_field(r, &["episode_code"]).trim();
    if !direct.is_empty() {
        return direct.to_string();
    }
    let s = i_field(r, &["season"]);
    let e = i_field(r, &["episode"]);
    if s > 0 || e > 0 {
        return format!("S{s:02}E{e:02}");
    }
    let path = s_field(r, &["file_name", "path"]);
    let fname = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let b = fname.as_bytes();
    for i in 0..b.len() {
        if matches!(b[i], b'S' | b's') && i + 4 <= b.len() {
            let mut j = i + 1;
            let mut sn = 0i32;
            let mut sd = 0;
            while j < b.len() && b[j].is_ascii_digit() && sd < 3 {
                sn = sn * 10 + i32::from(b[j] - b'0');
                sd += 1;
                j += 1;
            }
            if sd > 0 && j < b.len() && matches!(b[j], b'E' | b'e') {
                j += 1;
                let mut en = 0i32;
                let mut ed = 0;
                while j < b.len() && b[j].is_ascii_digit() && ed < 4 {
                    en = en * 10 + i32::from(b[j] - b'0');
                    ed += 1;
                    j += 1;
                }
                if ed > 0 {
                    return format!("S{sn:02}E{en:02}");
                }
            }
        }
    }
    String::new()
}

fn format_missing_slot_label(ms: &Value) -> String {
    let ml = s_field(ms, &["lang"]);
    let prefix = if b_field(ms, &["is_upgrade"]) {
        "Upgrade"
    } else {
        "Missing"
    };
    let forced = b_field(ms, &["forced"]);
    let hi_s = s_field(ms, &["hi"]);
    let hi = b_field(ms, &["hearing_impaired"]) || hi_s.eq_ignore_ascii_case("only");
    let mut out = format!("{prefix}:{ml}");
    if forced {
        out.push_str(" (Forced)");
    }
    if hi {
        out.push_str(" (HI)");
    } else if hi_s.eq_ignore_ascii_case("prefer") {
        out.push_str(" (HI pref)");
    }
    out
}

fn dedupe_slot_labels(slots: &[Value]) -> Vec<String> {
    let mut out: Vec<(bool, String)> = Vec::new();
    let mut seen: HashMap<(String, bool, String), usize> = HashMap::new();
    for ms in slots {
        let lang = s_field(ms, &["lang"]).trim().to_ascii_lowercase();
        let forced = b_field(ms, &["forced"]);
        let hi_key = if b_field(ms, &["hearing_impaired"]) {
            "only".to_string()
        } else {
            s_field(ms, &["hi"]).trim().to_ascii_lowercase()
        };
        let is_up = b_field(ms, &["is_upgrade"]);
        let lbl = format_missing_slot_label(ms);
        let key = (lang, forced, hi_key);
        if let Some(&idx) = seen.get(&key) {
            if out[idx].0 && !is_up {
                out[idx] = (is_up, lbl);
            }
        } else {
            seen.insert(key, out.len());
            out.push((is_up, lbl));
        }
    }
    out.into_iter().map(|(_, s)| s).collect()
}

#[component]
fn WantedWorkspace() -> impl IntoView {
    let app = expect_context::<AppState>();
    let sub = RwSignal::new("missing".to_string()); // missing | cutoff | unreleased | subtitles | queue
    let missing_kind = RwSignal::new("all".to_string()); // all | tv | movie | youtube
    let rows = RwSignal::new(Vec::<Value>::new());
    let scan_busy = RwSignal::new(false);
    let scan_report = RwSignal::new(Option::<(bool, Value)>::None);

    // Bug #15 YouTube picker modal signals
    let yt_target = RwSignal::new(Option::<(String, Option<String>, String)>::None);
    let yt_query = RwSignal::new(String::new());
    let yt_loading = RwSignal::new(false);
    let yt_grabbing_url = RwSignal::new(Option::<String>::None);
    let yt_results = RwSignal::new(Vec::<Value>::new());
    let yt_err = RwSignal::new(Option::<String>::None);

    let last_esc = RwSignal::new(app.escape_tick.get_untracked());
    Effect::new(move |_| {
        let cur = app.escape_tick.get();
        if cur != last_esc.get_untracked() {
            last_esc.set(cur);
            yt_target.set(None);
        }
    });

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
                let _ = rows.try_set(list);
            }
        });
    });

    let run_sub_scan = move |dry_run: bool| {
        scan_busy.set(true);
        spawn_local(async move {
            let res = api_post("/api/v1/subtitles/scan", json!({ "dry_run": dry_run })).await;
            let _ = scan_busy.try_set(false);
            match res {
                Ok(v) => {
                    let sc = i_field(&v, &["scanned_files"]);
                    let ms = i_field(&v, &["missing_count"]);
                    let qd = i_field(&v, &["queued_count"]);
                    let _ = scan_report.try_set(Some((dry_run, v)));
                    let msg = if dry_run {
                        format!("Dry-run: {sc} scanned · {ms} missing")
                    } else {
                        format!("Queued {qd} subtitle fetch job(s) ({ms} missing)")
                    };
                    app.toast("ok", msg);
                    app.trigger_refresh();
                }
                Err(e) => app.toast("danger", e.to_string()),
            }
        });
    };

    let run_yt_search = move |cid: String, nid: Option<String>, q: String| {
        let trimmed = q.trim().to_string();
        if trimmed.is_empty() {
            yt_err.set(Some("Enter a YouTube search query".to_string()));
            return;
        }
        yt_loading.set(true);
        yt_err.set(None);
        yt_results.set(Vec::new());
        spawn_local(async move {
            let res = api_post(
                "/api/v1/youtube/search-wanted",
                json!({
                    "query": trimmed,
                    "catalog_item_id": cid,
                    "node_id": nid,
                    "limit": 8,
                }),
            )
            .await;
            let _ = yt_loading.try_set(false);
            match res {
                Ok(v) => {
                    let list = arr_field(&v, &["candidates", "items", "results"]).to_vec();
                    let _ = yt_results.try_set(list);
                }
                Err(e) => {
                    let _ = yt_err.try_set(Some(e.to_string()));
                    app.toast("danger", format!("YouTube search failed: {e}"));
                }
            }
        });
    };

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
                    <div class="toolbar-group">
                        <button
                            class="btn sm primary"
                            type="button"
                            disabled=move || scan_busy.get() || !app.is_module_running("media-subtitles")
                            on:click=move |_| run_sub_scan(false)
                        >{move || if scan_busy.get() { "Scanning..." } else { "Scan & Download Missing" }}</button>
                        <button
                            class="btn sm"
                            type="button"
                            disabled=move || scan_busy.get() || !app.is_module_running("media-subtitles")
                            on:click=move |_| run_sub_scan(true)
                        >"Dry-Run Scan"</button>
                    </div>
                </Show>
            </div>

            {move || scan_report.get().map(|(dry, v)| {
                let sc = i_field(&v, &["scanned_files"]);
                let ms = i_field(&v, &["missing_count"]);
                let qd = i_field(&v, &["queued_count"]);
                let dur = i_field(&v, &["duration_ms"]);
                let mode_tag = if dry { " (dry-run)" } else { "" };
                view! {
                    <div class="banner info" role="status">
                        <span>{format!("Scanned {sc} files · {ms} missing · {qd} queued ({dur} ms){mode_tag}")}</span>
                        <button class="btn xs" type="button" on:click=move |_| scan_report.set(None)>"Dismiss"</button>
                    </div>
                }
            })}

            {move || {
                let cur_sub = sub.get();
                if cur_sub == "subtitles" {
                    return render_subtitles_wanted_panel(app);
                }
                let all_list = rows.get();
                let is_missing = cur_sub == "missing";
                let kind_f = missing_kind.get();
                let mut c_tv = 0usize;
                let mut c_mov = 0usize;
                let mut c_yt = 0usize;
                if is_missing {
                    for r in &all_list {
                        let rk = s_field(r, &["kind"]);
                        if rk.eq_ignore_ascii_case("tv") {
                            c_tv += 1;
                        } else if rk.eq_ignore_ascii_case("movie") {
                            c_mov += 1;
                        }
                        if is_youtube_wanted(r) {
                            c_yt += 1;
                        }
                    }
                }
                let list: Vec<Value> = if is_missing && kind_f != "all" {
                    all_list
                        .iter()
                        .filter(|r| match kind_f.as_str() {
                            "tv" => s_field(r, &["kind"]).eq_ignore_ascii_case("tv"),
                            "movie" => s_field(r, &["kind"]).eq_ignore_ascii_case("movie"),
                            "youtube" => is_youtube_wanted(r),
                            _ => true,
                        })
                        .cloned()
                        .collect()
                } else {
                    all_list.clone()
                };
                let chip_bar = is_missing.then(|| {
                    let chips = [
                        ("all", "All", all_list.len()),
                        ("tv", "TV", c_tv),
                        ("movie", "Movies", c_mov),
                        ("youtube", "YouTube", c_yt),
                    ];
                    view! {
                        <div class="chip-bar">
                            {chips.into_iter().map(|(id, lbl, cnt)| {
                                view! {
                                    <button
                                        class=move || if missing_kind.get() == id { "chip active" } else { "chip" }
                                        type="button"
                                        on:click=move |_| missing_kind.set(id.to_string())
                                    >
                                        <span>{lbl}</span>
                                        <span class="mono">{cnt.to_string()}</span>
                                    </button>
                                }
                            }).collect_view()}
                        </div>
                    }
                });
                let table_view = if list.is_empty() {
                    view! { <EmptyState title="Queue is clear".to_string() /> }.into_any()
                } else {
                    view! {
                        <div class="table-wrap">
                            <table>
                                <thead><tr><th>"Title"</th><th>"Detail"</th><th>"Action"</th></tr></thead>
                                <tbody>
                                    {list.into_iter().map(|r| {
                                        let id = s_field(&r, &["catalog_item_id", "catalog_id", "item_id", "id"]).to_string();
                                        let node_id = s_field(&r, &["node_id"]).to_string();
                                        let title = s_field(&r, &["series_title", "title"]).to_string();
                                        let is_yt = is_youtube_wanted(&r);
                                        let yt_q = wanted_yt_query(&r);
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
                                        let id_yt = id.clone();
                                        let t_s = title.clone();
                                        let t_yt = title.clone();
                                        let nid = if node_id.is_empty() { None } else { Some(node_id) };
                                        let nid_yt = nid.clone();
                                        view! {
                                            <tr>
                                                <td>
                                                    <div class="flex wrap" style="gap:6px;">
                                                        <SensitiveText text=title />
                                                        {is_yt.then(|| view! { <span class="badge accent">"YouTube"</span> })}
                                                    </div>
                                                </td>
                                                <td class="field-hint">{detail}</td>
                                                <td>
                                                    <div class="flex wrap" style="gap:4px;">
                                                        {(!id_s.is_empty()).then(|| view! {
                                                            <button
                                                                class=if is_yt { "btn xs" } else { "btn xs primary" }
                                                                type="button"
                                                                on:click=move |_| {
                                                                    app.isearch_target.set(Some(ISearchTarget {
                                                                        item_id: id_s.clone(),
                                                                        title: t_s.clone(),
                                                                        query: t_s.clone(),
                                                                        node_id: nid.clone(),
                                                                    }));
                                                                }
                                                            >"Search"</button>
                                                        })}
                                                        {(is_missing && !id_yt.is_empty()).then(|| {
                                                            let q_btn = yt_q.clone();
                                                            view! {
                                                                <button
                                                                    class=if is_yt { "btn xs primary" } else { "btn xs" }
                                                                    type="button"
                                                                    on:click=move |_| {
                                                                        yt_query.set(q_btn.clone());
                                                                        yt_target.set(Some((id_yt.clone(), nid_yt.clone(), t_yt.clone())));
                                                                        run_yt_search(id_yt.clone(), nid_yt.clone(), q_btn.clone());
                                                                    }
                                                                >"Search YouTube"</button>
                                                            }
                                                        })}
                                                    </div>
                                                </td>
                                            </tr>
                                        }
                                    }).collect_view()}
                                </tbody>
                            </table>
                        </div>
                    }.into_any()
                };
                view! {
                    <div class="stack">
                        {chip_bar}
                        {table_view}
                    </div>
                }.into_any()
            }}

            // YouTube Candidate Picker Modal (Bug #15)
            {move || yt_target.get().map(|(cid, nid, disp_title)| {
                    let cid_go = cid.clone();
                    let nid_go = nid.clone();
                    let cid_ent = cid.clone();
                    let nid_ent = nid.clone();
                    let cid_sv = StoredValue::new(cid);
                    let nid_sv = StoredValue::new(nid);
                    view! {
                        <div class="backdrop" on:click=move |_| yt_target.set(None)>
                            <div class="modal-card" role="dialog" aria-modal="true" aria-label="YouTube Search Picker" on:click=move |ev| ev.stop_propagation()>
                                <div class="modal-head">
                                    <div>
                                        <h3 class="sensitive-text">{format!("YouTube Search — {disp_title}")}</h3>
                                        <div class="card-sub">"Search YouTube & grab matching video directly into library"</div>
                                    </div>
                                    <button class="btn sm" type="button" on:click=move |_| yt_target.set(None)>"Close"</button>
                                </div>
                                <div class="modal-body">
                                    <div class="flex" style="gap:8px;">
                                        <input
                                            type="search"
                                            style="flex:1;"
                                            placeholder="Search YouTube..."
                                            prop:value=move || yt_query.get()
                                            on:input=move |ev| yt_query.set(event_target_value(&ev))
                                            on:keydown=move |ev: web_sys::KeyboardEvent| {
                                                if ev.key() == "Enter" {
                                                    ev.prevent_default();
                                                    run_yt_search(cid_ent.clone(), nid_ent.clone(), yt_query.get_untracked());
                                                }
                                            }
                                        />
                                        <button
                                            class="btn sm primary"
                                            type="button"
                                            disabled=move || yt_loading.get()
                                            on:click=move |_| run_yt_search(cid_go.clone(), nid_go.clone(), yt_query.get_untracked())
                                        >{move || if yt_loading.get() { "Searching..." } else { "Search" }}</button>
                                    </div>

                                    {move || yt_err.get().map(|err| view! {
                                        <div class="banner danger" role="alert"><span>{err}</span></div>
                                    })}

                                    <Show when=move || yt_loading.get()>
                                        <div class="skeleton" style="height:120px;"></div>
                                    </Show>

                                    <Show when=move || !yt_loading.get()>
                                        {move || {
                                            let cands = yt_results.get();
                                            if cands.is_empty() {
                                                return view! { <EmptyState title="No YouTube candidates found".to_string() /> }.into_any();
                                            }
                                            view! {
                                                <div class="stack">
                                                    {cands.into_iter().map(|c| {
                                                        let vid = s_field(&c, &["video_id", "id"]).to_string();
                                                        let wurl = {
                                                            let u = s_field(&c, &["webpage_url", "url"]).to_string();
                                                            if u.is_empty() && !vid.is_empty() {
                                                                format!("https://www.youtube.com/watch?v={vid}")
                                                            } else {
                                                                u
                                                            }
                                                        };
                                                        let vtitle = s_field(&c, &["title"]).to_string();
                                                        let chan = s_field(&c, &["channel", "uploader"]).to_string();
                                                        let dur_s = i_field(&c, &["duration_secs", "duration"]);
                                                        let up_date = s_field(&c, &["upload_date", "published"]).to_string();
                                                        let thumb = s_field(&c, &["thumbnail_url", "thumbnail"]).to_string();
                                                        let safe_thumb = thumb.starts_with("https://") || thumb.starts_with("http://") || thumb.starts_with('/');
                                                        let url_ok = wurl.starts_with("https://") || wurl.starts_with("http://");
                                                        let mut meta_parts = Vec::new();
                                                        if !chan.is_empty() { meta_parts.push(chan); }
                                                        if dur_s > 0 { meta_parts.push(fmt_duration(dur_s)); }
                                                        if !up_date.is_empty() { meta_parts.push(up_date); }
                                                        let u_dl = wurl.clone();
                                                        let cid_dl = cid_sv.get_value();
                                                        let nid_dl = nid_sv.get_value();
                                                        view! {
                                                            <div class="subbox row" style="gap:12px;align-items:center;">
                                                                {safe_thumb.then(|| view! {
                                                                    <img src=thumb alt="" style="width:112px;height:63px;object-fit:cover;border-radius:var(--radius-sm);flex-shrink:0;" />
                                                                })}
                                                                <div style="flex:1;min-width:0;">
                                                                    <div style="font-weight:600;" class="sensitive-text">{vtitle}</div>
                                                                    <div class="field-hint">{meta_parts.join(" · ")}</div>
                                                                </div>
                                                                <button
                                                                    class="btn sm primary"
                                                                    type="button"
                                                                    disabled=move || yt_grabbing_url.get().is_some() || !url_ok
                                                                    on:click=move |_| {
                                                                        let url_s = u_dl.clone();
                                                                        let cid_s = cid_dl.clone();
                                                                        let nid_s = nid_dl.clone();
                                                                        yt_grabbing_url.set(Some(url_s.clone()));
                                                                        yt_err.set(None);
                                                                        spawn_local(async move {
                                                                            let res = api_post(
                                                                                "/api/v1/youtube/grab-wanted",
                                                                                json!({
                                                                                    "catalog_item_id": cid_s,
                                                                                    "node_id": nid_s,
                                                                                    "video_url": url_s,
                                                                                }),
                                                                            ).await;
                                                                            let _ = yt_grabbing_url.try_set(None);
                                                                            match res {
                                                                                Ok(_) => {
                                                                                    let _ = yt_target.try_set(None);
                                                                                    app.toast("ok", "YouTube video downloaded to library");
                                                                                    app.trigger_refresh();
                                                                                }
                                                                                Err(e) => {
                                                                                    let _ = yt_err.try_set(Some(e.to_string()));
                                                                                    app.toast("danger", format!("Download failed: {e}"));
                                                                                }
                                                                            }
                                                                        });
                                                                    }
                                                                >{move || if yt_grabbing_url.get().as_deref() == Some(wurl.as_str()) { "Downloading..." } else { "Download" }}</button>
                                                            </div>
                                                        }
                                                    }).collect_view()}
                                                </div>
                                            }.into_any()
                                        }}
                                    </Show>
                                </div>
                            </div>
                        </div>
                    }
            })}
        </div>
    }
}

fn render_subtitles_wanted_panel(app: AppState) -> AnyView {
    let mode = RwSignal::new("wanted".to_string());
    let rows = RwSignal::new(Vec::<Value>::new());
    let providers = RwSignal::new(Vec::<Value>::new());
    let sub_filter = RwSignal::new(String::new());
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
                    let _ = rows.try_set(list);
                }
                Err(e) => app.toast("danger", format!("Failed to load subtitles {m}: {e}")),
            }
            if let Ok(pv) = api_get("/api/v1/subtitles/providers").await {
                let _ = providers.try_set(arr_field(&pv, &["providers", "items"]).to_vec());
            }
        });
    });

    let provider_strip = k::dyn_v(Box::new(move || {
        if !app.is_module_running("media-subtitles") {
            return ().into_any();
        }
        let plist = providers.get();
        let active: Vec<String> = plist
            .iter()
            .filter(|p| {
                b_field(p, &["enabled"])
                    && p.get("configured").and_then(Value::as_bool).unwrap_or(true)
            })
            .map(|p| {
                let nm = s_field(p, &["name", "provider"]);
                if nm.is_empty() {
                    "provider".to_string()
                } else {
                    nm.to_string()
                }
            })
            .collect();
        let cfg_btn = k::btn(
            "btn xs",
            "Configure Providers",
            Box::new(move || app.navigate(Route::Settings(SettingsTab::Profiles))),
        );
        if active.is_empty() && !plist.is_empty() {
            k::div(
                "banner warn",
                vec![
                    k::span(
                        "",
                        "No active subtitle providers — automatic sweeps paused".to_string(),
                    ),
                    cfg_btn,
                ],
            )
        } else {
            let lbl = if active.is_empty() {
                "Checking providers...".to_string()
            } else {
                format!("Providers ({}): {}", active.len(), active.join(", "))
            };
            k::div(
                "subbox row",
                vec![
                    k::div(
                        "flex wrap",
                        vec![
                            view! { <StatusBadge tone=if active.is_empty() { "info" } else { "ok" } label=lbl /> }.into_any(),
                            k::span("field-hint", "Auto-sweep: Every 6h + on import".to_string()),
                        ],
                    ),
                    cfg_btn,
                ],
            )
        }
    }));

    let chips = k::dyn_v(Box::new(move || {
        let cur = mode.get();
        let mut btns: Vec<AnyView> = [
            ("wanted", "Wanted"),
            ("history", "History"),
            ("blacklist", "Blacklist"),
        ]
        .into_iter()
        .map(|(m, lbl)| {
            k::btn(
                if cur == m { "chip active" } else { "chip" },
                lbl,
                Box::new(move || mode.set(m.to_string())),
            )
        })
        .collect();
        if cur == "wanted" {
            btns.push(
                view! {
                    <input
                        type="search"
                        class="input-sm"
                        style="width:220px;margin-left:auto;"
                        placeholder="Filter title, SxxEyy, file, lang..."
                        prop:value=move || sub_filter.get()
                        on:input=move |ev| sub_filter.set(event_target_value(&ev))
                    />
                }
                .into_any(),
            );
        }
        k::div("chip-bar", btns)
    }));

    k::div(
        "stack",
        vec![
            provider_strip,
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
                let heading = format!(
                    "Subtitle Search — {stitle} ({})",
                    arr_field(&sr, &["candidates"]).len()
                );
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
                                let cls = if act == "blacklisted" || act == "deleted" {
                                    "badge warn"
                                } else {
                                    "badge ok"
                                };
                                let prov = s_field(&h, &["provider"]);
                                let score = i_field(&h, &["score"]);
                                let sync = s_field(&h, &["sync_engine"]);
                                vec![
                                    k::span(cls, act),
                                    k::span("badge", s_field(&h, &["language"]).to_string()),
                                    k::span(
                                        "",
                                        if prov.is_empty() {
                                            "—".to_string()
                                        } else {
                                            prov.to_string()
                                        },
                                    ),
                                    k::span(
                                        "mono",
                                        if score > 0 {
                                            format!("{score}%")
                                        } else {
                                            "—".to_string()
                                        },
                                    ),
                                    k::span(
                                        "mono",
                                        if sync.is_empty() {
                                            "—".to_string()
                                        } else {
                                            sync.to_string()
                                        },
                                    ),
                                    k::span("mono", short_iso_time(s_field(&h, &["created_at"]))),
                                ]
                            })
                            .collect();
                        k::table(
                            &["Action", "Lang", "Provider", "Score", "Sync", "Time"],
                            trows,
                            "",
                        )
                    }
                    "blacklist" => {
                        let trows: Vec<Vec<AnyView>> = list
                            .into_iter()
                            .map(|b| {
                                vec![
                                    k::span("", s_field(&b, &["provider"]).to_string()),
                                    k::span("badge", s_field(&b, &["language"]).to_string()),
                                    k::span(
                                        "mono trunc sensitive-text",
                                        s_field(&b, &["release_name", "provider_sub_id"])
                                            .to_string(),
                                    ),
                                    k::span("field-hint", s_field(&b, &["reason"]).to_string()),
                                    k::span("mono", short_iso_time(s_field(&b, &["created_at"]))),
                                ]
                            })
                            .collect();
                        k::table(
                            &["Provider", "Lang", "Release / Sub ID", "Reason", "Time"],
                            trows,
                            "",
                        )
                    }
                    _ => {
                        let q = sub_filter.get().trim().to_ascii_lowercase();
                        let trows: Vec<Vec<AnyView>> = list
                            .into_iter()
                            .filter_map(|r| {
                                let cid =
                                    s_field(&r, &["catalog_item_id", "item_id", "id"]).to_string();
                                let fid = s_field(&r, &["media_file_id"]).to_string();
                                let title = s_field(&r, &["title", "series_title"]).to_string();
                                let ep_code = parse_ep_code_str(&r);
                                let path = s_field(&r, &["path"]).to_string();
                                let file_name = {
                                    let fn_field = s_field(&r, &["file_name"]);
                                    if !fn_field.is_empty() {
                                        fn_field.to_string()
                                    } else {
                                        path.rsplit(['/', '\\']).next().unwrap_or(&path).to_string()
                                    }
                                };
                                let display_title = if ep_code.is_empty() {
                                    title.clone()
                                } else {
                                    format!("{title} · {ep_code}")
                                };
                                let slots = arr_field(&r, &["missing_slots"]);
                                let unsynced = arr_field(&r, &["unsynced_track_ids"]).len();
                                let first_slot = slots.first();
                                let first_lang = first_slot
                                    .map(|s| s_field(s, &["lang"]))
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or("en")
                                    .to_string();
                                let first_forced =
                                    first_slot.is_some_and(|s| b_field(s, &["forced"]));
                                let first_hi = first_slot.is_some_and(|s| {
                                    b_field(s, &["hearing_impaired"])
                                        || s_field(s, &["hi"]).eq_ignore_ascii_case("only")
                                });
                                let mut parts = dedupe_slot_labels(slots);
                                if unsynced > 0 {
                                    parts.push(format!("{unsynced} unsynced"));
                                }
                                let summary = parts.join(" · ");
                                if !q.is_empty()
                                    && !display_title.to_ascii_lowercase().contains(&q)
                                    && !file_name.to_ascii_lowercase().contains(&q)
                                    && !summary.to_ascii_lowercase().contains(&q)
                                {
                                    return None;
                                }
                                let mut acts: Vec<AnyView> = Vec::new();
                                if !cid.is_empty() {
                                    let id_c = cid.clone();
                                    let f_c = fid.clone();
                                    let title_c = display_title.clone();
                                    acts.push(k::btn(
                                        "btn xs primary",
                                        "Search",
                                        Box::new(move || {
                                            let id_s = id_c.clone();
                                            let f_s = f_c.clone();
                                            let t_s = title_c.clone();
                                            spawn_local(async move {
                                                let body = if f_s.is_empty() {
                                                    json!({})
                                                } else {
                                                    json!({ "file_id": f_s })
                                                };
                                                match api_post(
                                                    &format!(
                                                        "/api/v1/subtitles/items/{}/search",
                                                        url_encode(&id_s)
                                                    ),
                                                    body,
                                                )
                                                .await
                                                {
                                                    Ok(v) => {
                                                        let cnt =
                                                            arr_field(&v, &["candidates"]).len();
                                                        let _ = search_target
                                                            .try_set(Some((t_s, id_s, v)));
                                                        app.toast(
                                                            "ok",
                                                            format!(
                                                                "Found {cnt} subtitle candidate(s)"
                                                            ),
                                                        );
                                                    }
                                                    Err(e) => app.toast("danger", e.to_string()),
                                                }
                                            });
                                        }),
                                    ));
                                }
                                if !fid.is_empty() {
                                    let cid_dl = cid.clone();
                                    let fid_dl = fid;
                                    acts.push(k::btn(
                                        "btn xs",
                                        "Download",
                                        Box::new(move || {
                                            spawn_mutation(
                                                app,
                                                "POST",
                                                format!(
                                                    "/api/v1/subtitles/files/{}/download",
                                                    url_encode(&fid_dl)
                                                ),
                                                Some(json!({
                                                    "catalog_item_id": cid_dl,
                                                    "media_file_id": fid_dl,
                                                    "language": first_lang,
                                                    "forced": first_forced,
                                                    "hearing_impaired": first_hi,
                                                })),
                                                "Subtitle download queued",
                                                Some(local_tick),
                                            );
                                        }),
                                    ));
                                }
                                if !cid.is_empty() {
                                    let cid_det = cid;
                                    acts.push(k::btn(
                                        "btn xs",
                                        "Tracks",
                                        Box::new(move || {
                                            app.detail_target.set(Some(DetailTarget {
                                                item_id: cid_det.clone(),
                                                initial_tab: "subtitles".to_string(),
                                            }));
                                        }),
                                    ));
                                }
                                let title_col = k::div(
                                    "",
                                    vec![
                                        view! { <SensitiveText text=display_title /> }.into_any(),
                                        if !file_name.is_empty() {
                                            k::div_text(
                                                "field-hint mono trunc sensitive-text",
                                                file_name,
                                            )
                                        } else {
                                            ().into_any()
                                        },
                                    ],
                                );
                                Some(vec![
                                    title_col,
                                    k::span("field-hint", summary),
                                    k::div("flex", acts),
                                ])
                            })
                            .collect();
                        if trows.is_empty() {
                            return view! { <EmptyState title="No wanted subtitles match filter".to_string() /> }.into_any();
                        }
                        k::table(&["Title & File", "Missing / Status", "Actions"], trows, "")
                    }
                }
            })),
        ],
    )
}

const MAX_CROSSSEED_UPLOAD_BYTES: f64 = (2 * 1024 * 1024) as f64;

fn format_token_label(raw: &str) -> String {
    let cleaned = raw.trim().replace('_', " ");
    if cleaned.is_empty() {
        return String::new();
    }
    cleaned
        .split_whitespace()
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn time_cell_view(raw: &str) -> AnyView {
    let (rel, local, tip) = format_local_time_parts(raw);
    if (rel.is_empty() || rel == "—") && local.is_empty() {
        return view! { <span class="field-hint">"—"</span> }.into_any();
    }
    view! {
        <div class="time-cell" title=tip>
            {(!rel.is_empty()).then(|| view! { <span class="time-rel">{rel}</span> })}
            {(!local.is_empty()).then(|| view! { <span class="time-local">{local}</span> })}
        </div>
    }
    .into_any()
}

fn compact_ts_age(label: &str, raw: &str) -> (String, String) {
    let (rel, _, tip) = format_local_time_parts(raw);
    if raw.trim().is_empty() || rel.is_empty() || rel == "—" {
        (format!("{label}: idle"), String::new())
    } else {
        (format!("{label}: {rel}"), tip)
    }
}

fn history_outcome_badge(outcome: &str, is_blocklist: bool) -> (&'static str, String) {
    let lc = outcome.trim().to_ascii_lowercase();
    if lc.is_empty() && is_blocklist {
        return ("warn", "Blocklisted".to_string());
    }
    match lc.as_str() {
        "snatched" => ("info", "Snatched".to_string()),
        "grabbed" => ("info", "Grabbed".to_string()),
        "imported" => ("ok", "Imported".to_string()),
        "completed" => ("ok", "Completed".to_string()),
        "failed" | "rejected" | "error" => ("danger", format_token_label(&lc)),
        "blocklisted" | "blocked" | "skipped" => ("warn", format_token_label(&lc)),
        "" => ("info", "Recorded".to_string()),
        _ => ("info", format_token_label(outcome)),
    }
}

fn crossseed_outcome_badge(o: &Value) -> (&'static str, String) {
    let injected = b_field(o, &["injected"]);
    let verified = b_field(o, &["piece_verified"]);
    let partial = b_field(o, &["partial_match"]);
    let matched_files = i_field(o, &["matched_files"]).max(0);
    let total_files = i_field(o, &["total_files"]).max(0);
    let reason_lc = s_field(o, &["reason"]).to_ascii_lowercase();
    if injected {
        ("ok", "Injected".to_string())
    } else if verified {
        ("accent", "Verified".to_string())
    } else if matched_files > 0 && partial {
        ("warn", format!("Partial {matched_files}/{total_files}"))
    } else if matched_files > 0 {
        ("info", format!("Matched {matched_files}/{total_files}"))
    } else if reason_lc.contains("error") || reason_lc.contains("fail") {
        ("danger", "Error".to_string())
    } else {
        ("warn", "Skipped".to_string())
    }
}

#[component]
fn CrossSeedWorkspace() -> impl IntoView {
    let app = expect_context::<AppState>();
    let status = RwSignal::new(Value::Null);
    let diag = RwSignal::new(Value::Null);
    let matches = RwSignal::new(Vec::<Value>::new());
    let cs_config = RwSignal::new(Value::Null);
    let search_busy = RwSignal::new(false);
    let search_report = RwSignal::new(Option::<Value>::None);
    let upload_busy = RwSignal::new(false);
    let upload_result = RwSignal::new(Option::<Value>::None);
    let explainer_open = RwSignal::new(true);

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/crossseed/status").await {
                let _ = status.try_set(v);
            }
            if let Ok(v) = api_get("/api/v1/crossseed/link-diagnostics").await {
                let _ = diag.try_set(v);
            }
            if let Ok(v) = api_get("/api/v1/crossseed/matches").await {
                let _ = matches.try_set(arr_field(&v, &["matches", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/crossseed/config").await {
                let _ = cs_config.try_set(v);
            }
        });
    });

    view! {
        <div class="page-wrap">
            <div class="toolbar">
                <div class="toolbar-group">
                    <button
                        class="btn sm"
                        type="button"
                        disabled=move || search_busy.get()
                        on:click=move |_| {
                            if search_busy.get_untracked() {
                                return;
                            }
                            search_busy.set(true);
                            spawn_local(async move {
                                match api_post("/api/v1/crossseed/search", json!({ "dry_run": true })).await {
                                    Ok(v) => {
                                        let searched = i_field(&v, &["targets_searched"]).max(0);
                                        let matched = i_field(&v, &["matched_count"]).max(0);
                                        let _ = search_report.try_set(Some(v));
                                        app.toast(
                                            "ok",
                                            format!("Dry-run search complete: {searched} searched, {matched} matched"),
                                        );
                                        app.trigger_refresh();
                                    }
                                    Err(e) => app.toast("danger", format!("Cross-seed dry-run failed: {e}")),
                                }
                                let _ = search_busy.try_set(false);
                            });
                        }
                    >
                        {move || if search_busy.get() { "Searching (Dry-Run)..." } else { "Run Search (Dry-Run)" }}
                    </button>
                    <button class="btn sm primary" type="button" on:click=move |_| {
                        app.danger_confirm.set(Some(crate::state::DangerConfirmReq {
                            title: "Execute Live Cross-Seed Search & Inject".to_string(),
                            subtitle: "Injects matched .torrent entries into target clients".to_string(),
                            blast_summary: "Matches piece/size hashes across configured indexers and injects paused/linked cross-seed torrents.".to_string(),
                            confirm_label: "Run Live Cross-Seed".to_string(),
                            ack_label: Some("I have verified hardlink safety and want to run live cross-seed injection.".to_string()),
                            endpoint: "/api/v1/crossseed/search".to_string(),
                            method: "POST".to_string(),
                            payload: json!({ "dry_run": false }),
                            on_done_msg: "Live cross-seed run completed".to_string(),
                        }));
                    }>"Run Search (Live)"</button>
                </div>
                <div class="toolbar-group">
                    <button
                        class="btn sm"
                        type="button"
                        on:click=move |_| explainer_open.update(|v| *v = !*v)
                    >
                        {move || if explainer_open.get() { "Hide Guide" } else { "How Cross-Seed Works" }}
                    </button>
                </div>
            </div>

            <Show when=move || explainer_open.get()>
                <div class="explainer-banner">
                    <div class="explainer-banner-body" style="gap:8px;">
                        <div class="row">
                            <span class="explainer-banner-title">"How Cross-Seed Works"</span>
                            <span class="explainer-banner-text">"Zero extra disk usage via piece-verified same-filesystem hardlinks"</span>
                        </div>
                        <div class="three-col" style="gap:8px;">
                            <div class="subbox">
                                <div class="field-label">"1. Piece & Size Match"</div>
                                <div class="field-hint">"Matches candidate .torrent files across other trackers against existing files by exact piece SHA-1 and byte size."</div>
                            </div>
                            <div class="subbox">
                                <div class="field-label">"2. Hardlink Storage"</div>
                                <div class="field-hint">"Hardlinks matched files into link_dir on the same filesystem so cross-seeded torrents consume zero extra disk space."</div>
                            </div>
                            <div class="subbox">
                                <div class="field-label">"3. Safe Client Inject"</div>
                                <div class="field-hint">"Verifies pieces before injecting into your target BT client (paused when configured) with full dry-run support."</div>
                            </div>
                        </div>
                    </div>
                </div>
            </Show>

            {move || {
                let st = status.get();
                let d = diag.get();
                let counts = st.get("counts");
                let total_matched = counts
                    .map(|c| i_field(c, &["total_matched"]))
                    .unwrap_or(0)
                    .max(matches.get().len() as i64)
                    .max(0) as u64;
                let injected_count = counts
                    .map(|c| i_field(c, &["injected_count"]).max(0) as u64)
                    .unwrap_or(0);
                let unique_trackers = counts
                    .map(|c| i_field(c, &["unique_trackers"]).max(0) as u64)
                    .unwrap_or(0);
                let crossseed_bytes = counts
                    .and_then(|c| c.get("crossseed_saved_bytes").and_then(Value::as_u64))
                    .unwrap_or_else(|| {
                        if total_matched > 0 {
                            counts
                                .map(|c| i_field(c, &["saved_bytes"]).max(0) as u64)
                                .unwrap_or(0)
                        } else {
                            0
                        }
                    });
                let lib_saved = counts
                    .and_then(|c| c.get("library_hardlink_saved_bytes").and_then(Value::as_u64))
                    .unwrap_or_else(|| {
                        counts
                            .map(|c| i_field(c, &["saved_bytes"]).max(0) as u64)
                            .unwrap_or(0)
                    });

                let safe = b_field(&d, &["all_hardlink_safe", "ok", "safe"]);
                let link_type = s_field(&d, &["link_type"]);
                let link_lbl = if link_type.is_empty() {
                    "Device check".to_string()
                } else {
                    format_token_label(link_type)
                };

                let cursor = st.get("search_cursor");
                let pending = cursor
                    .map(|c| i_field(c, &["pending_targets"]).max(0) as u64)
                    .unwrap_or(0);
                let total_targets = cursor
                    .map(|c| i_field(c, &["total_targets"]).max(0) as u64)
                    .unwrap_or(0);
                let quota_deferred = cursor
                    .map(|c| i_field(c, &["quota_deferred_targets"]).max(0) as u64)
                    .unwrap_or(0);
                let searched = total_targets.saturating_sub(pending);
                let queue_pct = if total_targets > 0 {
                    ((searched as f64 / total_targets as f64) * 100.0).clamp(0.0, 100.0)
                } else {
                    0.0
                };
                let last_searched_raw = cursor
                    .map(|c| s_field(c, &["last_searched_at"]))
                    .unwrap_or("");
                let (last_q_rel, _, last_q_tip) = format_local_time_parts(last_searched_raw);

                let rt = st.get("runtime");
                let announces = rt
                    .map(|r| i_field(r, &["announces_evaluated"]).max(0) as u64)
                    .unwrap_or(0);
                let pre_skipped = rt
                    .map(|r| i_field(r, &["announces_pre_fetch_skipped"]).max(0) as u64)
                    .unwrap_or(0);
                let rss_sweeps = rt
                    .map(|r| i_field(r, &["rss_sweeps"]).max(0) as u64)
                    .unwrap_or(0);
                let search_cycles = rt
                    .map(|r| i_field(r, &["search_cycles"]).max(0) as u64)
                    .unwrap_or(0);
                let (ann_age, ann_tip) =
                    compact_ts_age("IRC", rt.map(|r| s_field(r, &["last_announce_at"])).unwrap_or(""));
                let (rss_age, rss_tip) =
                    compact_ts_age("RSS", rt.map(|r| s_field(r, &["last_rss_sweep_at"])).unwrap_or(""));
                let (sch_age, sch_tip) =
                    compact_ts_age("Search", rt.map(|r| s_field(r, &["last_search_at"])).unwrap_or(""));

                let enabled = app.is_module_running("cross-seed")
                    || app.is_module_running("crossseed")
                    || b_field(&st, &["enabled"]);

                let matches_det = format!(
                    "{injected_count} injected · {unique_trackers} trackers · {} saved",
                    fmt_bytes(crossseed_bytes)
                );
                let safe_det = format!(
                    "{link_lbl} · Library hardlinks: {} deduped",
                    fmt_bytes(lib_saved)
                );

                view! {
                    <div class="kpi-grid">
                        <KpiCard
                            label="Cross-Seed Matches".to_string()
                            value=total_matched.to_string()
                            detail=matches_det
                        />
                        <KpiCard
                            label="Hardlink Safety".to_string()
                            value={if d.is_null() {
                                "Checking...".to_string()
                            } else if safe {
                                "Verified".to_string()
                            } else {
                                "Check".to_string()
                            }}
                            detail=safe_det
                        />
                        <div class="kpi-card">
                            <div class="kpi-label">
                                <span>"Search Queue"</span>
                                {(!last_searched_raw.trim().is_empty() && !last_q_rel.is_empty() && last_q_rel != "—").then(|| view! {
                                    <span class="mono" title=last_q_tip.clone()>{last_q_rel.clone()}</span>
                                })}
                            </div>
                            <div class="kpi-value">{format!("{searched}/{total_targets}")}</div>
                            <div class="progress-track">
                                <div class="progress-fill ok" style=format!("width:{queue_pct:.1}%;")></div>
                            </div>
                            <div class="kpi-detail" title=last_q_tip>
                                {format!("{pending} pending · {quota_deferred} quota-deferred")}
                            </div>
                        </div>
                        <div class="kpi-card">
                            <div class="kpi-label">
                                <span>"Intake Pipelines"</span>
                                <StatusBadge
                                    tone={if enabled { "ok" } else { "warn" }}
                                    label={if enabled { "Active".to_string() } else { "Disabled".to_string() }}
                                />
                            </div>
                            <div class="kpi-value" style="font-size:15px;">
                                {format!("{announces} IRC · {rss_sweeps} RSS · {search_cycles} search")}
                            </div>
                            <div class="kpi-detail">
                                {format!("{pre_skipped} IRC pre-skipped")}
                            </div>
                            <div class="kpi-detail flex wrap" style="gap:6px;">
                                <span title=ann_tip>{ann_age}</span>
                                <span>"·"</span>
                                <span title=rss_tip>{rss_age}</span>
                                <span>"·"</span>
                                <span title=sch_tip>{sch_age}</span>
                            </div>
                        </div>
                    </div>
                }
            }}

            <Show when=move || search_report.get().is_some()>
                {move || {
                    let rep = search_report.get().unwrap_or(Value::Null);
                    let discovered = i_field(&rep, &["targets_discovered"]).max(0);
                    let searched = i_field(&rep, &["targets_searched"]).max(0);
                    let evals = i_field(&rep, &["candidates_evaluated"]).max(0);
                    let skipped = i_field(&rep, &["pre_fetch_skipped"]).max(0);
                    let matched = i_field(&rep, &["matched_count"]).max(0);
                    let deferred = i_field(&rep, &["quota_deferred"]).max(0);
                    let errs: Vec<String> = arr_field(&rep, &["errors"])
                        .iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect();
                    let err_cnt = errs.len();
                    view! {
                        <div class="card">
                            <div class="card-head">
                                <div>
                                    <div class="card-title">"Dry-Run Search Report"</div>
                                    <div class="card-sub">"Immediate summary from manual dry-run scan"</div>
                                </div>
                                <div class="flex">
                                    <StatusBadge tone="info" label="Dry-Run".to_string() />
                                    <button class="btn xs" type="button" on:click=move |_| search_report.set(None)>"Dismiss"</button>
                                </div>
                            </div>
                            <div class="chip-bar">
                                <span class="badge">{format!("Targets Discovered: {discovered}")}</span>
                                <span class="badge info">{format!("Searched: {searched}")}</span>
                                <span class="badge">{format!("Candidates Evaluated: {evals}")}</span>
                                <span class="badge">{format!("Pre-Fetch Skipped: {skipped}")}</span>
                                <span class={if matched > 0 { "badge ok" } else { "badge" }}>{format!("Matched: {matched}")}</span>
                                <span class={if deferred > 0 { "badge warn" } else { "badge" }}>{format!("Quota Deferred: {deferred}")}</span>
                                <span class={if err_cnt > 0 { "badge danger" } else { "badge ok" }}>{format!("Errors: {err_cnt}")}</span>
                            </div>
                            {(!errs.is_empty()).then(|| view! {
                                <div class="subbox stack" style="gap:4px;">
                                    {errs.into_iter().take(6).map(|err| view! {
                                        <div class="field-hint mono">{err}</div>
                                    }).collect_view()}
                                </div>
                            })}
                        </div>
                    }
                }}
            </Show>

            {move || {
                let cfg = cs_config.get();
                let cfg_dry = if cfg.is_null() { true } else { b_field(&cfg, &["dry_run"]) };
                let match_mode = s_field(&cfg, &["match_mode"]);
                let link_type = s_field(&cfg, &["link_type"]);
                let link_dir = s_field(&cfg, &["link_dir"]).to_string();
                let verify = b_field(&cfg, &["verify_pieces_before_inject"]);
                let paused = b_field(&cfg, &["inject_paused"]);
                let rss_on = b_field(&cfg, &["rss_enabled"]);
                let search_on = b_field(&cfg, &["search_enabled"]);
                let ann_on = b_field(&cfg, &["enabled_on_announce"]);
                let comp_on = b_field(&cfg, &["enabled_on_complete"]);
                let mut triggers = Vec::new();
                if comp_on { triggers.push("Complete"); }
                if ann_on { triggers.push("IRC"); }
                if rss_on { triggers.push("RSS"); }
                if search_on { triggers.push("Search"); }
                let trig_lbl = if triggers.is_empty() { "Manual only".to_string() } else { triggers.join(" · ") };

                view! {
                    <div class="card">
                        <div class="card-head">
                            <div>
                                <div class="card-title">"Active Cross-Seed Policy & .torrent Test"</div>
                                <div class="card-sub">"Configured engine policy and dry-run single-torrent verification"</div>
                            </div>
                            <div class="flex wrap">
                                <StatusBadge
                                    tone={if cfg_dry { "info" } else { "ok" }}
                                    label={if cfg_dry { "Dry-Run Policy".to_string() } else { "Live Policy".to_string() }}
                                />
                                <button
                                    class="btn xs"
                                    type="button"
                                    on:click=move |_| app.navigate(Route::Settings(SettingsTab::System))
                                >"Settings"</button>
                            </div>
                        </div>
                        <div class="chip-bar">
                            {(!match_mode.is_empty()).then(|| view! {
                                <span class="badge">{format!("Mode: {}", format_token_label(match_mode))}</span>
                            })}
                            {(!link_type.is_empty()).then(|| view! {
                                <span class="badge">{format!("Link: {}", format_token_label(link_type))}</span>
                            })}
                            <span class="badge">{format!("Verify Pieces: {}", if verify { "On" } else { "Off" })}</span>
                            <span class="badge">{format!("Inject Paused: {}", if paused { "Yes" } else { "No" })}</span>
                            <span class="badge">{format!("Triggers: {trig_lbl}")}</span>
                            {(!link_dir.is_empty()).then(|| view! {
                                <span class="badge mono sensitive-text">{format!("Dir: {link_dir}")}</span>
                            })}
                        </div>
                        <div class="file-drop-row">
                            <div class="stack" style="gap:4px;flex:1;min-width:220px;">
                                <label class="field-label">"Test .torrent File (Dry-Run)"</label>
                                <div class="field-hint">"Uploads a .torrent (≤ 2 MiB) to /api/v1/crossseed/upload?dry_run=true without injecting."</div>
                            </div>
                            <div class="flex wrap">
                                <input
                                    type="file"
                                    accept=".torrent,application/x-bittorrent"
                                    disabled=move || upload_busy.get()
                                    on:change=move |ev| {
                                        let Some(input) = ev
                                            .target()
                                            .and_then(|t| t.dyn_into::<web_sys::HtmlInputElement>().ok())
                                        else {
                                            return;
                                        };
                                        let Some(file) = input.files().and_then(|fl| fl.get(0)) else {
                                            return;
                                        };
                                        let size = file.size();
                                        if !size.is_finite() || size <= 0.0 || size > MAX_CROSSSEED_UPLOAD_BYTES {
                                            input.set_value("");
                                            app.toast("warn", "Test .torrent file must be between 1 B and 2 MiB");
                                            return;
                                        }
                                        let Ok(form) = web_sys::FormData::new() else {
                                            app.toast("danger", "Failed to prepare upload form");
                                            return;
                                        };
                                        let fname = file.name();
                                        let _ = form.append_with_blob_and_filename("torrent", &file, &fname);
                                        input.set_value("");
                                        upload_busy.set(true);
                                        spawn_local(async move {
                                            match api_post_form("/api/v1/crossseed/upload?dry_run=true", &form).await {
                                                Ok(v) => {
                                                    let mf = i_field(&v, &["matched_files"]).max(0);
                                                    let tf = i_field(&v, &["total_files"]).max(0);
                                                    let _ = upload_result.try_set(Some(v));
                                                    app.toast("ok", format!("Tested {fname}: {mf}/{tf} files matched (dry-run)"));
                                                    app.trigger_refresh();
                                                }
                                                Err(e) => app.toast("danger", format!("Test upload failed: {e}")),
                                            }
                                            let _ = upload_busy.try_set(false);
                                        });
                                    }
                                />
                                {move || upload_busy.get().then(|| view! {
                                    <span class="badge info">"Testing..."</span>
                                })}
                            </div>
                        </div>
                        <Show when=move || upload_result.get().is_some()>
                            {move || {
                                let res = upload_result.get().unwrap_or(Value::Null);
                                let cname = s_field(&res, &["candidate_name", "name"]).to_string();
                                let tracker = s_field(&res, &["tracker_domain", "tracker"]).to_string();
                                let mf = i_field(&res, &["matched_files"]).max(0);
                                let tf = i_field(&res, &["total_files"]).max(0);
                                let mbytes = i_field(&res, &["matched_bytes"]).max(0) as u64;
                                let verified = b_field(&res, &["piece_verified"]);
                                let reason = s_field(&res, &["reason"]).to_string();
                                let tone = if verified { "ok" } else if mf > 0 { "info" } else { "warn" };
                                let lbl = if verified {
                                    "Piece Verified (Dry-Run)".to_string()
                                } else {
                                    format!("{mf}/{tf} Files Matched")
                                };
                                view! {
                                    <div class="subbox stack" style="gap:6px;">
                                        <div class="row">
                                            <div class="flex wrap">
                                                <StatusBadge tone=tone label=lbl />
                                                {(!cname.is_empty()).then(|| view! { <SensitiveText text=cname /> })}
                                                {(!tracker.is_empty()).then(|| view! { <span class="badge sensitive-text">{tracker}</span> })}
                                                {(mbytes > 0).then(|| view! { <span class="badge mono">{fmt_bytes(mbytes)}</span> })}
                                            </div>
                                            <button class="btn xs" type="button" on:click=move |_| upload_result.set(None)>"Clear"</button>
                                        </div>
                                        {(!reason.is_empty()).then(|| view! { <div class="field-hint">{reason}</div> })}
                                    </div>
                                }
                            }}
                        </Show>
                    </div>
                }
            }}

            <div class="card">
                <div class="card-head">
                    <div>
                        <div class="card-title">"Recent Engine Decisions"</div>
                        <div class="card-sub">"Per-candidate evaluation outcomes across IRC, RSS, search, and manual tests"</div>
                    </div>
                    {move || {
                        let cnt = status
                            .get()
                            .get("runtime")
                            .map(|r| arr_field(r, &["recent_outcomes"]).len())
                            .unwrap_or(0);
                        view! { <span class="badge mono">{format!("{cnt} recent")}</span> }
                    }}
                </div>
                {move || {
                    let st = status.get();
                    let outcomes = st
                        .get("runtime")
                        .map(|r| arr_field(r, &["recent_outcomes"]).to_vec())
                        .unwrap_or_default();
                    if outcomes.is_empty() {
                        return view! {
                            <EmptyState
                                title="No recent engine decisions yet".to_string()
                                detail="Run a Dry-Run Search or test a .torrent file above to inspect candidate match and skip reasons.".to_string()
                            />
                        }.into_any();
                    }
                    view! {
                        <div class="table-wrap">
                            <table>
                                <thead>
                                    <tr>
                                        <th>"Candidate"</th>
                                        <th>"Tracker"</th>
                                        <th>"Outcome"</th>
                                        <th>"Reason"</th>
                                        <th>"Time"</th>
                                    </tr>
                                </thead>
                                <tbody>
                                    {outcomes.into_iter().map(|o| {
                                        let name = s_field(&o, &["name", "candidate_name", "release_title"]).to_string();
                                        let tracker = s_field(&o, &["tracker_domain", "tracker"]).to_string();
                                        let trig = s_field(&o, &["trigger_source"]).to_string();
                                        let (tone, lbl) = crossseed_outcome_badge(&o);
                                        let reason = s_field(&o, &["reason"]).to_string();
                                        let at_raw = s_field(&o, &["at", "created_at"]);
                                        let time_view = time_cell_view(at_raw);
                                        view! {
                                            <tr>
                                                <td>
                                                    <div class="stack" style="gap:3px;">
                                                        <SensitiveText text=if name.is_empty() { "—".to_string() } else { name } />
                                                        {(!trig.is_empty()).then(|| view! {
                                                            <div><span class="badge">{format_token_label(&trig)}</span></div>
                                                        })}
                                                    </div>
                                                </td>
                                                <td class="sensitive-text">{if tracker.is_empty() { "—".to_string() } else { tracker }}</td>
                                                <td><StatusBadge tone=tone label=lbl /></td>
                                                <td class="field-hint">{if reason.is_empty() { "—".to_string() } else { reason }}</td>
                                                <td>{time_view}</td>
                                            </tr>
                                        }
                                    }).collect_view()}
                                </tbody>
                            </table>
                        </div>
                    }.into_any()
                }}
            </div>

            <div class="card">
                <div class="card-head">
                    <div>
                        <div class="card-title">"Cross-Seed Matches"</div>
                        <div class="card-sub">"Verified and injected cross-seed records"</div>
                    </div>
                    {move || view! { <span class="badge mono">{format!("{} logged", matches.get().len())}</span> }}
                </div>
                {move || {
                    let list = matches.get();
                    if list.is_empty() {
                        return view! {
                            <EmptyState
                                title="No cross-seed matches logged yet".to_string()
                                detail="Verified matches and injected cross-seed torrents are recorded here.".to_string()
                            />
                        }.into_any();
                    }
                    view! {
                        <div class="table-wrap">
                            <table>
                                <thead>
                                    <tr>
                                        <th>"Release"</th>
                                        <th>"Tracker"</th>
                                        <th>"Mode & Link"</th>
                                        <th>"Status"</th>
                                        <th>"Time"</th>
                                    </tr>
                                </thead>
                                <tbody>
                                    {list.into_iter().map(|m| {
                                        let title = s_field(&m, &["candidate_name", "release_title", "title", "name"]).to_string();
                                        let tracker = s_field(&m, &["tracker_domain", "tracker", "indexer"]).to_string();
                                        let mode = s_field(&m, &["match_mode", "mode"]).to_string();
                                        let link_t = s_field(&m, &["link_type"]).to_string();
                                        let matched_bytes = i_field(&m, &["matched_bytes"]).max(0) as u64;
                                        let mf = i_field(&m, &["matched_files"]).max(0);
                                        let tf = i_field(&m, &["total_files"]).max(0);
                                        let reason = s_field(&m, &["reason"]).to_string();
                                        let explicit_st = s_field(&m, &["status"]);
                                        let (st_tone, st_label) = if !explicit_st.is_empty() {
                                            let lc = explicit_st.to_ascii_lowercase();
                                            let t = if lc.contains("inj") || lc == "ok" {
                                                "ok"
                                            } else if lc.contains("ver") {
                                                "accent"
                                            } else if lc.contains("part") {
                                                "warn"
                                            } else {
                                                "info"
                                            };
                                            (t, format_token_label(explicit_st))
                                        } else if b_field(&m, &["injected"]) {
                                            ("ok", "Injected".to_string())
                                        } else if b_field(&m, &["verified"]) {
                                            ("accent", "Verified".to_string())
                                        } else if b_field(&m, &["partial_match"]) {
                                            ("warn", "Partial".to_string())
                                        } else {
                                            ("info", "Matched".to_string())
                                        };
                                        let time_view = time_cell_view(s_field(&m, &["created_at", "at", "matched_at"]));
                                        view! {
                                            <tr>
                                                <td>
                                                    <div class="stack" style="gap:2px;">
                                                        <SensitiveText text=if title.is_empty() { "—".to_string() } else { title } />
                                                        {(tf > 0 || !reason.is_empty()).then(|| view! {
                                                            <div class="field-hint">
                                                                {if tf > 0 && !reason.is_empty() {
                                                                    format!("{mf}/{tf} files · {reason}")
                                                                } else if tf > 0 {
                                                                    format!("{mf}/{tf} files")
                                                                } else {
                                                                    reason
                                                                }}
                                                            </div>
                                                        })}
                                                    </div>
                                                </td>
                                                <td class="sensitive-text">{if tracker.is_empty() { "—".to_string() } else { tracker }}</td>
                                                <td>
                                                    <div class="flex wrap" style="gap:4px;">
                                                        {(!mode.is_empty()).then(|| view! { <span class="badge">{format_token_label(&mode)}</span> })}
                                                        {(!link_t.is_empty()).then(|| view! { <span class="badge info">{format_token_label(&link_t)}</span> })}
                                                        {(matched_bytes > 0).then(|| view! { <span class="badge mono">{fmt_bytes(matched_bytes)}</span> })}
                                                    </div>
                                                </td>
                                                <td><StatusBadge tone=st_tone label=st_label /></td>
                                                <td>{time_view}</td>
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
    let search_q = RwSignal::new(String::new());
    let indexer_filter = RwSignal::new("all".to_string());
    let removing_ids = RwSignal::new(BTreeSet::<String>::new());

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/activity/history").await {
                let _ = history.try_set(arr_field(&v, &["records", "items", "history"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/activity/blocklist").await {
                let _ =
                    blocklist.try_set(arr_field(&v, &["records", "items", "blocklist"]).to_vec());
            }
        });
    });

    let active_list = Memo::new(move |_| {
        if mode.get() == "blocklist" {
            blocklist.get()
        } else {
            history.get()
        }
    });

    let indexer_options = Memo::new(move |_| {
        let mut set = BTreeSet::<String>::new();
        for it in active_list.get() {
            let (idx_name, _) = format_indexer_badge(
                s_field(&it, &["indexer_id", "indexer"]),
                s_field(&it, &["indexer_name"]),
                s_field(&it, &["indexer_channel"]),
            );
            if !idx_name.is_empty() {
                set.insert(idx_name);
            }
        }
        set.into_iter().collect::<Vec<_>>()
    });

    view! {
        <div class="page-wrap">
            <div class="toolbar">
                <div class="segmented">
                    <button
                        class=move || if mode.get() == "history" { "seg-btn active" } else { "seg-btn" }
                        type="button"
                        on:click=move |_| {
                            mode.set("history".to_string());
                            indexer_filter.set("all".to_string());
                        }
                    >"Grab & Import History"</button>
                    <button
                        class=move || if mode.get() == "blocklist" { "seg-btn active" } else { "seg-btn" }
                        type="button"
                        on:click=move |_| {
                            mode.set("blocklist".to_string());
                            indexer_filter.set("all".to_string());
                        }
                    >"Blocklist"</button>
                </div>
                <div class="toolbar-group">
                    <input
                        type="search"
                        class="input-sm"
                        style="width:230px;"
                        placeholder="Filter release, indexer, event, reason..."
                        aria-label="Filter history or blocklist entries"
                        prop:value=move || search_q.get()
                        on:input=move |ev| search_q.set(event_target_value(&ev))
                    />
                    <select
                        class="input-sm"
                        aria-label="Filter by indexer"
                        prop:value=move || indexer_filter.get()
                        on:change=move |ev| indexer_filter.set(event_target_value(&ev))
                    >
                        <option value="all">"All Indexers"</option>
                        {move || {
                            indexer_options
                                .get()
                                .into_iter()
                                .map(|name| view! { <option value=name.clone()>{name.clone()}</option> })
                                .collect_view()
                        }}
                    </select>
                    <Show when=move || !search_q.get().is_empty() || indexer_filter.get() != "all">
                        <button
                            class="btn xs"
                            type="button"
                            on:click=move |_| {
                                search_q.set(String::new());
                                indexer_filter.set("all".to_string());
                            }
                        >"Clear"</button>
                    </Show>
                    {move || {
                        let total = active_list.get().len();
                        view! { <span class="badge mono">{format!("{total} total")}</span> }
                    }}
                </div>
            </div>

            <div class="card">
                {move || {
                    let is_blocklist = mode.get() == "blocklist";
                    let raw = active_list.get();
                    if raw.is_empty() {
                        return view! { <EmptyState title="No entries recorded".to_string() /> }.into_any();
                    }
                    let q = search_q.get().trim().to_ascii_lowercase();
                    let idx_sel = indexer_filter.get();
                    let filtered: Vec<Value> = raw
                        .into_iter()
                        .filter(|it| {
                            let title = s_field(it, &["release_title", "source_title", "title"]);
                            let raw_id = s_field(it, &["indexer_id", "indexer"]);
                            let raw_name = s_field(it, &["indexer_name"]);
                            let raw_chan = s_field(it, &["indexer_channel"]);
                            let (idx_name, idx_chan) = format_indexer_badge(raw_id, raw_name, raw_chan);
                            if idx_sel != "all" && idx_name != idx_sel {
                                return false;
                            }
                            if q.is_empty() {
                                return true;
                            }
                            let outcome = s_field(it, &["outcome", "event_type", "status"]);
                            let reason = s_field(it, &["reason", "message"]);
                            title.to_ascii_lowercase().contains(&q)
                                || idx_name.to_ascii_lowercase().contains(&q)
                                || idx_chan.to_ascii_lowercase().contains(&q)
                                || raw_id.to_ascii_lowercase().contains(&q)
                                || outcome.to_ascii_lowercase().contains(&q)
                                || reason.to_ascii_lowercase().contains(&q)
                        })
                        .collect();

                    if filtered.is_empty() {
                        return view! {
                            <EmptyState
                                title="No entries match current filters".to_string()
                                detail="Try clearing the search query or indexer filter.".to_string()
                            />
                        }.into_any();
                    }

                    view! {
                        <div class="table-wrap">
                            <table>
                                <thead>
                                    <tr>
                                        <th>"Release"</th>
                                        <th>"Indexer"</th>
                                        <th>"Event / Reason"</th>
                                        <th>"Time"</th>
                                        {is_blocklist.then(|| view! { <th>"Actions"</th> })}
                                    </tr>
                                </thead>
                                <tbody>
                                    {filtered.into_iter().map(|it| {
                                        let title = s_field(&it, &["release_title", "source_title", "title"]).to_string();
                                        let (idx_name, idx_chan) = format_indexer_badge(
                                            s_field(&it, &["indexer_id", "indexer"]),
                                            s_field(&it, &["indexer_name"]),
                                            s_field(&it, &["indexer_channel"]),
                                        );
                                        let outcome = s_field(&it, &["outcome", "event_type", "status"]);
                                        let reason = s_field(&it, &["reason", "message"]).to_string();
                                        let (ev_tone, ev_label) = history_outcome_badge(outcome, is_blocklist);
                                        let time_view = time_cell_view(s_field(&it, &["created_at", "grabbed_at", "date"]));
                                        let row_id = s_field(&it, &["id"]).to_string();
                                        view! {
                                            <tr>
                                                <td><SensitiveText text=if title.is_empty() { "—".to_string() } else { title } /></td>
                                                <td>
                                                    <div class="flex wrap" style="gap:6px;">
                                                        <SensitiveText text=idx_name />
                                                        {(!idx_chan.is_empty()).then(|| view! {
                                                            <span class="badge">{idx_chan}</span>
                                                        })}
                                                    </div>
                                                </td>
                                                <td>
                                                    <div class="stack" style="gap:3px;">
                                                        <div><StatusBadge tone=ev_tone label=ev_label /></div>
                                                        {(!reason.is_empty()).then(|| view! {
                                                            <div class="field-hint">{reason}</div>
                                                        })}
                                                    </div>
                                                </td>
                                                <td>{time_view}</td>
                                                {is_blocklist.then(|| {
                                                    let id_dis = row_id.clone();
                                                    let id_lbl = row_id.clone();
                                                    let id_clk = row_id.clone();
                                                    view! {
                                                        <td>
                                                            <button
                                                                class="btn xs danger"
                                                                type="button"
                                                                disabled=move || id_dis.is_empty() || removing_ids.with(|s| s.contains(&id_dis))
                                                                on:click=move |_| {
                                                                    let id = id_clk.clone();
                                                                    if id.is_empty() {
                                                                        return;
                                                                    }
                                                                    removing_ids.update(|s| {
                                                                        s.insert(id.clone());
                                                                    });
                                                                    spawn_local(async move {
                                                                        let path = format!("/api/v1/activity/blocklist/{}", url_encode(&id));
                                                                        match api_req("DELETE", &path, None).await {
                                                                            Ok(_) => {
                                                                                app.toast("ok", "Removed entry from blocklist");
                                                                                app.trigger_refresh();
                                                                            }
                                                                            Err(e) => {
                                                                                app.toast("danger", format!("Failed to remove blocklist entry: {e}"));
                                                                            }
                                                                        }
                                                                        let _ = removing_ids.try_update(|s| {
                                                                            s.remove(&id);
                                                                        });
                                                                    });
                                                                }
                                                            >
                                                                {move || if removing_ids.with(|s| s.contains(&id_lbl)) { "Removing..." } else { "Remove" }}
                                                            </button>
                                                        </td>
                                                    }
                                                })}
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
