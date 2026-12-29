use super::*;
use crate::state::{ISearchTarget, TransferRemoveTarget, YouTubeTarget};
use crate::views::pipeline::inspection::{valid_hash, Inspector, PeerRequests, Request};

fn search_target_from_attention(row: &Value, display_title: &str) -> Option<ISearchTarget> {
    let item_id = s_field(row, &["item_id"]).trim();
    if item_id.is_empty() {
        return None;
    }
    let kind = s_field(row, &["item_kind"]);
    let node_id = row
        .get("search_node_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let is_episode = s_field(row, &["search_node_kind"]) == "episode";
    let title = if display_title.trim().is_empty() {
        s_field(row, &["title"]).to_string()
    } else {
        display_title.to_string()
    };
    Some(ISearchTarget {
        prefer_youtube: false,
        youtube_target: YouTubeTarget::for_item(kind, is_episode),
        special_episode: b_field(row, &["special_episode"]),
        item_id: item_id.to_owned(),
        title,
        query: String::new(),
        node_id,
    })
}

fn remove_target_from_attention(row: &Value, display_title: &str) -> Option<TransferRemoveTarget> {
    let hash = s_field(row, &["info_hash"]).trim().to_string();
    if !valid_hash(&hash) || s_field(row, &["backend"]) == "usenet" {
        return None;
    }
    let raw_name = s_field(row, &["name"]).trim();
    let label = if !raw_name.is_empty() {
        raw_name.to_string()
    } else if !display_title.trim().is_empty() {
        display_title.to_string()
    } else {
        hash.clone()
    };
    Some(TransferRemoveTarget {
        hashes: vec![hash],
        label,
        is_private: b_field(row, &["is_private"]),
        tracker: s_field(row, &["tracker_domain"]).to_string(),
    })
}

fn titled_btn(
    class: &'static str,
    label: &'static str,
    title: &'static str,
    on_click: impl Fn() + 'static,
) -> AnyView {
    view! {
        <button class=class type="button" title=title on:click=move |_| on_click()>{label}</button>
    }
    .into_any()
}

#[derive(Clone, Copy)]
struct Guidance {
    hint: &'static str,
    label: &'static str,
    tab: &'static str,
    ask_tracker: bool,
}

fn guidance(row: &Value) -> Guidance {
    let backend = s_field(row, &["backend"]);
    if backend == "usenet" {
        return Guidance {
            hint: "Check the Usenet job history and provider status.",
            label: "Review job",
            tab: "general",
            ask_tracker: false,
        };
    }
    if b_field(row, &["missing_files"]) {
        return Guidance {
            hint: "Files are missing. Restore them to the save folder, then recheck.",
            label: "Show save folder",
            tab: "general",
            ask_tracker: false,
        };
    }
    if b_field(row, &["tracker_error"]) {
        return Guidance {
            hint: "A tracker reported an error.",
            label: "View trackers",
            tab: "trackers",
            ask_tracker: false,
        };
    }
    if s_field(row, &["state"]) != "Stalled" {
        return Guidance {
            hint: "Check the download client and save folder.",
            label: "Diagnose error",
            tab: "general",
            ask_tracker: false,
        };
    }
    let seeds = row.get("num_seeds").and_then(Value::as_u64);
    let peers = row.get("num_leechs").and_then(Value::as_u64);
    let (hint, label, tab) = match (seeds, peers) {
        (Some(0), Some(0)) => ("No peers are connected.", "View trackers", "trackers"),
        (Some(0), _) => ("No seeders are connected.", "View peers", "peers"),
        (Some(1..), _) | (_, Some(1..)) => (
            "Peers are connected, but no data is arriving.",
            "View peers",
            "peers",
        ),
        _ => ("No data is arriving.", "View peers", "peers"),
    };
    let (label, tab) = if backend == "transmission" {
        ("View trackers", "trackers")
    } else {
        (label, tab)
    };
    Guidance {
        hint,
        label,
        tab,
        ask_tracker: matches!(backend, "qbittorrent" | "transmission"),
    }
}

pub(super) fn offline_card(app: AppState, client: crate::shell::nav::OfflineClient) -> AnyView {
    let kind = if client.backend == "transmission" {
        "Transmission"
    } else {
        "qBittorrent"
    };
    let label = if app.incognito.get() || client.id.eq_ignore_ascii_case(kind) {
        format!("{kind} is offline")
    } else {
        format!("{kind} · {} is offline", client.id)
    };
    let n = client.total;
    let note = match n {
        0 => "No current list. Check the connection before acting.".into(),
        1 => "One transfer was last seen here. Its status may have changed.".into(),
        _ => format!("{n} transfers were last seen here. Their status may have changed."),
    };
    let button = if n > 1 {
        format!("View all {n}")
    } else {
        "View queue".into()
    };
    alert_row(
        false,
        vec![strong_t(label), div_t("field-hint", note)],
        btn_aria(
            "btn sm",
            button.clone(),
            button,
            String::new(),
            false,
            move || {
                app.transfer_focus.set(Some(TransferFocus::Client {
                    backend: client.backend.clone(),
                    instance: client.id.clone(),
                }));
                open_workspace(app, Route::Pipeline(PipelineTab::Transfers));
            },
        ),
    )
}

fn alternatives(buttons: Vec<AnyView>) -> AnyView {
    if buttons.is_empty() {
        return empty();
    }
    details_box(
        "",
        "btn sm",
        text("More actions"),
        vec![el("flex wrap g-6 mt-10", buttons)],
    )
}

pub(super) fn card(
    app: AppState,
    row: &Value,
    poster: Option<frames::Fault>,
    can_request: bool,
    requests: PeerRequests,
) -> AnyView {
    let hash = s_field(row, &["info_hash"]).to_string();
    let state = s_field(row, &["state"]);
    let error = state == "Error";
    let blocklisted = b_field(row, &["blocklisted"]);
    let guide = guidance(row);
    let masked = app.incognito.get();
    let name = if masked { "" } else { s_field(row, &["name"]) };
    let (picture, title, state) = match poster {
        _ if masked => (None, "Hidden transfer".to_string(), state.into()),
        Some(fault) => (Some(fault.poster), fault.title, fault.state),
        None => (None, transfer_title(name), state.into()),
    };
    let can_search = !masked && app.auth.with(|auth| auth.is_admin);
    let search_target = can_search
        .then(|| search_target_from_attention(row, &title))
        .flatten();
    let remove_target = (can_request && !masked)
        .then(|| remove_target_from_attention(row, &title))
        .flatten();
    let (hint, actions) = if masked {
        (
            div_t(
                "field-hint",
                "Turn off Private mode to inspect this transfer.".into(),
            ),
            empty(),
        )
    } else if s_field(row, &["backend"]) == "monarr_swarm" && can_search {
        (
            div_t(
                "field-hint",
                "Check private transfer status and available file repairs.".into(),
            ),
            btn("btn sm", "Open Mycelium", move || {
                open_workspace(app, Route::Pipeline(PipelineTab::Swarm))
            }),
        )
    } else if can_request && guide.ask_tracker && valid_hash(&hash) {
        peer_actions(
            app,
            requests,
            hash,
            guide,
            search_target,
            remove_target,
            s_field(row, &["backend"]) == "qbittorrent",
        )
    } else {
        let mut buttons = Vec::new();
        let primary = if hash.is_empty() {
            btn("btn sm", "View queue", move || open_queue(app))
        } else {
            inspect(app, &hash, guide.label, guide.tab)
        };
        if let Some(target) = search_target {
            buttons.push(titled_btn(
                "btn sm",
                "Find release",
                "Search indexers for another release",
                move || app.isearch_target.set(Some(target.clone())),
            ));
        }
        if let Some(target) = remove_target {
            buttons.push(titled_btn(
                "btn sm",
                "Remove",
                "Review and remove this transfer",
                move || {
                    if app.can_review_change() {
                        app.transfer_remove_target.set(Some(target.clone()));
                    }
                },
            ));
        }
        (
            div_t("field-hint", guide.hint.into()),
            vec![primary, alternatives(buttons)].into_any(),
        )
    };
    let release = if name.is_empty() || title == name {
        strong_cls("sensitive-text", title)
    } else {
        details_box(
            "transfer-release",
            "",
            span_kids(
                "",
                vec![
                    strong_cls("sensitive-text", title),
                    span_t("sr-only", "Original release name".into()),
                    icon(IconKind::ChevronRight, 16),
                ],
            ),
            vec![div_t("sensitive-text mono", name.into())],
        )
    };
    let mut status_kids = vec![span_t("transfer-state", state)];
    if blocklisted {
        status_kids.push(status_badge("warn", "Blocklisted".into()));
    }
    status_kids.push(hint);
    let reason = vec![release, el("transfer-status", status_kids)];
    match picture {
        Some(picture) => alert_card("transfer-alert pictured", picture, reason, actions),
        None => alert_row(error, reason, actions),
    }
}

fn alert_row(danger: bool, reason: Vec<AnyView>, actions: AnyView) -> AnyView {
    let (class, kind) = if danger {
        ("transfer-alert danger", IconKind::Alert)
    } else {
        ("transfer-alert warn", IconKind::Warn)
    };
    let symbol = span_kids("transfer-symbol", vec![icon(kind, 20)]);
    alert_card(class, symbol, reason, actions)
}

fn alert_card(
    class: &'static str,
    symbol: AnyView,
    reason: Vec<AnyView>,
    actions: AnyView,
) -> AnyView {
    el(
        class,
        vec![
            symbol,
            el("transfer-reason", reason),
            el("flex wrap transfer-actions", vec![actions]),
        ],
    )
}

/// A client that lost the network interface it is set to use.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct VpnFault {
    id: String,
    name: String,
    interface: String,
    missing: bool,
    /// The client keeps its last VPN reading after Monarr loses contact.
    stale: bool,
}

