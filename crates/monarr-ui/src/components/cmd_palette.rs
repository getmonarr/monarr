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

use wasm_bindgen_futures::spawn_local;

#[derive(Clone, PartialEq, Eq)]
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
    } else if q.split_whitespace().count() > 1
        && q.split_whitespace()
            .all(|word| tl.contains(word) || subtitle.to_ascii_lowercase().contains(word))
    {
        Some(5)
    } else {
        None
    }
}

fn rank_cmd_entries(
    all: Vec<CmdEntry>,
    q: &str,
    limit: usize,
    selected: Option<&CmdAction>,
) -> Vec<CmdEntry> {
    let mut ranked: Vec<(u8, CmdEntry)> = all
        .into_iter()
        .filter_map(|e| {
            cmd_match_rank(&e.title, &e.subtitle, e.group, q)
                .or_else(|| {
                    // A transfer can match its hash without printing that hash in the result.
                    match &e.action {
                        CmdAction::TransferInspect(hash)
                            if hash.to_ascii_lowercase().contains(q) =>
                        {
                            Some(3)
                        }
                        _ => None,
                    }
                })
                .map(|r| (r, e))
        })
        .collect();
    crate::api::sort_slice_by_key(&mut ranked, |(r, _)| *r);
    // A late match can push the highlighted command below the result limit.
    // Keep it visible only if it's still available for the current search.
    if let Some(action) = selected.filter(|_| limit > 0 && ranked.len() > limit) {
        if let Some(pos) = ranked.iter().position(|(_, item)| &item.action == action) {
            if pos >= limit {
                ranked.swap(pos, limit - 1);
            }
        }
    }
    ranked.into_iter().map(|(_, e)| e).take(limit).collect()
}

fn selected_index(entries: &[CmdEntry], selected: Option<&CmdAction>) -> Option<usize> {
    match selected {
        Some(action) => entries.iter().position(|item| &item.action == action),
        None => (!entries.is_empty()).then_some(0),
    }
}

