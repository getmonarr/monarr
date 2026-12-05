use crate::api::{api_get, arr_field, s_field};
use crate::components::icons::{Icon, IconKind};
use crate::state::{
    AppState, DetailTarget, LibraryTab, OpsTab, PipelineTab, RequestsTab, Route, SettingsTab,
};
use leptos::prelude::*;
use serde_json::Value;
use wasm_bindgen_futures::spawn_local;

#[derive(Clone)]
struct CmdEntry {
    group: &'static str,
    title: String,
    subtitle: String,
    action: CmdAction,
}

#[derive(Clone)]
enum CmdAction {
    Nav(Route),
    Detail(String),
    ToggleTheme,
    ToggleDensity,
    ToggleIncognito,
}

#[component]
pub fn CmdPalette() -> impl IntoView {
    let app = expect_context::<AppState>();
    let query = RwSignal::new(String::new());
    let selected = RwSignal::new(0usize);
    let catalog_cache = RwSignal::new(Vec::<Value>::new());
    let transfer_cache = RwSignal::new(Vec::<Value>::new());

    Effect::new(move |_| {
        if app.cmd_open.get() {
            query.set(String::new());
            selected.set(0);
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

    let entries = move || -> Vec<CmdEntry> {
        let q = query.get().trim().to_lowercase();
        let is_admin = app.auth.get().is_admin;
        let mut all = Vec::new();

        let routes: Vec<(&str, &str, Route)> = if is_admin {
            vec![
                (
                    "System Overview",
                    "g o · KPIs, Readiness, Event Feed",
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
                    "Schedule & Horizon",
                    "g c · Month, Week, Agenda, Radar",
                    Route::Schedule,
                ),
                (
                    "Discover & Requests",
                    "g r · Browse, Requests, Issues, Users",
                    Route::Requests(RequestsTab::Discover),
                ),
                (
                    "Pipeline · Transfers",
                    "g p · Active Torrents & Native BT Dials",
                    Route::Pipeline(PipelineTab::Transfers),
                ),
                (
                    "Pipeline · Wanted & Subtitles",
                    "Missing, Cutoff, Unreleased, Subtitles",
                    Route::Pipeline(PipelineTab::Wanted),
                ),
                (
                    "Pipeline · Cross-Seed",
                    "Piece SHA-1 & Season-Pack Matcher",
                    Route::Pipeline(PipelineTab::CrossSeed),
                ),
                (
                    "Pipeline · History & Blocklist",
                    "Grab History & Blocklist",
                    Route::Pipeline(PipelineTab::History),
                ),
                (
                    "Swarm Globe",
                    "g g · Live 3D/2D Zero-IP Peer Map",
                    Route::Globe,
                ),
                (
                    "Operations · HnR Guardian & BTN",
                    "g x · Safety Ledger, Prunes, BTN",
                    Route::Ops(OpsTab::Guardian),
                ),
                (
                    "Operations · Automation & IRC",
                    "IRC Monitor, Hygiene, Retention, Alerts",
                    Route::Ops(OpsTab::Automation),
                ),
                (
                    "Operations · Plex Server",
                    "PIN OAuth, Drift Audit, Sessions",
                    Route::Ops(OpsTab::Plex),
                ),
                (
                    "Settings · Indexers & Scorer",
                    "g s · Indexer Hub & Scorer Lab",
                    Route::Settings(SettingsTab::Indexers),
                ),
                (
                    "Settings · Profiles & Naming",
                    "Quality, Custom Formats, Naming",
                    Route::Settings(SettingsTab::Profiles),
                ),
                (
                    "Settings · Secrets Vault",
                    "AES-256-GCM Credentials & Passkey Extractor",
                    Route::Settings(SettingsTab::Vault),
                ),
                (
                    "Settings · Setup & Modules",
                    "Setup Guide, Modules & *arr Port",
                    Route::Settings(SettingsTab::Setup),
                ),
                (
                    "Settings · Transition Studio",
                    "g t · 4-Step Zero-Config *arr Migration & Rollback",
                    Route::Settings(SettingsTab::Transition),
                ),
                (
                    "Settings · System & MCP",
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
            all.push(CmdEntry {
                group: "Workspace",
                title: title.to_string(),
                subtitle: sub.to_string(),
                action: CmdAction::Nav(r),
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

        if !q.is_empty() {
            for item in catalog_cache.get().iter().take(400) {
                let t = s_field(item, &["title"]);
                if t.to_lowercase().contains(&q) {
                    let id = s_field(item, &["id"]).to_string();
                    let kind = s_field(item, &["kind"]);
                    let year = crate::api::i_field(item, &["year"]);
                    all.push(CmdEntry {
                        group: "Library",
                        title: t.to_string(),
                        subtitle: format!("{kind} · {year}"),
                        action: CmdAction::Detail(id),
                    });
                }
            }
            for tr in transfer_cache.get().iter().take(300) {
                let name = s_field(tr, &["name"]);
                if name.to_lowercase().contains(&q) {
                    let tracker = s_field(tr, &["tracker_host", "category"]);
                    all.push(CmdEntry {
                        group: "Transfer",
                        title: name.to_string(),
                        subtitle: tracker.to_string(),
                        action: CmdAction::Nav(Route::Pipeline(PipelineTab::Transfers)),
                    });
                }
            }
        }

        all.into_iter()
            .filter(|e| {
                q.is_empty()
                    || e.title.to_lowercase().contains(&q)
                    || e.subtitle.to_lowercase().contains(&q)
                    || e.group.to_lowercase().contains(&q)
            })
            .take(24)
            .collect()
    };

    let run_action = move |act: CmdAction| {
        app.cmd_open.set(false);
        match act {
            CmdAction::Nav(r) => app.navigate(r),
            CmdAction::Detail(id) => app.detail_target.set(Some(DetailTarget {
                item_id: id,
                initial_tab: "overview".to_string(),
            })),
            CmdAction::ToggleTheme => app.toggle_theme(),
            CmdAction::ToggleDensity => app.toggle_density(),
            CmdAction::ToggleIncognito => app.toggle_incognito(),
        }
    };

    view! {
        <Show when=move || app.cmd_open.get()>
            <div class="backdrop" on:click=move |_| app.cmd_open.set(false)>
                <div
                    class="modal-card narrow"
                    role="dialog"
                    aria-modal="true"
                    aria-label="Command Palette"
                    on:click=move |ev| ev.stop_propagation()
                >
                    <div class="modal-head" style="padding:10px 14px;align-items:center;">
                        <Icon kind=IconKind::Search size=16 />
                        <input
                            type="text"
                            autofocus=true
                            placeholder="Jump to workspace, library item, transfer, or action..."
                            style="flex:1;border:none;background:transparent;box-shadow:none;"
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
                                            selected.update(|i| *i = (*i + 1) % list.len());
                                        }
                                    }
                                    "ArrowUp" => {
                                        ev.prevent_default();
                                        if !list.is_empty() {
                                            selected.update(|i| *i = if *i == 0 { list.len() - 1 } else { *i - 1 });
                                        }
                                    }
                                    "Enter" => {
                                        ev.prevent_default();
                                        let idx = selected.get_untracked();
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
                    <div class="modal-body" style="max-height:420px;gap:4px;padding:10px;">
                        {move || {
                            let list = entries();
                            let sel = selected.get();
                            if list.is_empty() {
                                return view! { <div class="empty-state">"No matching workspaces, media, or actions."</div> }.into_any();
                            }
                            list.into_iter()
                                .enumerate()
                                .map(|(idx, item)| {
                                    let cls = if idx == sel { "cmd-item selected" } else { "cmd-item" };
                                    let act = item.action.clone();
                                    view! {
                                        <button class=cls type="button" on:click=move |_| run_action(act.clone())>
                                            <div style="min-width:0;text-align:left;">
                                                <div class="trunc" style="font-weight:600;font-size:13.5px;">{item.title}</div>
                                                <div class="trunc field-hint">{item.subtitle}</div>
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
        </Show>

        <Show when=move || app.shortcuts_open.get()>
            <div class="backdrop" on:click=move |_| app.shortcuts_open.set(false)>
                <div class="modal-card narrow" role="dialog" aria-modal="true" on:click=move |ev| ev.stop_propagation()>
                    <div class="modal-head">
                        <h3>"Keyboard Shortcuts"</h3>
                        <button class="btn sm ghost" type="button" on:click=move |_| app.shortcuts_open.set(false)>
                            <Icon kind=IconKind::Close size=15 />
                        </button>
                    </div>
                    <div class="modal-body">
                        <div class="table-wrap">
                            <table>
                                <tbody>
                                    <tr><td><kbd>"⌘K / Ctrl+K"</kbd></td><td>"Open Command Palette"</td></tr>
                                    <tr><td><kbd>"g o"</kbd></td><td>"System Overview"</td></tr>
                                    <tr><td><kbd>"g l"</kbd></td><td>"Library (TV Series)"</td></tr>
                                    <tr><td><kbd>"g c"</kbd></td><td>"Release Schedule"</td></tr>
                                    <tr><td><kbd>"g r"</kbd></td><td>"Discover & Requests"</td></tr>
                                    <tr><td><kbd>"g p"</kbd></td><td>"Pipeline (Transfers)"</td></tr>
                                    <tr><td><kbd>"g g"</kbd></td><td>"Swarm Globe"</td></tr>
                                    <tr><td><kbd>"g x"</kbd></td><td>"Operations (HnR Guardian & BTN)"</td></tr>
                                    <tr><td><kbd>"g s"</kbd></td><td>"Settings (Indexers & Scorer)"</td></tr>
                                    <tr><td><kbd>"g t"</kbd></td><td>"Settings (Transition Studio)"</td></tr>
                                    <tr><td><kbd>"Shift+I"</kbd></td><td>"Toggle Incognito Screenshot Mask"</td></tr>
                                    <tr><td><kbd>"?"</kbd></td><td>"Toggle Shortcuts Help"</td></tr>
                                </tbody>
                            </table>
                        </div>
                    </div>
                </div>
            </div>
        </Show>
    }
}
