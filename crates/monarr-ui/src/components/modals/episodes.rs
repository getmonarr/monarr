use super::*;
use crate::components::seasons;
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn matches_panel(app: AppState, ids: &[Value]) -> AnyView {
    let pairs = provider_ids(ids);
    let mut rows = Vec::new();
    let mut conflict = false;
    for (name, values) in pairs {
        conflict |= values.len() > 1;
        for value in values {
            let copy = value.clone();
            rows.push(view! {
                <div class="flex wrap">
                    <strong>{name.clone()}</strong>
                    <span class="mono sensitive-text brk-word">{value}</span>
                    <button type="button" class="btn xs" aria-label=crate::api::fmt_wrap("Copy ", &name, " ID")
                        on:click=move |_| crate::api::copy_to_clipboard(app,copy.clone(),"Catalog number copied")>"Copy"</button>
                </div>
            });
        }
    }
    let empty = rows.is_empty();
    view! {
        {conflict.then(|| view!{<p class="banner warn">"A provider has more than one match. Check Match details before searching."</p>})}
        <details class="card item-matches">
            <summary>"Match details"</summary>
            <div class="stack">
                <p class="field-hint">"Monarr uses these catalog numbers to find metadata and artwork. Check them if a title was matched incorrectly."</p>
                {empty.then_some("No linked catalog numbers.")}
                {rows}
            </div>
        </details>
    }.into_any()
}

pub(super) fn provider_ids(ids: &[Value]) -> BTreeMap<String, BTreeSet<String>> {
    let mut pairs = BTreeMap::<String, BTreeSet<String>>::new();
    for row in ids {
        let provider = s_field(row, &["scheme", "provider", "source"]).trim();
        let label = match provider.to_ascii_lowercase().as_str() {
            "imdb" => "IMDb",
            "tmdb" => "TMDB",
            "tvdb" => "TVDB",
            "tvmaze" => "TVmaze",
            "youtube_channel" | "you_tube_channel" => continue,
            "" => "Other provider",
            _ => provider,
        };
        let value = s_field(row, &["value", "external_id", "id"]).trim();
        if !value.is_empty() {
            pairs
                .entry(label.to_owned())
                .or_default()
                .insert(value.to_owned());
        }
    }
    pairs
}

#[derive(Default, Debug, PartialEq)]
struct Season {
    total: usize,
    available: usize,
    upcoming: usize,
}
impl Season {
    fn summary(&self) -> String {
        if self.total == 0 {
            return "No episode information".into();
        }
        let mut message = crate::api::sbuf!(self.available, " of ", self.total, " available");
        if self.upcoming > 0 {
            message.push_str(&crate::api::fmt_wrap(" · ", &self.upcoming, " upcoming"));
        }
        message
    }
}

fn season(n: &Value) -> Option<i64> {
    opt_i_field(n, &["index_number", "season"])
}

// The catalog uses "special" for both the season and individual numbered entries.
pub(super) fn is_season(n: &Value) -> bool {
    matches!(s_field(n, &["node_kind", "kind"]), "season" | "special")
        && opt_i_field(n, &["secondary_index"]).is_none()
}

pub(super) fn is_episode(n: &Value) -> bool {
    match s_field(n, &["node_kind", "kind"]) {
        "episode" => true,
        "special" => !is_season(n),
        _ => false,
    }
}

pub(super) fn available(node: &Value, covered: bool) -> bool {
    node_status_badge(node, covered).1 == "Available" || s_field(node, &["status"]) == "upgradeable"
}

fn episode_stats(nodes: &[Value], covered: &BTreeSet<&str>, now: f64) -> BTreeMap<i64, Season> {
    let mut by_season = BTreeMap::<i64, Season>::new();
    for n in nodes {
        if !is_episode(n) {
            continue;
        }
        let Some(num) = season(n) else { continue };
        let stats = by_season.entry(num).or_default();
        stats.total += 1;
        if available(n, covered.contains(s_field(n, &["id"]))) {
            stats.available += 1;
        } else if episode_status(n, false, now).1 == "Upcoming" {
            stats.upcoming += 1;
        }
    }
    by_season
}

fn upcoming(n: &Value, now: f64) -> bool {
    let date = s_field(n, &["air_or_release_at", "air_date", "release_date"]);
    !date.is_empty() && js_sys::Date::parse(date) > now
}

fn matches_for_file(file: &Value) -> Vec<(String, String, usize, bool)> {
    let mut matches = BTreeSet::new();
    for m in arr_field(file, &["torrent_matches"]) {
        let hash = s_field(m, &["info_hash"]).trim();
        let client = s_field(m, &["instance_id"]).trim();
        let Some(index) = m
            .get("file_index")
            .and_then(Value::as_u64)
            .and_then(|i| usize::try_from(i).ok())
        else {
            continue;
        };
        if matches!(hash.len(), 40 | 64)
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
            && !client.is_empty()
            && index < usize::MAX
        {
            matches.insert((
                hash.to_owned(),
                client.to_owned(),
                index,
                b_field(m, &["source"]),
            ));
        }
    }
    matches.into_iter().collect()
}