#[derive(Clone, PartialEq, Eq)]
enum CmdAction {
    Nav(Route),
    Detail(String),
    TransferInspect(String),
    LiveTvChannel(String),
    FindAdd(String),
    AddTorrent,
    PauseAllTransfers,
    ResumeAllTransfers,
    SpeedControls,
    Help,
    Tool(crate::shell::tools::Tool),
    AddKind(&'static str),
    Module(&'static str),
    Folders,
    Clients,
    Subtitles,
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

fn add_kind(q: &str) -> Option<(&'static str, &'static str, &'static str)> {
    Some(match q {
        "add movie" | "add a movie" | "add film" | "new movie" => {
            ("movie", "Add a movie", "media-movies")
        }
        "add series" | "add a series" | "add show" | "add a show" | "add tv" | "add tv series"
        | "add tv show" => ("tv", "Add a TV series", "media-tv"),
        "add music" | "add album" | "add artist" => ("music", "Add music", "media-music"),
        "add book" | "add a book" => ("book", "Add a book", "media-books"),
        "add audiobook" | "add an audiobook" => ("audiobook", "Add an audiobook", "media-books"),
        "add comic" | "add a comic" => ("comic", "Add a comic", "media-illustrated"),
        "add manga" => ("manga", "Add manga", "media-illustrated"),
        "add youtube" | "add channel" => ("youtube", "Add a YouTube channel", ""),
        "add podcast" | "add a podcast" => ("podcast", "Add a podcast", ""),
        _ => return None,
    })
}

fn private_menu(app: AppState) -> AnyView {
    let close = move || app.cmd_open.set(false);
    let items = quick_tasks()
        .into_iter()
        .filter_map(|item| {
            if let CmdAction::Nav(route) = item.action {
                Some(dom::btn_s("btn", item.title, move || {
                    close();
                    app.navigate(route.clone());
                }))
            } else {
                None
            }
        })
        .collect();
    let head = dom::el2(
        "modal-head",
        dom::strong_s("Go to a page"),
        dom::btn("btn sm", "Close", close),
    );
    let body = dom::el(
        "modal-body stack",
        vec![
            dom::div_s(
                "field-hint",
                "Private mode hides search results and keeps library titles off screen.",
            ),
            dom::el("stack g-6", items),
            dom::btn("btn", "Turn off Private mode and search", move || {
                app.set_incognito(false)
            }),
        ],
    );
    view! {<div class="backdrop" on:click=move |_|close()>
        <div class="modal-card narrow" role="dialog" aria-modal="true" aria-label="Go to a page"
             on:click=move |ev|ev.stop_propagation()>{head}{body}</div>
    </div>}
    .into_any()
}

fn quick_tasks() -> Vec<CmdEntry> {
    [
        (
            "Find & Add",
            "Look up a title or enter it yourself",
            CmdAction::FindAdd(String::new()),
        ),
        (
            "Library",
            "Browse all media and import folders",
            CmdAction::Nav(Route::Library(LibraryTab::All)),
        ),
        (
            "Transfers",
            "Follow downloads and seeding",
            CmdAction::Nav(Route::Pipeline(PipelineTab::Transfers)),
        ),
        (
            "Discover",
            "Browse and request titles",
            CmdAction::Nav(Route::Requests(RequestsTab::Discover)),
        ),
        (
            "Setup & modules",
            "Choose folders, clients and features",
            CmdAction::Nav(Route::Settings(SettingsTab::Setup)),
        ),
        (
            "Help for this page",
            "Tips and keyboard shortcuts",
            CmdAction::Help,
        ),
    ]
    .into_iter()
    .map(|(title, subtitle, action)| CmdEntry {
        group: "Page",
        title: title.into(),
        subtitle: subtitle.into(),
        action,
    })
    .collect()
}

/// The server filters before paging. Replacing the query also invalidates
/// pending requests, including those from an earlier opening of Find.
fn search_page(
    url: String,
    keys: &'static [&'static str],
    target: RwSignal<Vec<Value>>,
    sequence: RwSignal<u64>,
    id: u64,
) {
    spawn_local(async move {
        if let Ok(reply) = api_get(&url).await {
            if sequence.try_get_untracked() == Some(id) {
                let _ = target.try_set(arr_field(&reply, keys).to_vec());
            }
        }
    });
}

#[inline(never)]
pub fn cmd_palette() -> AnyView {
    let app = expect_context::<AppState>();
    let query = RwSignal::new(String::new());
    let selected = RwSignal::new(None::<CmdAction>);
    let catalog_cache = RwSignal::new(Vec::<Value>::new());
    let transfer_cache = RwSignal::new(Vec::<Value>::new());
    let livetv_channels = RwSignal::new(Vec::<Value>::new());
    let seq = dom::sig_u64(0);
    let timer = StoredValue::<Option<TimeoutHandle>>::new(None);
    Effect::new(move |_| {
        let open = app.cmd_open.get();
        if let Some(prev) = timer.get_value() {
            prev.clear();
            timer.set_value(None);
        }
        let id = seq.get_untracked().wrapping_add(1);
        seq.set(id);
        for result in [catalog_cache, transfer_cache, livetv_channels] {
            result.set(Vec::new());
        }
        if !open || app.incognito.get() {
            selected.set(None);
            query.set(String::new());
            return;
        }
        let raw = query.get();
        let q = raw.trim();
        if q.is_empty()
            || !app.auth.get().is_admin
            || app.incognito.get()
            || add_kind(&q.to_ascii_lowercase()).is_some()
        {
            return;
        }
        let channels = app.module_active("live-tv") && q.chars().count() >= 2;
        let transfers = app.has_transfer_client();
        let encoded = url_encode(q);
        let handle = set_timeout_with_handle(
            move || {
                if seq.try_get_untracked() != Some(id)
                    || !app.cmd_open.try_get_untracked().unwrap_or(false)
                {
                    return;
                }
                search_page(
                    crate::api::fmt_pre("/api/v1/library?limit=8&q=", &encoded),
                    &["items"],
                    catalog_cache,
                    seq,
                    id,
                );
                if transfers {
                    search_page(
                        crate::api::fmt_pre("/api/v1/transfers?limit=8&q=", &encoded),
                        &["transfers", "items"],
                        transfer_cache,
                        seq,
                        id,
                    );
                }
                if channels {
                    search_page(
                        crate::api::fmt_pre(
                            "/api/v1/livetv/channels/page?limit=8&include_adult=false&q=",
                            &encoded,
                        ),
                        &["items", "channels"],
                        livetv_channels,
                        seq,
                        id,
                    );
                }
            },
            std::time::Duration::from_millis(200),
        );
        timer.set_value(handle.ok());
    });
    on_cleanup(move || {
        if let Some(t) = timer.get_value() {
            t.clear();
        }
    });
    let results = Memo::new(move |_| -> Vec<CmdEntry> {
        let q = query.with(|s| s.trim().to_ascii_lowercase());
        let is_admin = app.auth.get().is_admin;
        if q.is_empty() && is_admin {
            return quick_tasks();
        }
        if is_admin {
            if let Some((source, title, module)) = add_kind(&q) {
                let enabled = module.is_empty() || app.module_active(module);
                return vec![CmdEntry {
                    group: "Task",
                    title: title.into(),
                    subtitle: if !enabled {
                        "Enable this media type in Setup"
                    } else if matches!(source, "tv" | "movie" | "youtube" | "podcast") {
                        "Open Find & Add with this source selected"
                    } else {
                        "Enter details in Find & Add"
                    }
                    .into(),
                    action: if enabled {
                        CmdAction::AddKind(source)
                    } else {
                        CmdAction::Module(module)
                    },
                }];
            }
        }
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
                    "Browse series, seasons and episodes",
                    Route::Library(LibraryTab::Tv),
                ),
                (
                    "Library · Movies",
                    "Browse movies and manage downloads",
                    Route::Library(LibraryTab::Movies),
                ),
                (
                    "Library · Duplicates & cleanup",
                    "Compare copies and review what to keep before deleting",
                    Route::Library(LibraryTab::Duplicates),
                ),
                (
                    "Library · Storage & seeding",
                    "See what uses space and why files are protected",
                    Route::Library(LibraryTab::Storage),
                ),
                (
                    "Library · YouTube & Feeds",
                    "Follow a channel, playlist or podcast",
                    Route::Library(LibraryTab::Youtube),
                ),
                (
                    "Library · All Media",
                    "g l · Browse your library, import folders or edit titles",
                    Route::Library(LibraryTab::All),
                ),
                (
                    "Library · Collections & Overlays",
                    "Group titles and add labels to posters",
                    Route::Library(LibraryTab::Collections),
                ),
                (
                    "Calendar",
                    "g c · See release dates and upcoming premieres",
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
                    "g p · Track downloads and sharing",
                    Route::Pipeline(PipelineTab::Transfers),
                ),
                (
                    "Activity · Wanted & Subtitles",
                    "Find missing releases, upgrades and subtitles",
                    Route::Pipeline(PipelineTab::Wanted),
                ),
                (
                    "Activity · Cross-Seed",
                    "Check whether existing files can seed another torrent",
                    Route::Pipeline(PipelineTab::CrossSeed),
                ),
                (
                    "Activity · History & Blocklist",
                    "Review past downloads and blocked releases",
                    Route::Pipeline(PipelineTab::History),
                ),
                (
                    "Swarm Globe",
                    "g g · See where transfer connections are located",
                    Route::Globe,
                ),
                (
                    "Manage · Seeding protection",
                    "g x · Check sharing obligations before removing transfers",
                    Route::Ops(OpsTab::Guardian),
                ),
                (
                    "Manage · Automation & IRC",
                    "Watch release announcements and manage scheduled work",
                    Route::Ops(OpsTab::Automation),
                ),
                (
                    "Manage · Plex Server",
                    "Connect Plex and check who is watching",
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
                    "Manage · Search sources",
                    "Manage indexers and compare release scores",
                    Route::Settings(SettingsTab::Indexers),
                ),
                (
                    "Manage · Media preferences",
                    "Quality profiles, naming, formats and subtitles",
                    Route::Settings(SettingsTab::Profiles),
                ),
                (
                    "Manage · Secrets Vault",
                    "Store passwords and API keys",
                    Route::Settings(SettingsTab::Vault),
                ),
                (
                    "Settings · Setup & modules",
                    "g s · Check folders, connect download clients and manage modules",
                    Route::Settings(SettingsTab::Setup),
                ),
                (
                    "Manage · Notifications",
                    "Email, webhooks & alert channels",
                    Route::Settings(SettingsTab::Notifications),
                ),
                (
                    "Manage · Migration",
                    "Move from other apps or restore a snapshot",
                    Route::Settings(SettingsTab::Transition),
                ),
                (
                    "Manage · System & MCP",
                    "Server settings, diagnostics and assistant connections",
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
                group: "Page",
                title: title.to_string(),
                subtitle: sub
                    .split_once(" · ")
                    .filter(|(prefix, _)| prefix.starts_with("g "))
                    .map_or(sub, |(_, rest)| rest)
                    .to_owned(),
                action: CmdAction::Nav(r),
            });
        }

        if is_admin && app.module_active("swarm") {
            for (title, sub, panel) in [
                ("Mycelium", "Private sharing between Monarr servers", ""),
                ("Mycelium · Standing", "Clocks, cryo & vouchers", "standing"),
                ("Mycelium · Tree", "Cluster tree & risk", "tree"),
                ("Mycelium · Bounties", "Requests & escrow", "bounties"),
                (
                    "Mycelium · Import policy",
                    "Review sharing requirements and import checks",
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
            for tool in crate::shell::tools::TOOLS {
                if tool.enabled(app) {
                    all.push(CmdEntry {
                        group: "Tool",
                        title: tool.label.into(),
                        subtitle: tool.detail.into(),
                        action: CmdAction::Tool(tool),
                    });
                }
            }
            for (title, sub, action) in [
                (
                    "Find & Add",
                    "Add media to your library",
                    CmdAction::FindAdd(String::new()),
                ),
                (
                    "Add a media folder",
                    "Set up library folders and paths",
                    CmdAction::Folders,
                ),
                (
                    "Connect a download client",
                    "Set up qBittorrent or Transmission",
                    CmdAction::Clients,
                ),
                (
                    "Subtitle settings",
                    "Choose languages and providers",
                    CmdAction::Subtitles,
                ),
                (
                    "Help for this page",
                    "Read instructions and keyboard shortcuts",
                    CmdAction::Help,
                ),
            ] {
                all.push(CmdEntry {
                    group: "Task",
                    title: title.into(),
                    subtitle: sub.into(),
                    action,
                });
            }
            if app.module_active("bt-external") {
                let has_qbit = app.qbit_instances.with(|v| !v.is_empty());
                for (title, sub, action) in [
                    (
                        "Add torrent or magnet link",
                        "Upload a torrent file or paste a link",
                        CmdAction::AddTorrent,
                    ),
                    (
                        "Pause all transfers",
                        "Review active torrents before pausing",
                        CmdAction::PauseAllTransfers,
                    ),
                    (
                        "Resume all transfers",
                        "Review paused torrents before resuming",
                        CmdAction::ResumeAllTransfers,
                    ),
                    (
                        "Transfer speed limits",
                        "Choose a client and adjust limits",
                        CmdAction::SpeedControls,
                    ),
                    (
                        "qBittorrent settings",
                        "Connections, VPN, preferences and logs",
                        CmdAction::OpenQbitFleet,
                    ),
                    (
                        "qBittorrent categories and tags",
                        "Organize transfers",
                        CmdAction::OpenQbitCats,
                    ),
                ] {
                    if !has_qbit
                        && matches!(action, CmdAction::OpenQbitFleet | CmdAction::OpenQbitCats)
                    {
                        continue;
                    }
                    all.push(CmdEntry {
                        group: "Task",
                        title: title.into(),
                        subtitle: sub.into(),
                        action,
                    });
                }
            }
        }
        all.push(CmdEntry {
            group: "Action",
            title: if app.theme.get() == "dark" {
                "Switch to light theme"
            } else {
                "Switch to dark theme"
            }
            .to_string(),
            subtitle: "Switch color palette".to_string(),
            action: CmdAction::ToggleTheme,
        });
        all.push(CmdEntry {
            group: "Action",
            title: if app.density.get() == "comfortable" {
                "Use compact spacing"
            } else {
                "Use comfortable spacing"
            }
            .to_string(),
            subtitle: "Adjust row height & spacing".to_string(),
            action: CmdAction::ToggleDensity,
        });
        all.push(CmdEntry {
            group: "Action",
            title: if app.incognito.get() {
                "Turn off Private mode"
            } else {
                "Turn on Private mode"
            }
            .to_string(),
            subtitle: "Shift+I · Hide sensitive details and turn off copying".to_string(),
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

        if !q.is_empty() && !app.incognito.get() {
            for item in catalog_cache.get().iter() {
                let t = s_field(item, &["title"]);
                if t.to_ascii_lowercase().contains(&q) {
                    let id = s_field(item, &["id"]).to_string();
                    let kind = s_field(item, &["kind"]);
                    let year = crate::api::i_field(item, &["year"]);
                    all.push(CmdEntry {
                        group: "Library",
                        title: t.to_string(),
                        subtitle: if year > 0 {
                            crate::api::sbuf!(kind, " · ", year)
                        } else {
                            kind.to_string()
                        },
                        action: CmdAction::Detail(id),
                    });
                }
            }
            for tr in transfer_cache.get().iter() {
                let name = s_field(tr, &["name"]);
                let hash = s_field(tr, &["info_hash", "hash"]);
                let tracker = s_field(tr, &["tracker_domain", "tracker_host", "category"]);
                if !hash.is_empty()
                    && !all.iter().any(
                        |entry| matches!(&entry.action, CmdAction::TransferInspect(h) if h == hash),
                    )
                    && (name.to_ascii_lowercase().contains(&q)
                        || hash.to_ascii_lowercase().contains(&q)
                        || tracker.to_ascii_lowercase().contains(&q))
                {
                    all.push(CmdEntry {
                        group: "Transfer",
                        title: if name.is_empty() {
                            "Unnamed transfer".into()
                        } else {
                            name.to_string()
                        },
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

        // Arrow presses move within the current list. Only a change to the
        // search or its sources should rebuild the ranking.
        let mut out = selected.with_untracked(|s| rank_cmd_entries(all, &q, 14, s.as_ref()));
        let raw_q = query.get().trim().to_string();
        if is_admin && !raw_q.is_empty() && !app.incognito.get() {
            out.push(CmdEntry {
                group: "Find & Add",
                title: crate::api::fmt_wrap("Find & Add \"", &raw_q, "\""),
                subtitle: "Search for this title outside your library".to_string(),
                action: CmdAction::FindAdd(raw_q),
            });
        }
        out
    });
    let active = Memo::new(move |_| {
        results.with(|list| selected.with(|s| selected_index(list, s.as_ref())))
    });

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
            CmdAction::SpeedControls => app.speed_popover_open.set(true),
            CmdAction::Help => app.help_ctx.set(Some(app.route.get_untracked())),
            CmdAction::Module(key) => app.open_modules(key),
            CmdAction::Tool(tool) => tool.open(app),
            CmdAction::AddKind(source) => {
                app.find_add_open.set(Some(crate::state::FindAddTarget {
                    query: String::new(),
                    source,
                }))
            }
            CmdAction::Folders => app.open_setup(crate::state::SetupTarget::Folders),
            CmdAction::Clients => app.open_setup(crate::state::SetupTarget::Connections),
            CmdAction::Subtitles => app.open_profiles("subtitles"),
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
                if app.incognito.get(){return private_menu(app);}
                view! {
                    <div class="backdrop" on:click=move |_| app.cmd_open.set(false)>
                        <div
                            class="modal-card narrow cmd-palette"
                            role="dialog"
                            aria-modal="true"
                            aria-label="Find"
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
                                    aria-label="Search commands" aria-autocomplete="list" autocomplete="off"
                                    aria-activedescendant=move || active.get().map(|index| crate::api::fmt_pre("command-", &index))
                                    placeholder="Find a page, task or title"
                                    prop:value=move || query.get()
                                    on:input=move |ev| {
                                        query.set(event_target_value(&ev));
                                        selected.set(None);
                                    }
                                    on:keydown=move |ev| {
                                        if ev.is_composing(){return;}
                                        match ev.key().as_str() {
                                            "Escape" => {
                                                app.cmd_open.set(false);
                                            }
                                            "ArrowDown" | "ArrowUp" => {
                                                ev.prevent_default();
                                                let current = active.get_untracked();
                                                let next = results.with_untracked(|list| {
                                                    let last = list.len().checked_sub(1)?;
                                                    let index = if ev.key() == "ArrowUp" {
                                                        current.unwrap_or(0).checked_sub(1).unwrap_or(last)
                                                    } else {
                                                        current.map_or(0, |i| (i + 1) % list.len())
                                                    };
                                                    list.get(index).map(|item| item.action.clone())
                                                });
                                                selected.set(next);
                                            }
                                            "Enter" => {
                                                ev.prevent_default();
                                                let action = active.get_untracked().and_then(|index| {
                                                    results.with_untracked(|list| list.get(index).map(|item| item.action.clone()))
                                                });
                                                if let Some(action) = action {
                                                    run_action(action);
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                />
                                <button class="btn sm ghost" type="button" aria-label="Close search" on:click=move |_|app.cmd_open.set(false)>"Close"</button>
                            </div>
                            {dom::show_if(
                                move || active.get().is_none() && selected.with(Option::is_some) && !results.with(Vec::is_empty),
                                || view! { <p class="field-hint" role="status">"That result is unavailable. Use the arrow keys to choose another."</p> }.into_any(),
                            )}
                            <div id="command-list" role="listbox" aria-label="Search results" class="modal-body cmd-palette-body">
                                {move || {
                                    let list = results.get();
                                    let sel = active.get();
                                    if list.is_empty() {
                                        return view! { <div class="empty-state">"No matches. Try another word."</div> }.into_any();
                                    }
                                    list.into_iter()
                                        .enumerate()
                                        .map(|(idx, item)| {
                                            let highlighted = Some(idx) == sel;
                                            let cls = if highlighted { "cmd-item selected" } else { "cmd-item" };
                                            let is_sensitive = matches!(item.group, "Library" | "Transfer" | "Live TV" | "Find & Add");
                                            let title_cls = if is_sensitive { "sensitive-text fw-600 fs-135" } else { "fw-600 fs-135" };
                                            let sub_cls = if is_sensitive { "field-hint sensitive-text" } else { "field-hint" };
                                                    let badge=if matches!(item.group,"Library"|"Transfer"|"Live TV"){dom::span_s("badge",item.group)}else{dom::empty()};
                                            let act = item.action.clone();
                                            view! {
                                                <button id=crate::api::fmt_pre("command-", &idx) role="option" aria-selected=highlighted.to_string() tabindex="-1" class=cls type="button" on:click=move |_| run_action(act.clone())>
                                                    <div class="mw-0 ta-l">
                                                        <div class=title_cls>{item.title}</div>
                                                        <div class=sub_cls>{item.subtitle}</div>
                                                    </div>
                                                    {badge}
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
                        <div id="keyboard-shortcuts" class="modal-card narrow" role="dialog" aria-modal="true" on:click=move |ev| ev.stop_propagation()>
                            <div class="modal-head">
                                <h3>"Keyboard shortcuts"</h3>
                                <button class="btn sm ghost" type="button" aria-label="Close keyboard shortcuts" on:click=move |_| app.shortcuts_open.set(false)>
                                    {dom::icon(IconKind::Close, 15)}
                                </button>
                            </div>
                            <div class="modal-body">
                                    <p class="field-hint">"Press G, then the second letter within one second. These shortcuts work outside text fields."</p>
                                    <div class="table-wrap">
                                    <table>
                                        <tbody>
                                            <tr><td><kbd>"⌘K / Ctrl+K"</kbd></td><td>"Open Find"</td></tr>
                                            <tr><td><kbd>"Esc"</kbd></td><td>"Close the current dialog"</td></tr>
                                            <tr><td><kbd>"g o"</kbd></td><td>"Home"</td></tr>
                                            <tr><td><kbd>"g l"</kbd></td><td>"Library (All media)"</td></tr>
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
                                            <tr><td><kbd>"g s"</kbd></td><td>"Manage (Setup & modules)"</td></tr>
                                            <tr><td><kbd>"g t"</kbd></td><td>"Manage (Migration)"</td></tr>
                                            <tr><td><kbd>"Shift+I"</kbd></td><td>"Toggle Private mode"</td></tr>
                                            <tr><td><kbd>"?"</kbd></td><td>"Show or hide this list"</td></tr>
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
    fn find_starts_short_and_distinguishes_tasks_from_titles() {
        assert_eq!(quick_tasks().len(), 6);
        assert_eq!(add_kind("add movie").unwrap().0, "movie");
        assert_eq!(add_kind("add a show").unwrap().0, "tv");
        assert_eq!(add_kind("add album").unwrap().0, "music");
        assert!(add_kind("a movie about birds").is_none());
        assert!(cmd_match_rank(
            "Subtitle settings",
            "Choose languages",
            "Task",
            "settings subtitle"
        )
        .is_some());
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
        let ranked = rank_cmd_entries(entries, "vault", 23, None);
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
        let ranked = rank_cmd_entries(all, "vault", 23, None);
        assert_eq!(ranked.len(), 23);
        assert_eq!(ranked[0].title, "Manage · Vault");
        assert_eq!(ranked[1].title, "Manage · Secrets Vault");
        assert_eq!(ranked[2].title, "Item 0");
    }

    #[test]
    fn late_matches_preserve_the_chosen_command_without_selecting_a_replacement() {
        let choice = CmdAction::Tool(crate::shell::tools::TOOLS[0]);
        let mut tool = entry("Tool", "Watchlist and requests", "");
        tool.action = choice.clone();
        let mut titles = vec![
            entry("Library", "Watchlist", ""),
            entry("Transfer", "Watchlist", ""),
        ];
        let mut all = titles.clone();
        all.push(tool);
        let results = rank_cmd_entries(all, "watchlist", 2, Some(&choice));
        assert_eq!(results.len(), 2);
        assert_eq!(selected_index(&results, Some(&choice)), Some(1));
        assert_eq!(selected_index(&results, None), Some(0));
        titles.truncate(1);
        assert_eq!(selected_index(&titles, Some(&choice)), None);
        assert_eq!(selected_index(&[], None), None);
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