/// Unbound, firewalled and unknown readings do not show a lost interface.
pub(super) fn vpn_faults(instances: &[Value], poll_failed: bool) -> Vec<VpnFault> {
    instances
        .iter()
        .filter_map(|inst| {
            let vpn = inst.get("vpn")?;
            let missing = match s_field(vpn, &["health"]) {
                "interface_missing" => true,
                "bound_disconnected" => false,
                _ => return None,
            };
            let fresh = inst
                .get("freshness")
                .is_some_and(|f| s_field(f, &["state"]) == "fresh");
            Some(VpnFault {
                id: s_field(inst, &["instance_id"]).into(),
                name: s_field(inst, &["display_name", "instance_id"]).into(),
                interface: s_field(vpn, &["configured_interface"]).into(),
                missing,
                stale: poll_failed || !fresh || !b_field(inst, &["reachable"]),
            })
        })
        .collect()
}

impl VpnFault {
    /// The state, then what the client reported about its interface.
    fn wording(&self) -> (&'static str, &'static str) {
        match (self.missing, self.stale) {
            (false, false) => ("Disconnected", " but reports no connection."),
            (false, true) => ("Last seen disconnected", " but reported no connection."),
            (true, false) => ("Interface missing", " but cannot find it."),
            (true, true) => ("Interface last seen missing", " but could not find it."),
        }
    }
}