fn link_buttons(app: AppState, file: &Value, actions: &mut Vec<AnyView>) {
    let matches = matches_for_file(file);
    if matches.is_empty() {
        return;
    }
    let single = matches.len() == 1;
    let buttons:Vec<_>=matches.into_iter().map(|(hash,client,index,source)|{
        let explain=if source {"Original download"} else {"Shared file"};
        let title = crate::api::sbuf!(
            explain,
            " · ",
            client,
            " · ",
            &hash[..8],
            "… · file ",
            index + 1
        );
        let tip_sv = StoredValue::new(title.clone());
        let open=RwSignal::new(false);
        let hash=StoredValue::new(hash);
        let client=StoredValue::new(client);
        let target=NodeRef::<leptos::html::Dialog>::new();
        let opener=NodeRef::<leptos::html::Button>::new();
        let close=move || {
            if let Some(dialog)=target.get_untracked() { dialog.close(); }
            open.set(false);
            if let Some(btn)=opener.get_untracked(){let _=btn.focus();}
        };
        let preview=k::show_if(Box::new(move||open.get()), Box::new(move||{
            crate::views::pipeline::inspection::transfer_preview(hash.get_value(),Some(client.get_value()),Some(index))
        }));
        let btn_cls = if single { "btn xs" } else { "btn xs sensitive-text" };
        view!{
            <button type="button" class=btn_cls node_ref=opener title=move || tip_sv.with_value(|t| crate::state::incognito_title(app, t))
                on:click=move |_| {
                    if let Some(dialog)=target.get_untracked() {
                        if dialog.show_modal().is_ok() {open.set(true);}
                    }
                }>{if single {"View torrent".to_owned()} else {title.clone()}}</button>
            <dialog class="episode-inspection" node_ref=target aria-label="Episode torrent"
                on:cancel=move|ev:web_sys::Event|{ev.prevent_default(); close();}
                on:keydown=move|ev|ev.stop_propagation()>
                <div class="flex wrap"><button class="btn sm" type="button" on:click=move |_|close()>"Back to episode"</button><strong class="sensitive-text">{title}</strong></div>
                {preview}
            </dialog>
        }
    }).collect();
    if single {
        actions.push(buttons.into_any());
    } else {
        actions.push(view!{<details><summary>"View torrents"</summary><div class="stack">{buttons}</div></details>}.into_any());
    }
}

// Keep the follow-up scoped to this drawer's data. Only the torrent controls
// subscribe, so a late response cannot reset a file selection or edit form.
pub(super) enum LinkState {
    Looking,
    Retry,
    Ready(BTreeMap<String, Value>),
}

fn follow_links(id: String, state: RwSignal<LinkState>) {
    state.set(LinkState::Looking);
    spawn_local(async move {
        let path = crate::api::fmt_wrap("/api/v1/library/", &url_encode(&id), "/provenance");
        // Poll within the four-second inventory lifetime, even if the first
        // scan takes most of its twelve-second timeout to complete.
        for ms in [350, 750, 1500, 2500, 2500, 2500, 2500, 2500] {
            let delay = js_sys::Promise::new(&mut |resolve, _| {
                let _ = crate::api::window()
                    .set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms);
            });
            let _ = wasm_bindgen_futures::JsFuture::from(delay).await;
            if state.is_disposed() {
                return;
            }
            let Ok(data) = crate::api::api_get(&path).await else {
                continue;
            };
            if data.pointer("/item/id").and_then(Value::as_str) != Some(id.as_str()) {
                break;
            }
            if !b_field(&data, &["torrent_links_pending"]) {
                let mut matches = BTreeMap::new();
                for f in arr_field(&data, &["files"]) {
                    if !arr_field(f, &["torrent_matches"]).is_empty() {
                        matches.insert(s_field(f, &["media_file_id"]).to_string(), f.clone());
                    }
                }
                let _ = state.try_set(LinkState::Ready(matches));
                return;
            }
        }
        let _ = state.try_set(LinkState::Retry);
    });
}

pub(super) fn pending_links(data: &Value) -> Option<RwSignal<LinkState>> {
    let id = data.pointer("/item/id")?.as_str()?;
    if id.is_empty() || !b_field(data, &["torrent_links_pending"]) {
        return None;
    }
    let state = RwSignal::new(LinkState::Looking);
    follow_links(id.to_owned(), state);
    Some(state)
}

#[derive(Clone, Copy, Default)]
pub(super) struct PanelState {
    query: RwSignal<String>,
    season: RwSignal<String>,
    missing: RwSignal<bool>,
    open_seasons: RwSignal<BTreeSet<i64>>,
    folded_matches: RwSignal<BTreeSet<i64>>,
    expanded: RwSignal<Option<String>>,
    busy: RwSignal<Option<String>>,
    applying: RwSignal<bool>,
}

