use super::*;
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
                    <button type="button" class="btn xs" aria-label=format!("Copy {name} ID")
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
        let mut message = format!("{} of {} available", self.available, self.total);
        if self.upcoming > 0 {
            message.push_str(&format!(" · {} upcoming", self.upcoming));
        }
        message
    }
}

fn season(n: &Value) -> Option<i64> {
    opt_i_field(n, &["index_number", "season"])
}

fn episode_stats(nodes: &[Value], covered: &BTreeSet<&str>, now: f64) -> BTreeMap<i64, Season> {
    let mut by_season = BTreeMap::<i64, Season>::new();
    for n in nodes {
        if s_field(n, &["node_kind"]) != "episode" {
            continue;
        }
        let Some(num) = season(n) else { continue };
        let stats = by_season.entry(num).or_default();
        stats.total += 1;
        if node_status_badge(n, covered.contains(s_field(n, &["id"]))).1 == "Available" {
            stats.available += 1;
        } else if upcoming(n, now) {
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
        let title=format!("{explain} · {client} · {}… · file {}", &hash[..8], index+1);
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
        let path = format!("/api/v1/library/{}/provenance", url_encode(&id));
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
                let matches = arr_field(&data, &["files"])
                    .iter()
                    .filter(|f| !arr_field(f, &["torrent_matches"]).is_empty())
                    .map(|f| (s_field(f, &["media_file_id"]).to_string(), f.clone()))
                    .collect();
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

pub(super) fn entries(
    app: AppState,
    item: &Value,
    nodes: &[Value],
    files: &[Value],
    covered: &[String],
    node_mon_busy: RwSignal<Option<String>>,
    links: Option<RwSignal<LinkState>>,
) -> AnyView {
    let tv = matches!(s_field(item, &["kind"]), "tv" | "series" | "show" | "shows");
    let item_kind = s_field(item, &["kind"]);
    let now = js_sys::Date::now();
    let covered: BTreeSet<&str> = covered.iter().map(String::as_str).collect();
    let stats = episode_stats(nodes, &covered, now);
    let mut sequence: Vec<_> = nodes.iter().collect();
    if tv {
        sequence.sort_by_key(|row| {
            let number = season(row).unwrap_or(i64::MAX);
            (
                number == 0,
                number,
                s_field(row, &["node_kind"]) == "episode",
                i_field(row, &["secondary_index"]),
            )
        });
    }
    let mut by_node = BTreeMap::<&str, Option<&Value>>::new();
    for file in files {
        for nid in arr_field(file, &["node_ids"])
            .iter()
            .filter_map(Value::as_str)
        {
            by_node
                .entry(nid)
                .and_modify(|f| *f = None)
                .or_insert(Some(file));
        }
    }
    let item_sv = StoredValue::new(item.clone());
    let nodes_sv = StoredValue::new(nodes.to_vec());
    let rows=sequence.into_iter().map(|n|{
        let nkind=s_field(n,&["node_kind"]);
        let nid=s_field(n,&["id"]);
        let group=tv && matches!(nkind,"season"|"special") && opt_i_field(n,&["secondary_index"]).is_none();
        let ep=tv && nkind=="episode";
        let label=if group && season(n)==Some(0) {"Specials".to_owned()} else {format_node_label(item_kind,n)};
        let mut actions=Vec::new();
        let mon=n.get("monitored").and_then(Value::as_bool);
        if is_node_monitor_eligible(nkind,nid) {
            if let Some(monitored)=mon {
                let id=s_field(item,&["id"]).to_string();
                let node=nid.to_owned();
                actions.push(k::btn_dis(
                    if monitored {"btn xs"} else {"btn xs primary"},
                    if monitored {"Unmonitor"} else {"Monitor"},
                    Box::new(move||node_mon_busy.get().is_some()),"",
                    Box::new(move||{
                        node_mon_busy.set(Some(node.clone()));
                        spawn_req_res("PATCH",format!("/api/v1/library/{}/nodes/{}",url_encode(&id),url_encode(&node)),
                        Some(json!({"monitored":!monitored})), Box::new(move|res|{
                            let _=node_mon_busy.try_set(None);
                            match res {
                                Ok(_)=>{app.toast("ok",if monitored {"Monitoring off"}else{"Monitoring on"});app.trigger_refresh();},
                                Err(e)=>app.toast("danger",e.to_string()),
                            }
                        }));
                    }),
                ));
            }
        }
        if !nid.is_empty() {
            let node=n.clone();
            actions.push(k::btn("btn xs","Search",Box::new(move||{
                let search=item_sv.with_value(|item|nodes_sv.with_value(|nodes|episode_search_target(item,&node,nodes)));
                app.isearch_target.set(Some(search));
            })));
        }
        let mut name=Vec::new();
        let title=s_field(n,&["title"]).trim();
        if !group && !title.is_empty() {name.push(sk::sensitive(title.to_owned()));}
        if ep && !nid.is_empty() {
            if let Some(Some(file))=by_node.get(nid) {
                name.push(verification::file_badge(file));
                if let Some(state) = links {
                    let original = (*file).clone();
                    actions.push(dom::dyn_v(move || {
                        let mut buttons = Vec::new();
                        state.with(|status| {
                            if let LinkState::Ready(files) = status {
                                if let Some(updated) = files.get(s_field(&original, &["media_file_id"])) {
                                    if ["path", "dev", "ino", "size_bytes", "node_ids"].iter()
                                        .all(|key| updated.get(*key) == original.get(*key)) {
                                        link_buttons(app, updated, &mut buttons);
                                    }
                                }
                            }
                        });
                        buttons.into_any()
                    }));
                } else {
                    link_buttons(app, file, &mut actions);
                }
            }
        }
        let date=s_field(n,&["air_or_release_at","air_date","release_date"]);
        let (tone,status)=node_status_badge(n,covered.contains(nid));
        let status=if group {
            let season=season(n).and_then(|s|stats.get(&s));
            let complete=season.is_some_and(|s|s.total>0&&s.available==s.total);
            dom::status_badge(if complete {"ok"}else{"info"},season.map(Season::summary).unwrap_or_else(||"No episode information".into()))
        } else if status!="Available" && upcoming(n,now){
            dom::status_badge("info","Upcoming".into())
        }else{dom::status_badge(tone,status.into())};
        let monitoring=match mon {Some(true)=>"Monitored", Some(false)=>"Unmonitored",None=>""};
        view!{
            <div class:season-heading=group class="item-entry" role="listitem">
                <div class="item-entry-label"><strong>{label}</strong>
                    <div class="flex wrap">{name}</div>
                    <span class="field-hint">{date.get(..10).unwrap_or(date).to_owned()}</span>
                </div>
                <div class="item-entry-status">{status}<span class="field-hint">{monitoring}</span></div>
                <div class="flex wrap item-entry-actions">{actions}</div>
            </div>
        }
    }).collect::<Vec<_>>();
    let status = links.map(|state| dom::dyn_v(move || state.with(|status| match status {
        LinkState::Looking => view!{<span role="status" class="field-hint">"Checking for matching torrents…"</span>}.into_any(),
        LinkState::Retry => dom::btn("btn sm", "Retry torrent lookup", move || {
            follow_links(item_sv.with_value(|v| s_field(v,&["id"]).to_owned()), state);
        }),
        LinkState::Ready(_) => sk::empty(),
    })));
    view! {{status}<div role="list" class="item-entries">{rows}</div>}.into_any()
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
        nodes.push(json!({"node_kind":"episode","index_number":0,"monitored":false}));
        nodes
            .push(json!({"node_kind":"episode","id":"covered","index_number":2,"status":"wanted"}));
        let counts = episode_stats(&nodes, &BTreeSet::from(["covered"]), 0.);
        assert_eq!(counts[&1].summary(), "130 of 130 available");
        assert_eq!(counts[&0].summary(), "0 of 1 available");
        assert_eq!(counts[&2].summary(), "1 of 1 available");
        assert_eq!(Season::default().summary(), "No episode information");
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