pub(super) fn vpn_card(app: AppState, fault: &VpnFault) -> AnyView {
    let (state, problem) = fault.wording();
    let id = fault.id.clone();
    alert_row(
        true,
        vec![
            strong_cls("sensitive-text", fault.name.clone()),
            el(
                "field-hint",
                vec![
                    span_t("fw-600 fg-danger", state.into()),
                    text(" · qBittorrent is set to use "),
                    span_t("sensitive-text", fault.interface.clone()),
                    text(problem),
                    text(" The VPN may be down. Monarr cannot tell whether traffic is protected."),
                ],
            ),
        ],
        btn_aria(
            "btn sm",
            "Check VPN".into(),
            vpn_check_aria_label(app.incognito.get(), &fault.name),
            String::new(),
            false,
            move || {
                app.qbit_active_instance.set(id.clone());
                app.qbit_drawer_open.set(true);
                open_workspace(app, Route::Pipeline(PipelineTab::Transfers));
            },
        ),
    )
}

fn vpn_check_aria_label(incognito: bool, client_name: &str) -> String {
    if incognito {
        "Check VPN for masked client".to_string()
    } else {
        format!("Check VPN for {client_name}")
    }
}

fn peer_actions(
    app: AppState,
    requests: PeerRequests,
    hash: String,
    guide: Guidance,
    search_target: Option<ISearchTarget>,
    remove_target: Option<TransferRemoveTarget>,
    has_peers_tab: bool,
) -> (AnyView, AnyView) {
    let request = requests.status(hash.clone());
    let hint = el_role(
        "field-hint",
        "status",
        String::new(),
        false,
        vec![dyn_v(move || {
            if request.get().is_none() {
                return text_s(format!(
                    "{} Ask the tracker for more connections.",
                    guide.hint
                ));
            }
            text(match request.get() {
                Some(Request::Sending) => "Contacting the tracker…",
                Some(Request::Sent) if has_peers_tab => {
                    "Request sent. Check for new connections in View peers."
                }
                Some(Request::Sent) => "Request sent. Check the tracker response.",
                Some(Request::Unconfirmed) => {
                    "Request unconfirmed. Check the tracker before retrying."
                }
                None => guide.hint,
            })
        })],
    );
    let actions = dyn_v(move || {
        let send = |class, label| {
            let target = hash.clone();
            btn(class, label, move || requests.send(&target))
        };
        let details = || inspect(app, &hash, guide.label, guide.tab);
        let trackers = || inspect(app, &hash, "View trackers", "trackers");
        let find_btn = |class: &'static str| {
            search_target.clone().map(|target| {
                titled_btn(
                    class,
                    "Find release",
                    "Search indexers for another release",
                    move || app.isearch_target.set(Some(target.clone())),
                )
            })
        };
        let remove_btn = |class: &'static str| {
            remove_target.clone().map(|target| {
                titled_btn(
                    class,
                    "Remove",
                    "Review and remove this transfer",
                    move || {
                        if app.can_review_change() {
                            app.transfer_remove_target.set(Some(target.clone()));
                        }
                    },
                )
            })
        };
        let mut buttons = Vec::new();
        let mut more = Vec::new();
        match request.get() {
            None => {
                buttons.push(send("btn sm primary", "Request peers"));
                more.push(details());
            }
            Some(Request::Sending) => {
                buttons.push(btn_dis("btn sm", "Requesting…".into(), true, || {}));
                buttons.push(trackers());
            }
            Some(Request::Sent) => {
                if has_peers_tab {
                    buttons.push(inspect(app, &hash, "View peers", "peers"));
                    more.push(trackers());
                } else {
                    buttons.push(trackers());
                }
            }
            Some(Request::Unconfirmed) => {
                buttons.push(trackers());
                more.push(send("btn sm", "Retry request"));
            }
        }
        if request.get() != Some(Request::Sending) {
            more.extend(find_btn("btn sm"));
            more.extend(remove_btn("btn sm"));
            buttons.push(alternatives(more));
        }
        buttons.into_any()
    });
    (hint, actions)
}