pub(crate) const MONITOR_STRATEGIES: &[(&str, &str)] = &[
    ("all", "All episodes"),
    ("future", "Future episodes"),
    ("missing", "Missing episodes"),
    ("existing", "Existing episodes"),
    ("last_season", "Last season"),
    ("first_season", "First season"),
    ("pilot", "Pilot only"),
    ("recent", "Recent (90 days)"),
    ("monitor_specials", "Monitor specials"),
    ("unmonitor_specials", "Unmonitor specials"),
    ("none", "None"),
];

impl PanelState {
    pub(super) fn new() -> Self {
        let panel = Self::default();
        // Reveal fresh results without changing the user's unfiltered seasons.
        k::effect(Box::new(move || {
            panel.query.track();
            panel.season.track();
            panel.missing.track();
            panel.folded_matches.update(BTreeSet::clear);
        }));
        panel
    }

    pub(super) fn clear(self) {
        self.busy.set(None);
        self.open_seasons.update(BTreeSet::clear);
        self.reset_filters();
    }

    fn reset_filters(self) {
        self.query.set(String::new());
        self.season.set(String::new());
        self.missing.set(false);
        self.expanded.set(None);
    }

    fn controls(
        self,
        seasons: &BTreeMap<i64, Season>,
        has_missing: bool,
        visible: Memo<Option<Matches>>,
    ) -> AnyView {
        let mut controls = Vec::new();
        if seasons.len() > 1 {
            let mut choices = vec![(String::new(), "All seasons".to_owned())];
            for &num in seasons
                .keys()
                .filter(|&&s| s != 0)
                .chain(seasons.keys().filter(|&&s| s == 0))
            {
                choices.push((num.to_string(), seasons::label(num)));
            }
            controls.push(dom::select_ex(
                "",
                "",
                "Season",
                Box::new(move || self.season.get()),
                Box::new(move |s| self.season.set(s)),
                Box::new(move || choices.clone()),
            ));
        }
        controls.push(dom::input_aria(
            "search",
            "sensitive-text",
            "Find by title or S01E01",
            "Find an episode by title or number",
            self.query,
            None,
        ));
        if has_missing || self.missing.get_untracked() {
            controls.push(dom::checkbox_row("check-row", "Missing only", self.missing));
        }
        let all = seasons.keys().copied().collect::<BTreeSet<_>>();
        if !all.is_empty() {
            let scope =
                Memo::new(move |_| visible.with(|hits| SeasonScope::new(&all, hits.as_ref())));
            controls.push(
                view! {
                    <button type="button" class="btn sm ghost"
                        hidden=move || scope.with(|s| s.numbers.is_empty())
                        on:click=move |_| scope.with_untracked(|s| s.toggle(self))>
                        {move || scope.with(|s| match (s.filtered, s.all_open(self)) {
                            (true, true) => "Collapse matches",
                            (true, false) => "Expand matches",
                            (false, true) => "Collapse all",
                            (false, false) => "Expand all",
                        })}
                    </button>
                }
                .into_any(),
            );
        }
        controls.push(dom::show_if(
            move || visible.with(Option::is_some),
            move || {
                let status = dom::span_dyn(
                    "field-hint",
                    Box::new(move || {
                        visible.with(|hits| match hits.as_ref().map(|m| m.rows.len()) {
                            None => String::new(),
                            Some(0) => "No episodes match these filters.".into(),
                            Some(1) => "1 episode matches".into(),
                            Some(n) => crate::api::sbuf!(n, " episodes match"),
                        })
                    }),
                );
                dom::el(
                    "flex wrap",
                    vec![
                        div_role("", "status", vec![status]),
                        dom::btn("btn sm", "Clear filters", move || self.reset_filters()),
                    ],
                )
            },
        ));
        dom::el("episode-filters", controls)
    }

