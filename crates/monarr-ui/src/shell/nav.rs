//! The seven workspaces, the tab bar phones get instead, and the one place
//! that says something needs you.
use super::services::Reports;
use super::*;
use crate::views::overview::{open_workspace, vpn_fault_count};

/// The same destinations appear as a single, labelled chooser on narrow screens.
/// A parent such as Manage remains selected throughout its nested sections.
pub(crate) fn section_picker(
    app: AppState,
    name: &'static str,
    items: &[(Route, &'static str)],
) -> AnyView {
    use crate::state::OpsTab;
    let options = items.iter().map(|(route,label)| {
        let path = route.to_path();
        let target = route.clone();
        let label = *label;
        view! {
            <option value=path selected=move || {
                let current = app.route.get();
                match (&target, &current) {
                    (Route::Settings(_), Route::Settings(_)) |
                    (Route::Ops(OpsTab::LiveTv(_)), Route::Ops(OpsTab::LiveTv(_))) if name == "Manage" => true,
                    _ => current == target,
                }
            }>{label}</option>
        }
    }).collect_view();
    view! {
        <label class="section-picker">
            <span>{name}</span>
            <select on:change=move |ev| app.navigate(Route::from_location(&event_target_value(&ev), ""))>
                {options}
            </select>
        </label>
    }.into_any()
}

fn workspaces() -> [(Route, IconKind, &'static str); 7] {
    [
        (Route::Overview, IconKind::Overview, "Home"),
        (
            Route::Requests(RequestsTab::Discover),
            IconKind::Search,
            "Discover",
        ),
        (
            Route::Library(LibraryTab::All),
            IconKind::Library,
            "Library",
        ),
        (
            Route::Library(LibraryTab::Schedule),
            IconKind::Schedule,
            "Calendar",
        ),
        (
            Route::Pipeline(PipelineTab::Transfers),
            IconKind::Pipeline,
            "Activity",
        ),
        (Route::Globe, IconKind::Globe, "Swarm Globe"),
        (
            Route::Settings(SettingsTab::Setup),
            IconKind::Settings,
            "Manage",
        ),
    ]
}

/// Phones keep these in reach. The rest sit behind More.
const TABS: [&str; 4] = ["Home", "Library", "Calendar", "Activity"];

#[inline(never)]
fn link(
    app: AppState,
    class: &'static str,
    (target, kind, label): (Route, IconKind, &'static str),
) -> AnyView {
    let group = target.clone();
    let active = Memo::new(move |_| route_matches_group(&app.route.get(), &group));
    view! {
        <a class=class href=target.to_path()
            aria-current=move || active.get().then_some("page")
            on:click=move |ev| {
                if ev.button() == 0 && !ev.meta_key() && !ev.ctrl_key() && !ev.shift_key() && !ev.alt_key() {
                    ev.prevent_default();
                    app.navigate(target.clone());
                }
            }
        >
            {(class != "nav-link").then(|| dom::icon(kind, 22))}
            <span>{label}</span>
        </a>
    }
    .into_any()
}

pub(super) fn primary(app: AppState) -> AnyView {
    let links = workspaces()
        .into_iter()
        .map(|w| link(app, "nav-link", w))
        .collect::<Vec<_>>();
    view! { <nav class="top-nav" aria-label="Workspaces">{links}</nav> }.into_any()
}

pub(super) fn tab_bar(app: AppState) -> AnyView {
    let links = workspaces()
        .into_iter()
        .filter(|w| TABS.contains(&w.2))
        .map(|w| link(app, "tab-link", w))
        .collect::<Vec<_>>();
    view! {
        <nav class="tab-bar" aria-label="Main tabs">
            {links}
            <button type="button" class="tab-link" aria-haspopup="dialog"
                aria-expanded=move || app.more_open.get().to_string()
                on:click=move |_| app.more_open.update(|open| *open = !*open)>
                {dom::icon(IconKind::Menu, 22)}
                <span>"More"</span>
            </button>
        </nav>
        {dom::show_if(
            move || app.more_open.get(),
            move || {
                let links = workspaces()
                    .into_iter()
                    .filter(|w| !TABS.contains(&w.2))
                    .map(|w| link(app, "more-link", w))
                    .collect();
                popover_shell(app.more_open, "popover-card more-sheet", "More", links)
            },
        )}
    }
    .into_any()
}

/// What the transfer clients last reported. Home, the header and the count of
/// things that need you all read this one answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OfflineClient {
    pub backend: String,
    pub id: String,
    pub total: usize,
    pub blocked: usize,
}

impl OfflineClient {
    pub(crate) fn owns(&self, row: &Value) -> bool {
        s_field(row, &["backend"]) == self.backend
            && s_field(row, &["instance_id"]).eq_ignore_ascii_case(&self.id)
    }
}

// Combine the same observations used by the status drawer. A successful
// qBittorrent snapshot is more current than the general version cache.
fn offline_clients(report: &Value, versions: &[Value], fleet: &[Value]) -> Vec<OfflineClient> {
    if report.get("client_counts").is_none() {
        return Vec::new();
    }
    let mut clients: Vec<OfflineClient> = Vec::new();
    for (probe, backend, specific) in fleet.iter().map(|row| (row, "qbittorrent", true)).chain(
        versions
            .iter()
            .map(|row| (row, s_field(row, &["backend"]), false)),
    ) {
        let id = s_field(probe, &["instance_id"]);
        if id.is_empty() || !matches!(backend, "qbittorrent" | "transmission") {
            continue;
        }
        if backend == "qbittorrent"
            && !specific
            && fleet
                .iter()
                .any(|c| s_field(c, &["instance_id"]).eq_ignore_ascii_case(id))
        {
            continue;
        }
        if probe.get("reachable").and_then(Value::as_bool) != Some(false)
            && probe.pointer("/freshness/state").and_then(Value::as_str) != Some("offline")
        {
            continue;
        }
        if clients
            .iter()
            .any(|c| c.backend == backend && c.id.eq_ignore_ascii_case(id))
        {
            continue;
        }
        let mut client = OfflineClient {
            backend: backend.into(),
            id: id.into(),
            total: 0,
            blocked: 0,
        };
        if let Some(counts) = arr_field(report, &["client_counts"])
            .iter()
            .find(|r| client.owns(r))
        {
            client.total = i_field(counts, &["total"]).max(0) as usize;
            client.blocked = i_field(counts, &["blocked"]).max(0) as usize;
        }
        clients.push(client);
    }
    clients
}

pub(crate) fn ungrouped(blocked: usize, offline: &[OfflineClient]) -> usize {
    offline
        .iter()
        .fold(blocked, |n, c| n.saturating_sub(c.blocked))
}

#[derive(Clone, Copy)]
pub(crate) struct Queue {
    /// `Null` before the first answer. `false` when it could not be read.
    pub report: RwSignal<Value>,
    pub checked: RwSignal<String>,
    pub needs: Memo<usize>,
    pub offline: Memo<Vec<OfflineClient>>,
    again: RwSignal<()>,
}

impl Queue {
    pub(crate) fn provide(app: AppState) {
        let report = RwSignal::new(Value::Null);
        let reports = expect_context::<RwSignal<Reports>>();
        let offline = Memo::new(move |_| {
            let failed = app.qbit_fleet_error.with(Option::is_some);
            report.with(|r| {
                app.status.with(|st| {
                    app.qbit_instances.with(|fleet| {
                        offline_clients(
                            r,
                            arr_field(st, &["clients"]),
                            if failed { &[] } else { fleet },
                        )
                    })
                })
            })
        });
        let needs = Memo::new(move |_| {
            let blocked = report.with(|r| i_field(r, &["blocked"])).max(0) as usize;
            let modules = usize::from(app.module_counts().2 > 0);
            let indexers = usize::from(reports.get().indexers.is_some_and(|i| i.issues > 0));
            let swarm_urgent = reports.get().swarm.map_or(0, |s| s.urgent_count);
            let issues = offline.with(|c| ungrouped(blocked, c) + c.len());
            issues + modules + indexers + swarm_urgent + vpn_fault_count(app)
        });
        let queue = Self {
            report,
            checked: RwSignal::new(String::new()),
            needs,
            offline,
            again: RwSignal::new(()),
        };
        provide_context(queue);
        let read = RwSignal::new(0u64);
        Effect::new(move |_| {
            let _ = app.refresh_tick.get();
            queue.again.track();
            let epoch = read.get_untracked().wrapping_add(1);
            read.set(epoch);
            if !app.has_transfer_client() {
                report.set(Value::Null);
                queue.checked.set(String::new());
                return;
            }
            crate::api::spawn_req_res(
                "GET",
                "/api/v1/transfers?summary=true&attention=true&frames=true".into(),
                None,
                Box::new(move |result| {
                    if read.try_get_untracked() != Some(epoch) {
                        return;
                    }
                    let answer = result.ok().filter(|v| v.get("total").is_some());
                    if let Some(v) = &answer {
                        let rate = |key| v.get(key).and_then(Value::as_u64).unwrap_or_default();
                        let _ = app.dl_rate_bps.try_set(rate("download_rate_bps"));
                        let _ = app.ul_rate_bps.try_set(rate("upload_rate_bps"));
                        let now = js_sys::Date::new_0();
                        let time = format!("{:02}:{:02}", now.get_hours(), now.get_minutes());
                        let _ = queue.checked.try_set(time);
                    }
                    let _ = report.try_set(answer.unwrap_or(Value::Bool(false)));
                }),
            );
        });
        // Nothing else asks again while a page stays open.
        if let Ok(timer) = set_interval_with_handle(
            move || {
                if crate::api::document_is_visible() {
                    queue.refresh();
                }
            },
            std::time::Duration::from_secs(30),
        ) {
            on_cleanup(move || timer.clear());
        }
    }

    /// Ask the clients again, for example after a peer request.
    pub(crate) fn refresh(self) {
        self.again.set(());
    }
}

/// Home says this in words, so the button only shows elsewhere.
pub(super) fn needs_you(app: AppState) -> AnyView {
    let queue = expect_context::<Queue>();
    let shown = Memo::new(move |_| match app.route.get() {
        Route::Overview => 0,
        _ => queue.needs.get(),
    });
    dom::dyn_v(move || match shown.get() {
        0 => dom::empty(),
        n => {
            let alerts = if n == 1 { "alert" } else { "alerts" };
            view! {
                <button type="button" class="needs-you" title="Review alerts on Home"
                    aria-label=format!("{n} {alerts} · Review on Home")
                    on:click=move |_| open_workspace(app, Route::Overview)>
                    {n} <span class="needs-word">{format!(" {alerts}")}</span>
                </button>
            }
            .into_any()
        }
    })
}

#[cfg(test)]
mod client_alerts {
    use super::*;
    #[test]
    fn thirty_affected_transfers_are_one_issue_and_other_clients_stay_visible() {
        let report = json!({"client_counts":[{"backend":"transmission","instance_id":"archive","total":30,"blocked":30},{"backend":"qbittorrent","instance_id":"archive","total":2,"blocked":1}]});
        let status = json!({"backend":"transmission","instance_id":"archive","reachable":false});
        let clients = offline_clients(&report, &[status], &[]);
        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0].total, 30);
        assert_eq!(ungrouped(30, &clients) + clients.len(), 1);
        assert_eq!(ungrouped(31, &clients), 1);
        assert!(!clients[0].owns(&json!({"backend":"qbittorrent","instance_id":"archive"})));
        assert!(offline_clients(&report, &[], &[]).is_empty());
    }
}