pub(super) fn swarm_card(app: AppState, summary: crate::shell::services::SwarmSummary) -> AnyView {
    let (tone_cls, label) = match summary.standing_state {
        2 => ("transfer-alert danger", "Urgent"),
        1 => ("transfer-alert warn", "Caution"),
        _ => ("transfer-alert warn", "Attention"),
    };
    let n = summary.urgent_count;
    let count_lbl = if n == 1 {
        "1 urgent Mycelium alert".to_string()
    } else {
        format!("{n} urgent Mycelium alerts")
    };
    let ttl_lbl = if summary.lease_ttl_secs > 0 {
        format!(
            " · Lease TTL {}",
            crate::api::fmt_duration(summary.lease_ttl_secs)
        )
    } else {
        " · Lease expired or pending".to_string()
    };
    let icon_kind = if summary.standing_state >= 2 {
        IconKind::Alert
    } else {
        IconKind::Warn
    };
    alert_card(
        tone_cls,
        span_kids("transfer-symbol", vec![icon(icon_kind, 20)]),
        vec![
            strong_t(count_lbl),
            div_t("field-hint", format!("{label}{ttl_lbl}")),
        ],
        btn("btn sm primary", "Open Mycelium", move || {
            open_workspace(app, Route::Pipeline(PipelineTab::Swarm));
        }),
    )
}