    fn season_pass_bar(self, app: AppState, item_id: String) -> AnyView {
        let strategy = dom::sig_str("");
        let ep = crate::api::fmt_wrap("/api/v1/tv/", &url_encode(&item_id), "/monitor");
        let select = view! {
            <select class="input-sm" aria-label="Episodes to monitor across this series"
                disabled=move || self.applying.get()
                on:change=move |ev| strategy.set(event_target_value(&ev))>
                <option value="">"Choose episodes…"</option>
                {MONITOR_STRATEGIES.iter().map(|&(value, label)| view! {
                    <option value=value>{label}</option>
                }).collect_view()}
            </select>
        }
        .into_any();
        let apply = dom::btn_dyn(
            || "btn sm",
            move || {
                self.applying.get() || self.busy.get().is_some() || strategy.with(String::is_empty)
            },
            move || {
                if self.applying.get() {
                    "Applying…"
                } else {
                    "Apply to series"
                }
                .into()
            },
            move || {
                let selected = strategy.get_untracked();
                if selected.is_empty()
                    || self.applying.get_untracked()
                    || self.busy.get_untracked().is_some()
                {
                    return;
                }
                spawn_req_cb(
                    app,
                    "POST",
                    ep.clone(),
                    Some(json!({ "monitor_type": selected })),
                    Some(self.applying),
                    "Could not update series monitoring",
                    Box::new(move |v| {
                        let mon = i_field(&v, &["monitored_episodes"]);
                        app.toast(
                            "ok",
                            crate::api::sbuf!("Episodes monitored across this series · ", mon),
                        );
                        app.trigger_refresh();
                    }),
                );
            },
        );
        let note = dom::dyn_v(move || {
            let hint = match strategy.get().as_str() {
                "" => "Applies to the whole series, even when the list is filtered.",
                "monitor_specials" | "unmonitor_specials" => "Changes all specials. Regular episode settings stay the same.",
                "none" => "Stops monitoring every episode in this series. Files stay in place.",
                "all" => "Monitors every episode in this series, including specials.",
                "missing" => "Monitors episodes that aren’t marked available, including upcoming ones. Stops monitoring the rest.",
                "recent" => "Monitors the last 90 days, upcoming episodes and undated episodes. Stops monitoring older episodes and specials.",
                "future" => "Monitors upcoming episodes and undated regular episodes. Stops monitoring the rest.",
                _ => "Episodes outside this selection stop being monitored across the series. List filters do not apply.",
            };
            dom::div_s("field-hint", hint)
        });
        dom::details_box(
            "subbox",
            "",
            dom::text("Change monitoring for this series"),
            vec![dom::el("season-pass-bar", vec![select, apply]), note],
        )
    }
}

// Filters reveal matches by default. They have their own collapsed state so clearing
// the filters restores exactly the seasons the user opened while browsing.
#[derive(PartialEq)]
struct SeasonScope {
    filtered: bool,
    numbers: BTreeSet<i64>,
}
impl SeasonScope {
    fn new(all: &BTreeSet<i64>, matches: Option<&Matches>) -> Self {
        Self {
            filtered: matches.is_some(),
            numbers: matches.map_or_else(
                || all.clone(),
                |m| m.seasons.iter().flatten().copied().collect(),
            ),
        }
    }

    fn all_open(&self, panel: PanelState) -> bool {
        if self.filtered {
            panel
                .folded_matches
                .with(|folded| folded.is_disjoint(&self.numbers))
        } else {
            panel.open_seasons.with(|open| self.numbers.is_subset(open))
        }
    }

    fn toggle(&self, panel: PanelState) {
        let collapse = untrack(|| self.all_open(panel));
        if self.filtered {
            panel.folded_matches.set(if collapse {
                self.numbers.clone()
            } else {
                BTreeSet::new()
            });
        } else {
            panel.open_seasons.set(if collapse {
                BTreeSet::new()
            } else {
                self.numbers.clone()
            });
        }
    }
}

struct EpisodeIndex {
    row: usize,
    number: Option<i64>,
    search: String,
    missing: bool,
}

#[derive(Default, PartialEq)]
struct Matches {
    rows: BTreeSet<usize>,
    seasons: BTreeSet<Option<i64>>,
}

// Keep season context and its full counts even when only some children match.
fn matching_rows(
    index: &[EpisodeIndex],
    query: &str,
    selected: &str,
    missing: bool,
) -> Option<Matches> {
    let query = query.trim().to_lowercase();
    let selected = selected.parse::<i64>().ok();
    if query.is_empty() && selected.is_none() && !missing {
        return None;
    }
    let mut matches = Matches::default();
    for ep in index {
        if (!missing || ep.missing)
            && (selected.is_none() || selected == ep.number)
            && ep.search.contains(&query)
        {
            matches.rows.insert(ep.row);
            matches.seasons.insert(ep.number);
        }
    }
    Some(matches)
}

fn episode_status(node: &Value, covered: bool, now: f64) -> (&'static str, &'static str) {
    let badge = node_status_badge(node, covered);
    if matches!(badge.1, "Missing" | "Unmonitored" | "Unknown") && upcoming(node, now) {
        ("info", "Upcoming")
    } else {
        badge
    }
}

