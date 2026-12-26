use crate::api::{
    api_get, arr_field, b_field, f_field, fmt_trimmed2, s_field, spawn_req_cb, url_encode, window,
};
use crate::components::dom::{self, IconKind};
use crate::json_lite::{json, Value};
use crate::state::{
    AppState, DangerConfirmReq, DetailTarget, LibraryTab, LiveTvSubTab, OpsTab, PipelineTab,
    RequestsTab, Route, SettingsTab, TransferFocus,
};
use leptos::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

#[derive(Clone)]
struct CmdEntry {
    group: &'static str,
    title: String,
    subtitle: String,
    action: CmdAction,
}

fn cmd_match_rank(title: &str, subtitle: &str, group: &str, q: &str) -> Option<u8> {
    if q.is_empty() {
        return Some(0);
    }
    let tl = title.to_ascii_lowercase();
    let seg = tl.rsplit_once(" · ").map_or(tl.as_str(), |(_, s)| s);
    if tl == q || seg == q {
        Some(0)
    } else if tl.starts_with(q) || seg.starts_with(q) {
        Some(1)
    } else if tl.contains(q) {
        Some(2)
    } else if subtitle.to_ascii_lowercase().contains(q) {
        Some(3)
    } else if group.to_ascii_lowercase().contains(q) {
        Some(4)
    } else {
        None
    }
}

fn rank_cmd_entries(all: Vec<CmdEntry>, q: &str, limit: usize) -> Vec<CmdEntry> {
    let mut ranked: Vec<(u8, CmdEntry)> = all
        .into_iter()
        .filter_map(|e| cmd_match_rank(&e.title, &e.subtitle, e.group, q).map(|r| (r, e)))
        .collect();
    crate::api::sort_slice_by_key(&mut ranked, |(r, _)| *r);
    ranked.into_iter().map(|(_, e)| e).take(limit).collect()
}