pub(super) fn open_queue(app: AppState) {
    app.transfer_focus.set(Some(TransferFocus::Attention));
    open_workspace(app, Route::Pipeline(PipelineTab::Transfers));
}

fn inspect(app: AppState, hash: &str, label: &'static str, tab: &'static str) -> AnyView {
    let inspector = expect_context::<Inspector>();
    let hash = hash.to_string();
    if matches!(tab, "peers" | "trackers") {
        // Other Home reports may replace this button while the inspector is open.
        let key = format!("inspect-{hash}-{tab}");
        return view! {
            <button class="btn sm" type="button" data-focus-key=key
                on:click=move |_| inspector.open(hash.clone(), tab)>{label}</button>
        }
        .into_any();
    }
    btn("btn sm", label, move || {
        app.transfer_focus.set(Some(TransferFocus::Inspect {
            hash: hash.clone(),
            tab,
        }));
        open_workspace(app, Route::Pipeline(PipelineTab::Transfers));
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transfer_titles_keep_season_and_quality_without_guessing_unstructured_names() {
        assert_eq!(
            transfer_title("A.Series.S03.720p.WEB.H264-GROUP"),
            "A Series S03 · 720p"
        );
        assert_eq!(transfer_title("Mr. Robot (2015)"), "Mr. Robot (2015)");
        assert_eq!(transfer_title("archive.2026.12.zip"), "archive.2026.12.zip");
    }

    fn client(id: &str, vpn: Value) -> Value {
        json!({"instance_id": id, "display_name": format!("Client {id}"), "reachable": true,
            "freshness": {"state": "fresh"}, "vpn": vpn})
    }

    #[test]
    fn home_lists_each_client_that_lost_its_interface() {
        let faults = vpn_faults(
            &[
                client(
                    "a",
                    json!({"health": "bound_connected", "configured_interface": "wg0"}),
                ),
                client(
                    "b",
                    json!({"health": "bound_disconnected", "configured_interface": "wg1"}),
                ),
                client(
                    "c",
                    json!({"health": "interface_missing", "configured_interface": "tun0"}),
                ),
            ],
            false,
        );
        let seen: Vec<_> = faults
            .iter()
            .map(|f| {
                (
                    f.id.as_str(),
                    f.name.as_str(),
                    f.interface.as_str(),
                    f.wording().0,
                )
            })
            .collect();
        assert_eq!(
            seen,
            [
                ("b", "Client b", "wg1", "Disconnected"),
                ("c", "Client c", "tun0", "Interface missing"),
            ]
        );
    }

    #[test]
    fn home_ignores_vpn_readings_that_do_not_show_a_lost_interface() {
        for health in [
            "bound_connected",
            "bound_firewalled",
            "unbound",
            "unknown",
            "",
        ] {
            // With an unknown state the header reddens on this field alone.
            let vpn = json!({"health": health, "configured_interface": "wg0",
                "connection_status": "disconnected"});
            assert_eq!(vpn_faults(&[client("a", vpn)], false), [], "{health}");
        }
        assert_eq!(vpn_faults(&[client("a", Value::Null)], false), []);
        assert_eq!(
            vpn_faults(&[json!({"instance_id": "a", "reachable": true})], false),
            []
        );
        assert_eq!(vpn_faults(&[], true), []);
    }

    #[test]
    fn an_old_vpn_reading_is_not_presented_as_current() {
        for health in ["bound_disconnected", "interface_missing"] {
            let current = client(
                "a",
                json!({"health": health, "configured_interface": "wg0"}),
            );
            let mut offline = current.clone();
            offline["reachable"] = json!(false);
            let mut behind = current.clone();
            behind["freshness"]["state"] = json!("stale");
            assert!(!vpn_faults(std::slice::from_ref(&current), false)[0].stale);
            for (inst, poll_failed) in [(offline, false), (behind, false), (current, true)] {
                let fault = &vpn_faults(&[inst], poll_failed)[0];
                assert!(fault.wording().0.to_lowercase().contains("last seen"));
            }
        }
    }

    #[test]
    fn only_stalled_torrents_without_known_faults_offer_peer_discovery() {
        let mut row = json!({"backend":"qbittorrent", "state":"Stalled"});
        let unknown = guidance(&row);
        assert!(unknown.ask_tracker);
        assert_eq!(unknown.tab, "peers");
        row["num_seeds"] = json!(0);
        row["num_leechs"] = json!(0);
        assert_eq!(guidance(&row).tab, "trackers");
        assert!(guidance(&row).ask_tracker);
        row["tracker_error"] = json!(true);
        assert!(!guidance(&row).ask_tracker);
        row["state"] = "Error".into();
        row["missing_files"] = json!(true);
        assert_eq!(guidance(&row).tab, "general");
        assert!(!guidance(&row).ask_tracker);
        row["backend"] = "usenet".into();
        assert_eq!(guidance(&row).tab, "general");
        assert!(!guidance(&row).ask_tracker);
        assert!(!guidance(&json!({"state":"Stalled"})).ask_tracker);
        assert!(!guidance(&json!({"state":"Error","backend":"qbittorrent"})).ask_tracker);
    }

    #[test]
    fn transmission_alerts_use_tracker_reports_instead_of_an_empty_peer_tab() {
        let row = json!({"backend":"transmission", "state":"Stalled", "num_seeds":1});
        let action = guidance(&row);
        assert!(action.ask_tracker);
        assert_eq!((action.label, action.tab), ("View trackers", "trackers"));
    }

    #[test]
    fn incognito_redacts_vpn_check_aria_label() {
        assert_eq!(
            vpn_check_aria_label(false, "seedbox-nl-01"),
            "Check VPN for seedbox-nl-01"
        );
        assert_eq!(
            vpn_check_aria_label(true, "seedbox-nl-01"),
            "Check VPN for masked client"
        );
    }

    #[test]
    fn attention_cards_build_verified_search_and_remove_targets() {
        let hash = "a".repeat(40);
        let tv = json!({
            "info_hash": hash, "name": "Glass.Harbor.S01.720p", "backend": "qbittorrent",
            "item_id": "tv-1", "item_kind": "tv", "search_node_id": "tv-1:s1",
            "search_node_kind": "season", "is_private": true, "tracker_domain": "tracker.example",
        });
        let st = search_target_from_attention(&tv, "Glass Harbor Season 1").unwrap();
        assert_eq!(st.item_id, "tv-1");
        assert_eq!(st.node_id.as_deref(), Some("tv-1:s1"));
        assert_eq!(st.title, "Glass Harbor Season 1");
        assert_eq!(st.youtube_target, YouTubeTarget::Series);

        let movie = json!({"item_id": "m-1", "item_kind": "movie", "title": "Night Ferry"});
        let ms = search_target_from_attention(&movie, "").unwrap();
        assert_eq!(ms.item_id, "m-1");
        assert!(ms.node_id.is_none());
        assert_eq!(ms.title, "Night Ferry");
        assert_eq!(ms.youtube_target, YouTubeTarget::Video);
        assert!(search_target_from_attention(&json!({"title": "Unlinked"}), "Unlinked").is_none());

        let rt = remove_target_from_attention(&tv, "Glass Harbor Season 1").unwrap();
        assert_eq!(rt.hashes, vec![hash.clone()]);
        assert_eq!(rt.label, "Glass.Harbor.S01.720p");
        assert!(rt.is_private);
        assert_eq!(rt.tracker, "tracker.example");
        assert!(remove_target_from_attention(
            &json!({"info_hash": hash, "backend": "usenet"}),
            "NZB"
        )
        .is_none());
        assert!(remove_target_from_attention(
            &json!({"info_hash": "bad", "backend": "qbittorrent"}),
            "Bad"
        )
        .is_none());
    }
}