fn monitor_button(
    app: AppState,
    item: &Value,
    n: &Value,
    panel: PanelState,
    label: &str,
) -> Option<AnyView> {
    let busy = panel.busy;
    let kind = s_field(n, &["node_kind"]);
    let node = s_field(n, &["id"]);
    if !is_node_monitor_eligible(kind, node) {
        return None;
    }
    let monitored = n.get("monitored").and_then(Value::as_bool)?;
    let group = is_season(n);
    let action = if monitored { "Unmonitor" } else { "Monitor" };
    let aria = if group {
        Some(crate::api::fmt_pre("Monitor ", &label))
    } else {
        is_episode(n).then(|| crate::api::sbuf!(action, " ", label))
    };
    let pressed = group.then(|| monitored.to_string());
    let caption = if group {
        let icon = if monitored {
            IconKind::Eye
        } else {
            IconKind::EyeOff
        };
        vec![
            dom::icon(icon, 16),
            dom::text(if monitored { "Monitored" } else { "Monitor" }),
        ]
        .into_any()
    } else {
        dom::text(action)
    };
    let path = crate::api::sbuf!(
        "/api/v1/library/",
        url_encode(s_field(item, &["id"])),
        "/nodes/",
        url_encode(node)
    );
    let node = node.to_owned();
    let toggle = move |_| {
        if panel.applying.get_untracked() || busy.get_untracked().is_some() {
            return;
        }
        busy.set(Some(node.clone()));
        let pending = node.clone();
        spawn_req_res(
            "PATCH",
            path.clone(),
            Some(json!({"monitored":!monitored})),
            Box::new(move |res| {
                if busy.try_get_untracked().flatten().as_ref() == Some(&pending) {
                    busy.set(None);
                }
                match res {
                    Ok(_) => {
                        app.toast(
                            "ok",
                            match (group, monitored) {
                                (true, true) => "Season monitoring off. Existing episode settings are unchanged.",
                                (true, false) => "Season monitoring on. Existing episode settings are unchanged.",
                                (false, true) => "Monitoring off",
                                (false, false) => "Monitoring on",
                            },
                        );
                        app.trigger_refresh();
                    }
                    Err(e) => app.toast("danger", e.to_string()),
                }
            }),
        );
    };
    Some(
        view! {
            <button type="button" class="btn xs" aria-label=aria aria-pressed=pressed
                title=group.then_some("Changes the season setting only. Existing episode settings are unchanged.")
                disabled=move || panel.applying.get() || busy.get().is_some() on:click=toggle>{caption}</button>
        }
        .into_any(),
    )
}

fn file_actions(
    app: AppState,
    file: &Value,
    links: Option<RwSignal<LinkState>>,
    actions: &mut Vec<AnyView>,
) {
    if let Some(state) = links {
        let original = file.clone();
        actions.push(dom::dyn_v(move || {
            let mut buttons = Vec::new();
            state.with(|status| {
                if let LinkState::Ready(files) = status {
                    if let Some(updated) = files.get(s_field(&original, &["media_file_id"])) {
                        if ["path", "dev", "ino", "size_bytes", "node_ids"]
                            .iter()
                            .all(|key| updated.get(*key) == original.get(*key))
                        {
                            link_buttons(app, updated, &mut buttons);
                        }
                    }
                }
            });
            buttons.into_any()
        }));
    } else {
        link_buttons(app, file, actions);
    }
}

#[derive(Clone, Copy)]
pub(super) struct List {
    pub(super) app: AppState,
    pub(super) item: StoredValue<Value>,
    pub(super) nodes: StoredValue<Vec<Value>>,
    pub(super) files: StoredValue<Vec<Value>>,
    pub(super) panel: PanelState,
    pub(super) can_play: bool,
    pub(super) links: Option<RwSignal<LinkState>>,
}

enum ActionTarget {
    Season,
    Episode,
    PlayableEpisode,
    Other,
}

struct Entry {
    row: usize,
    label: String,
    status: (&'static str, &'static str),
    file: Option<usize>,
    episode: bool,
}

#[derive(Default)]
struct Group {
    label: Option<String>,
    actions: Vec<AnyView>,
    episodes: Vec<Entry>,
}

impl List {
    fn actions(self, n: &Value, label: &str, target: ActionTarget) -> (Vec<AnyView>, AnyView) {
        let Self { app, panel, .. } = self;
        let nid = s_field(n, &["id"]);
        let mut actions: Vec<_> = self
            .item
            .with_value(|item| monitor_button(app, item, n, panel, label))
            .into_iter()
            .collect();
        let mut quick = sk::empty();
        if !nid.is_empty() {
            let node = n.clone();
            let search = move || {
                let target = self.item.with_value(|item| {
                    self.nodes
                        .with_value(|nodes| episode_search_target(item, &node, nodes))
                });
                app.isearch_target.set(Some(target));
            };
            if matches!(target, ActionTarget::Season | ActionTarget::Episode) {
                let hint = crate::api::fmt_pre("Search for ", &label);
                let button = dom::btn_kids(
                    "btn ghost episode-search",
                    hint.clone(),
                    hint,
                    Box::new(search),
                    vec![dom::icon(IconKind::Search, 17)],
                );
                if matches!(target, ActionTarget::Season) {
                    actions.push(button);
                } else {
                    quick = button;
                }
            } else if matches!(target, ActionTarget::PlayableEpisode) {
                actions.push(dom::btn_aria(
                    "btn xs",
                    "Search".into(),
                    crate::api::fmt_pre("Search for ", &label),
                    String::new(),
                    false,
                    search,
                ));
            } else {
                actions.push(dom::btn("btn xs", "Search", search));
            }
        }
        (actions, quick)
    }