#[derive(Clone)]
enum CmdAction {
    Nav(Route),
    Detail(String),
    TransferInspect(String),
    LiveTvChannel(String),
    FindAdd(String),
    AddTorrent,
    PauseAllTransfers,
    ResumeAllTransfers,
    ToggleAltSpeed,
    OpenQbitFleet,
    OpenQbitCats,
    SwarmPanel(&'static str),
    ToggleTheme,
    ToggleDensity,
    ToggleIncognito,
    SetUiScale(&'static str),
}

fn transfer_batch_confirm_req(
    action: &'static str,
    hashes: Vec<String>,
    private_count: usize,
    dry_count: Option<usize>,
) -> DangerConfirmReq {
    let cnt = dry_count.unwrap_or(hashes.len());
    let is_resume = action == "resume";
    let state_word = if is_resume {
        " paused transfer(s)"
    } else {
        " active transfer(s)"
    };
    let subtitle = if private_count > 0 {
        crate::api::sbuf!(cnt, state_word, " · ", private_count, " private tracker")
    } else {
        crate::api::fmt_suf(&cnt, state_word)
    };
    if is_resume {
        DangerConfirmReq {
            title: "Resume All Transfers?".to_string(),
            subtitle,
            blast_summary: "Resuming paused transfers restarts network traffic and tracker announces across all client backends, including torrents that may have been paused intentionally."
                .to_string(),
            confirm_label: "Resume All Transfers".to_string(),
            ack_label: Some(
                "I reviewed the transfer count and want to resume all paused transfers.".to_string(),
            ),
            endpoint: "/api/v1/transfers/batch".to_string(),
            method: "POST".to_string(),
            payload: json!({
                "hashes": hashes,
                "action": { "action": "resume" },
                "dry_run": false
            }),
            on_done_msg: crate::api::sbuf!("Resumed ", cnt, " transfer(s)"),
        }
    } else {
        DangerConfirmReq {
            title: "Pause All Transfers?".to_string(),
            subtitle,
            blast_summary: "Pausing active transfers stops uploads and downloads across all client backends. Pausing private-tracker torrents early may violate Hit-and-Run or seeding obligations."
                .to_string(),
            confirm_label: "Pause All Transfers".to_string(),
            ack_label: Some(
                "I reviewed the transfer count and want to pause all active transfers.".to_string(),
            ),
            endpoint: "/api/v1/transfers/batch".to_string(),
            method: "POST".to_string(),
            payload: json!({
                "hashes": hashes,
                "action": { "action": "pause" },
                "dry_run": false
            }),
            on_done_msg: crate::api::sbuf!("Paused ", cnt, " transfer(s)"),
        }
    }
}

#[inline(never)]
fn spawn_control_all_transfers(
    app: AppState,
    action: &'static str,
    _ok_verb: &'static str,
    err_verb: &'static str,
) {
    spawn_req_cb(
        app,
        "GET",
        "/api/v1/transfers".to_string(),
        None,
        None,
        err_verb,
        Box::new(move |v| {
            let want_paused = action == "resume";
            let mut hashes = Vec::new();
            let mut private_count = 0usize;
            for t in arr_field(&v, &["transfers", "items"]) {
                let h = s_field(t, &["info_hash", "hash"]).trim();
                if h.is_empty() {
                    continue;
                }
                let st = s_field(t, &["state"]).to_ascii_lowercase();
                let cs = s_field(t, &["client_state"]).to_ascii_lowercase();
                let is_paused = st.contains("pause")
                    || st.contains("stop")
                    || cs.contains("pause")
                    || cs.contains("stop");
                if is_paused == want_paused {
                    if b_field(t, &["is_private", "private"]) {
                        private_count += 1;
                    }
                    hashes.push(h.to_string());
                }
            }
            if hashes.is_empty() {
                app.toast("info", crate::api::fmt_pre("No transfers to ", &(action)));
                return;
            }
            let dry_hashes = hashes.clone();
            spawn_req_cb(
                app,
                "POST",
                "/api/v1/transfers/batch".to_string(),
                Some(json!({
                    "hashes": dry_hashes,
                    "action": { "action": action },
                    "dry_run": true
                })),
                None,
                err_verb,
                Box::new(move |dry| {
                    let dry_cnt = dry
                        .get("affected_count")
                        .or_else(|| dry.get("count"))
                        .and_then(Value::as_u64)
                        .map(|n| n as usize);
                    app.danger_confirm.set(Some(transfer_batch_confirm_req(
                        action,
                        hashes,
                        private_count,
                        dry_cnt,
                    )));
                }),
            );
        }),
    );
}

#[inline(never)]
pub fn cmd_palette() -> AnyView {
    let app = expect_context::<AppState>();
    let query = RwSignal::new(String::new());
    let selected = RwSignal::new(0u64);
    let catalog_cache = RwSignal::new(Vec::<Value>::new());
    let transfer_cache = RwSignal::new(Vec::<Value>::new());
    let livetv_channels = RwSignal::new(Vec::<Value>::new());
    let livetv_search_seq = RwSignal::new(0u64);

    Effect::new(move |_| {
        if app.cmd_open.get() {
            query.set(String::new());
            selected.set(0);
            livetv_channels.set(Vec::new());
            if app.auth.get_untracked().is_admin {
                spawn_local(async move {
                    if let Ok(v) = api_get("/api/v1/library").await {
                        catalog_cache.set(arr_field(&v, &["items"]).to_vec());
                    }
                    if let Ok(v) = api_get("/api/v1/transfers").await {
                        transfer_cache.set(arr_field(&v, &["transfers"]).to_vec());
                    }
                });
            }
        }
    });

    // Debounced live channel search when typing in Command Palette
    Effect::new(move |_| {
        let open = app.cmd_open.get();
        let q = query.get().trim().to_string();
        let incog = app.incognito.get();
        let livetv_active = app.module_active("live-tv");
        if !open || !app.auth.get_untracked().is_admin || !livetv_active || q.len() < 2 {
            livetv_channels.set(Vec::new());
            return;
        }
        let seq = livetv_search_seq.get_untracked().wrapping_add(1);
        livetv_search_seq.set(seq);
        let cb = Closure::once(move || {
            if !livetv_active
                || livetv_search_seq.try_get_untracked() != Some(seq)
                || !app.cmd_open.get_untracked()
            {
                return;
            }
            let include_adult = if incog { "false" } else { "true" };
            let url = crate::api::sbuf!(
                "/api/v1/livetv/channels/page?q=",
                url_encode(&q),
                "&limit=8&include_adult=",
                include_adult
            );
            spawn_local(async move {
                if let Ok(v) = api_get(&url).await {
                    if livetv_search_seq.try_get_untracked() == Some(seq) {
                        let _ =
                            livetv_channels.try_set(arr_field(&v, &["items", "channels"]).to_vec());
                    }
                }
            });
        });
        let _ = window().set_timeout_with_callback_and_timeout_and_arguments_0(
            cb.as_ref().unchecked_ref(),
            180,
        );
        cb.forget();
    });

    let entries = move || -> Vec<CmdEntry> {
        let q = query.get().trim().to_ascii_lowercase();
        let is_admin = app.auth.get().is_admin;
        let livetv_compiled = app.is_module_compiled("live-tv");
        let mut all = Vec::new();

        let routes: Vec<(&str, &str, Route)> = if is_admin {
            vec![
                (
                    "Home",
                    "g o · Overview, upcoming releases and service health",
                    Route::Overview,
                ),
                (
                    "Library · TV Series",
                    "g l · Posters, A-Z Wall, Mass Edit",
                    Route::Library(LibraryTab::Tv),
                ),
                (
                    "Library · Movies",
                    "Posters, Collections, Exclusions",
                    Route::Library(LibraryTab::Movies),
                ),
                (
                    "Library · Duplicates & cleanup",
                    "Delete duplicate 1080p, 720p, and same-resolution files grouped by show",
                    Route::Library(LibraryTab::Duplicates),
                ),
                (
                    "Library · Storage & seeding",
                    "Replacement policy, tracker rules, ratio, rare seeds and bonuses",
                    Route::Library(LibraryTab::Storage),
                ),
                (
                    "Library · YouTube & Feeds",
                    "Channels, Playlists, Quick Grab",
                    Route::Library(LibraryTab::Youtube),
                ),
                (
                    "Library · All Media",
                    "TV, Movies, YouTube & Feeds",
                    Route::Library(LibraryTab::All),
                ),
                (
                    "Library · Collections & Overlays",
                    "Smart Collections & Poster Studio",
                    Route::Library(LibraryTab::Collections),
                ),
                (
                    "Calendar",
                    "g c · Month, Week, Agenda, Radar",
                    Route::Library(LibraryTab::Schedule),
                ),
                (
                    "Discover",
                    "g r · Browse and request titles",
                    Route::Requests(RequestsTab::Discover),
                ),
                (
                    "Activity · Requests",
                    "Review requests and track media",
                    Route::Requests(RequestsTab::Requests),
                ),
                (
                    "Activity · Issues",
                    "Playback and subtitle reports",
                    Route::Requests(RequestsTab::Issues),
                ),
                (
                    "Manage · Users & invites",
                    "Accounts and invitations",
                    Route::Requests(RequestsTab::Users),
                ),
                (
                    "Activity · Transfers",
                    "g p · Pipeline, downloads and seeding",
                    Route::Pipeline(PipelineTab::Transfers),
                ),
                (
                    "Activity · Wanted & Subtitles",
                    "Missing, Cutoff, Unreleased, Subtitles",
                    Route::Pipeline(PipelineTab::Wanted),
                ),
                (
                    "Activity · Cross-Seed",
                    "Piece SHA-1 & Season-Pack Matcher",
                    Route::Pipeline(PipelineTab::CrossSeed),
                ),
                (
                    "Activity · History & Blocklist",
                    "Grab History & Blocklist",
                    Route::Pipeline(PipelineTab::History),
                ),
                (
                    "Swarm Globe",
                    "g g · Live 3D/2D Zero-IP Peer Map",
                    Route::Globe,
                ),
                (
                    "Manage · Seeding protection",
                    "g x · Safety Ledger, Prunes, BTN",
                    Route::Ops(OpsTab::Guardian),
                ),
                (
                    "Manage · Automation & IRC",
                    "IRC Monitor, Hygiene, Retention, Alerts",
                    Route::Ops(OpsTab::Automation),
                ),
                (
                    "Manage · Plex Server",
                    "PIN OAuth, Drift Audit, Sessions",
                    Route::Ops(OpsTab::Plex),
                ),
                (
                    "Manage · Live TV Now Playing",
                    "g v · Active broadcasts, viewers, and provider health",
                    Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Dashboard)),
                ),
                (
                    "Manage · Live TV Guide",
                    "Timeline guide, programme details, and auto-matching",
                    Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Guide)),
                ),
                (
                    "Manage · Live TV DVR",
                    "Quick record, scheduled shows, and recurring rules",
                    Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Dvr)),
                ),
                (
                    "Manage · Live TV Channels",
                    "Curated channels, backup stream order, and auto-rules",
                    Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Studio)),
                ),
                (
                    "Manage · Live TV On Demand",
                    "Movies, series episodes, streaming, and library queue",
                    Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Vod)),
                ),
                (
                    "Manage · Live TV Sources & Clients",
                    "Provider setup wizard, profiles, tokens, and tuner URLs",
                    Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Endpoints)),
                ),
                (
                    "Manage · Indexers & Scorer",
                    "g s · Indexer Hub & Scorer Lab",
                    Route::Settings(SettingsTab::Indexers),
                ),
                (
                    "Manage · Profiles & Naming",
                    "Quality, Custom Formats, Naming",
                    Route::Settings(SettingsTab::Profiles),
                ),
                (
                    "Manage · Secrets Vault",
                    "AES-256-GCM Credentials & Passkey Extractor",
                    Route::Settings(SettingsTab::Vault),
                ),
                (
                    "Manage · Setup & Modules",
                    "Setup Guide, Modules & *arr Port",
                    Route::Settings(SettingsTab::Setup),
                ),
                (
                    "Manage · Notifications",
                    "Email, webhooks & alert channels",
                    Route::Settings(SettingsTab::Notifications),
                ),
                (
                    "Manage · Migration",
                    "g t · 4-Step Zero-Config *arr Migration & Rollback",
                    Route::Settings(SettingsTab::Transition),
                ),
                (
                    "Manage · System & MCP",
                    "Compat Config, /mcp & Telemetry",
                    Route::Settings(SettingsTab::System),
                ),
            ]
        } else {
            vec![
                (
                    "Discover Media",
                    "Browse movies & series",
                    Route::Requests(RequestsTab::Discover),
                ),
                (
                    "My Requests",
                    "Track request status",
                    Route::Requests(RequestsTab::Requests),
                ),
                (
                    "Issues",
                    "Report or follow media issues",
                    Route::Requests(RequestsTab::Issues),
                ),
            ]
        };

        for (title, sub, r) in routes {
            if !livetv_compiled && matches!(r, Route::Ops(OpsTab::LiveTv(_))) {
                continue;
            }
            all.push(CmdEntry {
                group: "Workspace",
                title: title.to_string(),
                subtitle: sub.to_string(),
                action: CmdAction::Nav(r),
            });
        }

        if is_admin && app.module_active("swarm") {
            for (title, sub, panel) in [
                ("Mycelium: Open Mycelium", "Private swarm console", ""),
                (
                    "Mycelium: Standing",
                    "Tri-clock freshness, PoS wake margin, cryo-freeze & vouchers",
                    "standing",
                ),
                (
                    "Mycelium: Tree",
                    "Recursive cluster tree & zero-content risk telemetry",
                    "tree",
                ),
                (
                    "Mycelium: Bounties",
                    "Requests & escrow bounties (2-phase dry-run)",
                    "bounties",
                ),
                (
                    "Mycelium: Ingest Policy",
                    "4-wall isolation lock, dry-run batch preview & circuit breaker",
                    "ingest",
                ),
            ] {
                all.push(CmdEntry {
                    group: "Mycelium",
                    title: title.to_string(),
                    subtitle: sub.to_string(),
                    action: CmdAction::SwarmPanel(panel),
                });
            }
        }

        if is_admin {
            all.push(CmdEntry {
                group: "Media",
                title: "Find & Add Show, Movie, YouTube or Podcast".to_string(),
                subtitle: "Search all sources and assign to a Library bucket".to_string(),
                action: CmdAction::FindAdd(String::new()),
            });
            all.push(CmdEntry {
                group: "BT Action",
                title: "Add Torrent / Magnet".to_string(),
                subtitle: "Upload .torrent file or add magnet URI".to_string(),
                action: CmdAction::AddTorrent,
            });
            all.push(CmdEntry {
                group: "BT Action",
                title: "Pause All Transfers".to_string(),
                subtitle: "Pause every active torrent across backends".to_string(),
                action: CmdAction::PauseAllTransfers,
            });
            all.push(CmdEntry {
                group: "BT Action",
                title: "Resume All Transfers".to_string(),
                subtitle: "Resume all paused torrents across backends".to_string(),
                action: CmdAction::ResumeAllTransfers,
            });
            all.push(CmdEntry {
                group: "BT Action",
                title: "Toggle speed limits".to_string(),
                subtitle: "Switch qBittorrent alternative speed limits".to_string(),
                action: CmdAction::ToggleAltSpeed,
            });
            all.push(CmdEntry {
                group: "BT Action",
                title: "qBittorrent Fleet & Preferences".to_string(),
                subtitle: "VPN kill-switch, safe preferences, diagnostics & logs".to_string(),
                action: CmdAction::OpenQbitFleet,
            });
            all.push(CmdEntry {
                group: "BT Action",
                title: "Categories & Tags Manager".to_string(),
                subtitle: "Create, edit, and remove qBittorrent categories & tags".to_string(),
                action: CmdAction::OpenQbitCats,
            });
        }

        all.push(CmdEntry {
            group: "Action",
            title: "Toggle Dark / Light Theme".to_string(),
            subtitle: "Switch color palette".to_string(),
            action: CmdAction::ToggleTheme,
        });
        all.push(CmdEntry {
            group: "Action",
            title: "Toggle Comfortable / Compact Density".to_string(),
            subtitle: "Adjust row height & spacing".to_string(),
            action: CmdAction::ToggleDensity,
        });
        all.push(CmdEntry {
            group: "Action",
            title: "Toggle Incognito Privacy Mask (Shift+I)".to_string(),
            subtitle: "Blur sensitive titles, trackers & usernames".to_string(),
            action: CmdAction::ToggleIncognito,
        });
        for (val, lbl) in [
            ("90", "90%"),
            ("100", "100%"),
            ("110", "110%"),
            ("125", "125%"),
        ] {
            all.push(CmdEntry {
                group: "Action",
                title: crate::api::fmt_pre("UI Scale: ", &(lbl)),
                subtitle: "Adjust global interface scale".to_string(),
                action: CmdAction::SetUiScale(val),
            });
        }

        if !q.is_empty() {
            for item in catalog_cache.get().iter() {
                let t = s_field(item, &["title"]);
                if t.to_ascii_lowercase().contains(&q) {
                    let id = s_field(item, &["id"]).to_string();
                    let kind = s_field(item, &["kind"]);
                    let year = crate::api::i_field(item, &["year"]);
                    all.push(CmdEntry {
                        group: "Library",
                        title: t.to_string(),
                        subtitle: crate::api::sbuf!(kind, " · ", year),
                        action: CmdAction::Detail(id),
                    });
                }
            }
            for tr in transfer_cache.get().iter() {
                let name = s_field(tr, &["name"]);
                let hash = s_field(tr, &["info_hash", "hash"]);
                let tracker = s_field(tr, &["tracker_domain", "tracker_host", "category"]);
                if name.to_ascii_lowercase().contains(&q)
                    || hash.to_ascii_lowercase().contains(&q)
                    || tracker.to_ascii_lowercase().contains(&q)
                {
                    all.push(CmdEntry {
                        group: "Transfer",
                        title: name.to_string(),
                        subtitle: tracker.to_string(),
                        action: CmdAction::TransferInspect(hash.to_string()),
                    });
                }
            }
            if app.module_active("live-tv") {
                let incog = app.incognito.get();
                for ch in livetv_channels.get().iter().take(8) {
                    if incog && b_field(ch, &["is_adult", "adult"]) {
                        continue;
                    }
                    let name = s_field(ch, &["name", "title"]);
                    let id = s_field(ch, &["id"]).to_string();
                    if name.is_empty() || id.is_empty() {
                        continue;
                    }
                    let chno = f_field(ch, &["channel_number", "number"]);
                    let grp = s_field(ch, &["group_name", "group_title"]);
                    let sub = if chno > 0.0 && !grp.is_empty() {
                        crate::api::sbuf!("Ch ", fmt_trimmed2(chno), " · ", grp)
                    } else if chno > 0.0 {
                        crate::api::fmt_wrap("Ch ", &(fmt_trimmed2(chno)), " · Live TV Studio")
                    } else if !grp.is_empty() {
                        crate::api::fmt_suf(&(grp), " · Live TV Studio")
                    } else {
                        "Live TV Channel".to_string()
                    };
                    all.push(CmdEntry {
                        group: "Live TV",
                        title: name.to_string(),
                        subtitle: sub,
                        action: CmdAction::LiveTvChannel(id),
                    });
                }
            }
        }

        let mut out = rank_cmd_entries(all, &q, 23);
        let raw_q = query.get().trim().to_string();
        if is_admin && !raw_q.is_empty() {
            out.push(CmdEntry {
                group: "Find & Add",
                title: crate::api::fmt_wrap("Find & Add \"", &raw_q, "\""),
                subtitle: "Search across TV, Movies, YouTube & Podcasts".to_string(),
                action: CmdAction::FindAdd(raw_q),
            });
        }
        out
    };

    let run_action = move |act: CmdAction| {
        app.cmd_open.set(false);
        match act {
            CmdAction::Nav(r) => app.navigate(r),
            CmdAction::Detail(id) => app.detail_target.set(Some(DetailTarget {
                item_id: id,
                initial_tab: "overview".to_string(),
            })),
            CmdAction::TransferInspect(hash) => {
                app.transfer_focus.set(Some(TransferFocus::Inspect {
                    hash,
                    tab: "general",
                }));
                app.navigate(Route::Pipeline(PipelineTab::Transfers));
            }
            CmdAction::LiveTvChannel(id) => {
                app.livetv_focus_channel.set(Some(id));
                app.navigate(Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Studio)));
            }
            CmdAction::FindAdd(q) => {
                app.open_find_add(q);
            }
            CmdAction::AddTorrent => {
                app.transfer_add_open.set(true);
                app.navigate(Route::Pipeline(PipelineTab::Transfers));
            }
            CmdAction::PauseAllTransfers => {
                spawn_control_all_transfers(app, "pause", "Paused", "Pause all failed");
            }
            CmdAction::ResumeAllTransfers => {
                spawn_control_all_transfers(app, "resume", "Resumed", "Resume all failed");
            }
            CmdAction::ToggleAltSpeed => {
                spawn_req_cb(
                    app,
                    "GET",
                    "/api/v1/transfers/limits".to_string(),
                    None,
                    None,
                    "Failed to read speed limits",
                    Box::new(move |cur| {
                        let next = !b_field(&cur, &["alt_speed_enabled"]);
                        spawn_req_cb(
                            app,
                            "PUT",
                            "/api/v1/transfers/limits".to_string(),
                            Some(json!({ "alt_speed_enabled": next })),
                            None,
                            "Toggle alt speed failed",
                            Box::new(move |_| {
                                app.qbit_alt_speed.set(next);
                                app.toast(
                                    "ok",
                                    if next {
                                        "Speed limits enabled"
                                    } else {
                                        "Speed limits disabled"
                                    },
                                );
                                app.trigger_refresh();
                            }),
                        );
                    }),
                );
            }
            CmdAction::OpenQbitFleet => {
                app.qbit_drawer_open.set(true);
                app.navigate(Route::Pipeline(PipelineTab::Transfers));
            }
            CmdAction::OpenQbitCats => {
                app.qbit_cats_open.set(true);
                app.navigate(Route::Pipeline(PipelineTab::Transfers));
            }
            CmdAction::SwarmPanel(panel) => {
                app.navigate(Route::Pipeline(PipelineTab::Swarm));
                let _ = window().location().set_hash(panel);
            }
            CmdAction::ToggleTheme => app.toggle_theme(),
            CmdAction::ToggleDensity => app.toggle_density(),
            CmdAction::ToggleIncognito => app.toggle_incognito(),
            CmdAction::SetUiScale(s) => app.set_ui_scale(s),
        }
    };

    view! {
        {dom::show_if(
            move || app.cmd_open.get(),
            move || {
                view! {
                    <div class="backdrop" on:click=move |_| app.cmd_open.set(false)>
                        <div
                            class="modal-card narrow"
                            role="dialog"
                            aria-modal="true"
                            aria-label="Command Palette"
                            on:click=move |ev| ev.stop_propagation()
                        >
                            <div class="modal-head p-10-14 ai-c">
                                {dom::icon(IconKind::Search, 16)}
                                <input
                                    type="text"
                                    class="cmd-input sensitive-text"
                                    role="combobox"
                                    aria-expanded="true"
                                    aria-controls="command-list"
                                    aria-label="Search commands"
                                    aria-activedescendant=move || (!entries().is_empty()).then(|| crate::api::fmt_pre("command-", &selected.get()))
                                    placeholder="Jump to workspace, library item, transfer, or action..."
                                    prop:value=move || query.get()
                                    on:input=move |ev| {
                                        query.set(event_target_value(&ev));
                                        selected.set(0);
                                    }
                                    on:keydown=move |ev| {
                                        let list = entries();
                                        match ev.key().as_str() {
                                            "Escape" => {
                                                app.cmd_open.set(false);
                                            }
                                            "ArrowDown" => {
                                                ev.prevent_default();
                                                if !list.is_empty() {
                                                    selected.update(|i| *i = (*i + 1) % (list.len() as u64));
                                                }
                                            }
                                            "ArrowUp" => {
                                                ev.prevent_default();
                                                if !list.is_empty() {
                                                    selected.update(|i| *i = if *i == 0 { (list.len() - 1) as u64 } else { *i - 1 });
                                                }
                                            }
                                            "Enter" => {
                                                ev.prevent_default();
                                                let idx = selected.get_untracked() as usize;
                                                if let Some(item) = list.get(idx) {
                                                    run_action(item.action.clone());
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                />
                                <kbd>"ESC"</kbd>
                            </div>
                            <div id="command-list" role="listbox" aria-label="Commands" class="modal-body cmd-palette-body">
                                {move || {
                                    let list = entries();
                                    let sel = selected.get() as usize;
                                    if list.is_empty() {
                                        return view! { <div class="empty-state">"No matching workspaces, media, or actions."</div> }.into_any();
                                    }
                                    list.into_iter()
                                        .enumerate()
                                        .map(|(idx, item)| {
                                            let cls = if idx == sel { "cmd-item selected" } else { "cmd-item" };
                                            let is_sensitive = matches!(item.group, "Library" | "Transfer" | "Live TV" | "Find & Add");
                                            let title_cls = if is_sensitive { "trunc sensitive-text fw-600 fs-135" } else { "trunc fw-600 fs-135" };
                                            let sub_cls = if is_sensitive { "trunc field-hint sensitive-text" } else { "trunc field-hint" };
                                            let act = item.action.clone();
                                            view! {
                                                <button id=crate::api::fmt_pre("command-", &idx) role="option" aria-selected=(idx == sel).to_string() tabindex="-1" class=cls type="button" on:click=move |_| run_action(act.clone())>
                                                    <div class="mw-0 ta-l">
                                                        <div class=title_cls>{item.title}</div>
                                                        <div class=sub_cls>{item.subtitle}</div>
                                                    </div>
                                                    <span class="badge">{item.group}</span>
                                                </button>
                                            }
                                        })
                                        .collect_view()
                                        .into_any()
                                }}
                            </div>
                        </div>
                    </div>
                }
                .into_any()
            },
        )}
        {dom::show_if(
            move || app.shortcuts_open.get(),
            move || {
                view! {
                    <div class="backdrop" on:click=move |_| app.shortcuts_open.set(false)>
                        <div class="modal-card narrow" role="dialog" aria-modal="true" on:click=move |ev| ev.stop_propagation()>
                            <div class="modal-head">
                                <h3>"Keyboard Shortcuts"</h3>
                                <button class="btn sm ghost" type="button" aria-label="Close keyboard shortcuts" on:click=move |_| app.shortcuts_open.set(false)>
                                    {dom::icon(IconKind::Close, 15)}
                                </button>
                            </div>
                            <div class="modal-body">
                                <div class="table-wrap">
                                    <table>
                                        <tbody>
                                            <tr><td><kbd>"⌘K / Ctrl+K"</kbd></td><td>"Open Command Palette"</td></tr>
                                            <tr><td><kbd>"g o"</kbd></td><td>"Home"</td></tr>
                                            <tr><td><kbd>"g l"</kbd></td><td>"Library (TV Series)"</td></tr>
                                            <tr><td><kbd>"g c"</kbd></td><td>"Calendar"</td></tr>
                                            <tr><td><kbd>"g r"</kbd></td><td>"Discover & Requests"</td></tr>
                                            <tr><td><kbd>"g p"</kbd></td><td>"Activity (Transfers)"</td></tr>
                                            <tr><td><kbd>"g g"</kbd></td><td>"Swarm Globe"</td></tr>
                                            <tr><td><kbd>"g x"</kbd></td><td>"Manage (Seeding protection)"</td></tr>
                                            {dom::show_if(
                                                move || app.is_module_compiled("live-tv"),
                                                || {
                                                    view! { <tr><td><kbd>"g v"</kbd></td><td>"Manage (Live TV Dashboard)"</td></tr> }.into_any()
                                                },
                                            )}
                                            <tr><td><kbd>"g s"</kbd></td><td>"Manage (Indexers & Scorer)"</td></tr>
                                            <tr><td><kbd>"g t"</kbd></td><td>"Manage (Migration)"</td></tr>
                                            <tr><td><kbd>"Shift+I"</kbd></td><td>"Toggle Incognito Screenshot Mask"</td></tr>
                                            <tr><td><kbd>"?"</kbd></td><td>"Toggle Shortcuts Help"</td></tr>
                                        </tbody>
                                    </table>
                                </div>
                            </div>
                        </div>
                    </div>
                }
                .into_any()
            },
        )}
    }
    .into_any()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(group: &'static str, title: &str, subtitle: &str) -> CmdEntry {
        CmdEntry {
            group,
            title: title.to_string(),
            subtitle: subtitle.to_string(),
            action: CmdAction::ToggleTheme,
        }
    }

    #[test]
    fn vault_query_ranks_secrets_vault_ahead_of_subtitle_match() {
        let entries = vec![
            entry(
                "Workspace",
                "Manage · Live TV Sources & Client Endpoints",
                "M3U/Xtream Vault, Profiles, Tokens & HDHR/XC Copy Cards",
            ),
            entry(
                "Workspace",
                "Manage · Secrets Vault",
                "AES-256-GCM Credentials & Passkey Extractor",
            ),
        ];
        let ranked = rank_cmd_entries(entries, "vault", 23);
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].title, "Manage · Secrets Vault");
        assert_eq!(
            ranked[1].title,
            "Manage · Live TV Sources & Client Endpoints"
        );
    }

    #[test]
    fn match_rank_orders_exact_prefix_title_subtitle_group_and_keeps_ties() {
        assert_eq!(cmd_match_rank("Any", "Sub", "Grp", ""), Some(0));
        assert_eq!(cmd_match_rank("Vault", "x", "y", "vault"), Some(0));
        assert_eq!(cmd_match_rank("Manage · Vault", "x", "y", "vault"), Some(0));
        assert_eq!(cmd_match_rank("Vault Lab", "x", "y", "vault"), Some(1));
        assert_eq!(
            cmd_match_rank("Manage · Vaults", "x", "y", "vault"),
            Some(1)
        );
        assert_eq!(
            cmd_match_rank("Manage · Secrets Vault", "x", "y", "vault"),
            Some(2)
        );
        assert_eq!(
            cmd_match_rank("Live TV", "M3U Vault", "y", "vault"),
            Some(3)
        );
        assert_eq!(cmd_match_rank("Item", "Sub", "Vaults", "vault"), Some(4));
        assert_eq!(
            cmd_match_rank("Home", "Overview", "Workspace", "vault"),
            None
        );

        let mut all: Vec<CmdEntry> = (0..25)
            .map(|i| entry("Workspace", &format!("Item {i}"), "contains vault"))
            .collect();
        all.push(entry("Workspace", "Manage · Secrets Vault", "AES"));
        all.push(entry("Workspace", "Manage · Vault", "Exact segment"));
        let ranked = rank_cmd_entries(all, "vault", 23);
        assert_eq!(ranked.len(), 23);
        assert_eq!(ranked[0].title, "Manage · Vault");
        assert_eq!(ranked[1].title, "Manage · Secrets Vault");
        assert_eq!(ranked[2].title, "Item 0");
    }

    #[test]
    fn transfer_batch_confirm_req_covers_pause_and_resume_with_dry_run_count() {
        let hashes = vec!["abc".to_string(), "def".to_string()];
        let resume = transfer_batch_confirm_req("resume", hashes.clone(), 1, Some(2));
        assert_eq!(resume.title, "Resume All Transfers?");
        assert_eq!(resume.subtitle, "2 paused transfer(s) · 1 private tracker");
        assert!(resume.ack_label.is_some());
        assert_eq!(resume.endpoint, "/api/v1/transfers/batch");
        assert_eq!(resume.payload["action"]["action"], json!("resume"));
        assert_eq!(resume.payload["dry_run"], json!(false));

        let pause = transfer_batch_confirm_req("pause", hashes, 0, None);
        assert_eq!(pause.title, "Pause All Transfers?");
        assert_eq!(pause.subtitle, "2 active transfer(s)");
        assert!(pause.ack_label.is_some());
        assert_eq!(pause.payload["action"]["action"], json!("pause"));
        assert_eq!(pause.payload["dry_run"], json!(false));
    }
}