    fn entry(self, entry: &Entry, visible: Memo<Option<Matches>>) -> AnyView {
        self.nodes.with_value(|nodes| {
            self.files.with_value(|files| {
                let n = &nodes[entry.row];
                let file = entry.file.map(|i| &files[i]);
                self.render(entry, n, file, visible)
            })
        })
    }

    fn render(
        self,
        entry: &Entry,
        n: &Value,
        file: Option<&Value>,
        visible: Memo<Option<Matches>>,
    ) -> AnyView {
        let Self {
            app, panel, links, ..
        } = self;
        let row = entry.row;
        let label = entry.label.clone();
        let (tone, status) = entry.status;
        let nid = s_field(n, &["id"]);
        let title = s_field(n, &["title"]).trim();
        let date = s_field(n, &["air_or_release_at", "air_date", "release_date"]);
        let date = date.get(..10).unwrap_or(date).to_owned();
        let playable = file.filter(|f| !s_field(f, &["media_file_id"]).is_empty() && self.can_play);
        let target = if playable.is_some() {
            ActionTarget::PlayableEpisode
        } else if entry.episode {
            ActionTarget::Episode
        } else {
            ActionTarget::Other
        };
        let (mut actions, mut quick) = self.actions(n, &label, target);
        let mon = n.get("monitored").and_then(Value::as_bool);
        let monitoring = match mon {
            Some(true) => "Monitored",
            Some(false) => "Unmonitored",
            None => "",
        };
        if entry.episode {
            let mut meta = Vec::new();
            if !date.is_empty() {
                meta.push(date);
            }
            let mut more = Vec::new();
            if let Some(file) = file {
                let quality = s_field(file, &["quality_label"]);
                if !quality.is_empty() {
                    meta.push(quality.to_owned());
                }
                more.push(title_info::file_summary(file));
                file_actions(app, file, links, &mut actions);
            }
            if let Some(file) = playable {
                quick = title_info::play_file(file, crate::api::fmt_pre("Play ", &label));
            }
            if mon == Some(false) && status != "Unmonitored" {
                meta.push(monitoring.to_string());
            }
            more.push(dom::el("flex wrap", actions));
            let key = if nid.is_empty() {
                crate::api::fmt_pre("row-", &row)
            } else {
                nid.to_string()
            };
            let current = key.clone();
            let expanded =
                Memo::new(move |_| panel.expanded.with(|id| id.as_ref() == Some(&current)));
            let toggle = move |_| {
                panel
                    .expanded
                    .set((!expanded.get_untracked()).then(|| key.clone()));
            };
            let title = if title.is_empty() {
                label.to_owned()
            } else {
                title.to_owned()
            };
            view!{
                <div class="episode-row" role="listitem" hidden=move || visible.with(|set|set.as_ref().is_some_and(|s|!s.rows.contains(&row)))>
                    <button class="episode-summary" type="button" aria-expanded=move || expanded.get().to_string() on:click=toggle>
                        {dom::icon(IconKind::ChevronRight,16)}
                        <span class="episode-code mono">{label}</span>
                        <span class="episode-info">
                            <strong class="sensitive-text">{title}</strong>
                            <span class="episode-meta">{meta.join(" · ")}{file.map(verification::file_badge)}</span>
                        </span>
                        {dom::status_badge(tone,status.into())}
                    </button>
                    {quick}
                    <div class="episode-more" hidden=move || !expanded.get()>{more}</div>
                </div>
            }.into_any()
        } else {
            let name = (!title.is_empty()).then(|| sk::sensitive(title.to_owned()));
            view!{
                <div class="item-entry" role="listitem" hidden=move || visible.with(Option::is_some)>
                    <div class="item-entry-label"><strong>{label}</strong>{name}
                        <span class="field-hint">{date}</span>
                    </div>
                    <div class="item-entry-status">
                        {dom::status_badge(tone,status.into())}
                        {(!monitoring.is_empty() && monitoring != status).then(|| view! {
                            <span class="field-hint">{monitoring}</span>
                        })}
                    </div>
                    <div class="flex wrap item-entry-actions">{actions}</div>
                </div>
            }.into_any()
        }
    }

    fn group(
        self,
        number: i64,
        group: Group,
        counts: String,
        visible: Memo<Option<Matches>>,
    ) -> AnyView {
        let panel = self.panel;
        let label = group.label.unwrap_or_else(|| seasons::label(number));
        let disclosure = (!group.episodes.is_empty()).then(|| {
            let expanded = Memo::new(move |_| {
                visible.with(|matches| match matches {
                    Some(hits) => {
                        hits.seasons.contains(&Some(number))
                            && panel.folded_matches.with(|set| !set.contains(&number))
                    }
                    None => panel.open_seasons.with(|set| set.contains(&number)),
                })
            });
            let toggle = Box::new(move || {
                let seasons = if visible.with_untracked(Option::is_some) {
                    panel.folded_matches
                } else {
                    panel.open_seasons
                };
                seasons.update(|set| {
                    if !set.remove(&number) {
                        set.insert(number);
                    }
                });
            });
            let episodes = Box::new(move || {
                let rows = group
                    .episodes
                    .iter()
                    .map(|ep| self.entry(ep, visible))
                    .collect();
                div_role("season-episodes", "list", rows)
            });
            seasons::Disclosure {
                expanded,
                toggle,
                episodes,
            }
        });
        let section = seasons::section(label, counts, group.actions, disclosure);
        view! {
            <div class="season-group" role="listitem" hidden=move || visible.with(|set|set.as_ref().is_some_and(|s| !s.seasons.contains(&Some(number))))>
                {section}
            </div>
        }.into_any()
    }
}

pub(super) fn entries(list: List, covered: &[String]) -> AnyView {
    let List {
        item: item_sv,
        panel,
        links,
        ..
    } = list;
    let item_kind = item_sv.with_value(|item| s_field(item, &["kind"]).to_owned());
    let tv = video_kind(&item_kind) == Some("tv");
    let now = js_sys::Date::now();
    let covered: BTreeSet<&str> = covered.iter().map(String::as_str).collect();
    let mut index = Vec::new();
    let mut ungrouped = Vec::new();
    let mut controls = Vec::new();
    let mut groups = BTreeMap::<(bool, i64), Group>::new();
    let stats = list.nodes.with_value(|nodes| {
        let stats = episode_stats(nodes, &covered, now);
        let mut by_node = BTreeMap::new();
        list.files.with_value(|files| {
            for (i, file) in files.iter().enumerate() {
                for nid in arr_field(file, &["node_ids"])
                    .iter()
                    .filter_map(Value::as_str)
                {
                    by_node
                        .entry(nid.to_owned())
                        .and_modify(|f| *f = None)
                        .or_insert(Some(i));
                }
            }
        });
        for (row, n) in nodes.iter().enumerate() {
            let nid = s_field(n, &["id"]);
            let number = season(n);
            let parent = tv && is_season(n);
            let episode = tv && is_episode(n);
            let label = if parent && number == Some(0) {
                "Specials".to_owned()
            } else {
                format_node_label(&item_kind, n)
            };
            if let Some(num) = number.filter(|_| parent) {
                let group = groups.entry((num == 0, num)).or_default();
                group
                    .actions
                    .extend(list.actions(n, &label, ActionTarget::Season).0);
                group.label = Some(label);
                continue;
            }
            let status = episode_status(n, covered.contains(nid), now);
            let file = if episode && !nid.is_empty() {
                by_node.get(nid).copied().flatten()
            } else {
                None
            };
            let entry = Entry {
                row,
                label,
                status,
                file,
                episode,
            };
            if episode {
                let title = s_field(n, &["title"]).trim();
                index.push(EpisodeIndex {
                    row,
                    number,
                    search: crate::api::sbuf!(entry.label, " ", title).to_lowercase(),
                    missing: status.1 == "Missing",
                });
                // A manual import can supply episodes without a parent node.
                if let Some(num) = number {
                    groups
                        .entry((num == 0, num))
                        .or_default()
                        .episodes
                        .push(entry);
                    continue;
                }
            }
            ungrouped.push(entry);
        }
        for group in groups.values_mut() {
            crate::api::sort_slice_by_key(&mut group.episodes, |ep| {
                i_field(&nodes[ep.row], &["secondary_index"])
            });
        }
        stats
    });
    let has_rows = !index.is_empty();
    let has_missing = index.iter().any(|ep| ep.missing);
    let visible = Memo::new(move |_| {
        matching_rows(
            &index,
            &panel.query.get(),
            &panel.season.get(),
            panel.missing.get(),
        )
    });
    if has_rows {
        if panel.season.with_untracked(|s| {
            !s.is_empty()
                && !s
                    .parse::<i64>()
                    .is_ok_and(|num| stats.len() > 1 && stats.contains_key(&num))
        }) {
            panel.season.set(String::new());
        }
        controls.push(panel.controls(&stats, has_missing, visible));
        if tv {
            let iid = item_sv.with_value(|v| s_field(v, &["id"]).to_owned());
            if !iid.is_empty() {
                controls.push(panel.season_pass_bar(list.app, iid));
            }
        }
    }
    let mut rows: Vec<_> = ungrouped
        .iter()
        .map(|entry| list.entry(entry, visible))
        .collect();
    for ((_, number), group) in groups {
        let counts = stats
            .get(&number)
            .map(Season::summary)
            .unwrap_or_else(|| "No episode information".into());
        rows.push(list.group(number, group, counts, visible));
    }
    let status = links.map(|state| dom::dyn_v(move || state.with(|status| match status {
        LinkState::Looking => view!{<span role="status" class="field-hint">"Checking for matching torrents…"</span>}.into_any(),
        LinkState::Retry => dom::btn("btn sm", "Retry torrent lookup", move || {
            follow_links(item_sv.with_value(|v| s_field(v,&["id"]).to_owned()), state);
        }),
        LinkState::Ready(_) => sk::empty(),
    })));
    if !rows.is_empty() {
        controls.push(div_role("item-entries", "list", rows));
    }
    view! {{status}{controls}}.into_any()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn season_status_uses_all_children_and_separates_specials() {
        let mut nodes: Vec<_> = (0..130)
            .map(|_| json!({"node_kind":"episode","index_number":1,"status":"available"}))
            .collect();
        nodes.push(json!({"node_kind":"season","index_number":1,"status":"wanted"}));
        nodes.push(json!({"node_kind":"special","index_number":0}));
        nodes.push(json!({"node_kind":"special","index_number":0,"secondary_index":2,"status":"available"}));
        nodes.push(json!({"node_kind":"episode","index_number":0,"monitored":false}));
        nodes
            .push(json!({"node_kind":"episode","id":"covered","index_number":2,"status":"wanted"}));
        nodes.push(json!({"node_kind":"episode","index_number":3,"status":"upgradeable","monitored":false}));
        let counts = episode_stats(&nodes, &BTreeSet::from(["covered"]), 0.);
        assert_eq!(counts[&3].summary(), "1 of 1 available");
        let (label, progress) = title_availability(&Value::Null, &nodes, 0);
        assert_eq!(label, "132 of 134 episodes available");
        assert_eq!(progress, Some((132, 134)));
        assert_eq!(counts[&1].summary(), "130 of 130 available");
        assert_eq!(counts[&0].summary(), "1 of 2 available");
        assert_eq!(counts[&2].summary(), "1 of 1 available");
        assert_eq!(Season::default().summary(), "No episode information");
    }
    #[test]
    fn filtered_episodes_preserve_only_matching_seasons() {
        let index = [
            EpisodeIndex {
                row: 0,
                number: Some(1),
                search: "s01e01 pilot".into(),
                missing: false,
            },
            EpisodeIndex {
                row: 2,
                number: Some(2),
                search: "s02e01 the crossing".into(),
                missing: true,
            },
            EpisodeIndex {
                row: 4,
                number: Some(0),
                search: "s00e01 extra".into(),
                missing: true,
            },
        ];
        assert!(matching_rows(&index, " ", "", false).is_none());
        let hits = matching_rows(&index, " E01 ", "2", true).unwrap();
        assert_eq!(hits.rows, BTreeSet::from([2]));
        assert_eq!(hits.seasons, BTreeSet::from([Some(2)]));
        assert!(matching_rows(&index, "Pilot", "", true)
            .unwrap()
            .rows
            .is_empty());
        assert_eq!(
            matching_rows(&index, "EXTRA", "0", false).unwrap().rows,
            BTreeSet::from([4])
        );
    }

    #[test]
    fn collapsing_filtered_seasons_preserves_unfiltered_disclosures() {
        Owner::new().with(|| {
            let panel = PanelState::default();
            let all = BTreeSet::from([0, 1, 2]);
            panel.open_seasons.set(BTreeSet::from([1]));
            let hits = Matches {
                seasons: BTreeSet::from([None, Some(0), Some(2)]),
                ..Matches::default()
            };
            let filtered = SeasonScope::new(&all, Some(&hits));
            filtered.toggle(panel);
            assert_eq!(panel.folded_matches.get_untracked(), BTreeSet::from([0, 2]));
            assert_eq!(panel.open_seasons.get_untracked(), BTreeSet::from([1]));
            panel.folded_matches.update(|set| {
                set.remove(&0);
            });
            filtered.toggle(panel);
            assert!(panel.folded_matches.get_untracked().is_empty());
            assert_eq!(panel.open_seasons.get_untracked(), BTreeSet::from([1]));
            let unfiltered = SeasonScope::new(&all, None);
            unfiltered.toggle(panel);
            assert_eq!(panel.open_seasons.get_untracked(), all);
            unfiltered.toggle(panel);
            assert!(panel.open_seasons.get_untracked().is_empty());
        });
    }

    #[test]
    fn catalog_links_use_scheme_and_deduplicate() {
        let ids = provider_ids(&[
            json!({"scheme":"imdb","value":"tt1"}),
            json!({"scheme":"imdb","value":"tt1"}),
            json!({"scheme":"tvmaze","value":"12"}),
        ]);
        assert_eq!(ids["IMDb"].len(), 1);
        assert!(ids["TVmaze"].contains("12"));
    }
    #[test]
    fn require_an_exact_live_slot_for_navigation() {
        let hash = "a".repeat(40);
        let file = json!({"monarr_verified":true,"source_info_hash":"x","nlink":2,"torrent_matches":[
            {"instance_id":"client","info_hash":hash.clone()},
            {"instance_id":"client","info_hash":"bad","file_index":0},
            {"instance_id":"client","info_hash":hash.clone(),"file_index":0}
        ]});
        assert_eq!(
            matches_for_file(&file),
            vec![(hash, "client".into(), 0, false)]
        );
    }
}
