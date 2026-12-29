//! Keep peer connections (client observations) separate from tracker reports.
use super::*;
use inspection::{Inspector, Request};

fn tracker_tone(status: &str) -> &'static str {
    match status.to_ascii_lowercase().as_str() {
        "working" | "ok" => "ok",
        "error" | "tracker_error" | "unreachable" | "failed" | "not working" | "not_working" => {
            "danger"
        }
        "warning" | "warn" => "warn",
        _ => "info",
    }
}

fn count(value: &Value) -> String {
    value.as_u64().map_or_else(|| "—".into(), |n| n.to_string())
}

// The client can fail to populate its peer list. Do not infer zero from a
// missing list, or mix the tracker's announced swarm with actual connections.
pub(super) fn connections(data: &Value) -> Option<u64> {
    if s_field(&data["info"], &["backend"]) == "usenet" {
        return None;
    }
    let peers = arr_field(data, &["peers"]);
    if !peers.is_empty() {
        return Some(peers.len() as u64);
    }
    let info = data.get("info")?;
    info.get("num_seeds")?
        .as_u64()?
        .checked_add(info.get("num_leechs")?.as_u64()?)
}

pub(super) fn header(inspector: Inspector) -> AnyView {
    d::dyn_v(move || {
        inspector.data.with(|data| {
            let Some(info) = data.get("info") else {
                return crate::components::dom::h3_s("", "Transfer details");
            };
            let name = crate::views::overview::transfer_title(s_field(info, &["name"]));
            let mut line = Vec::new();
            let pct = info.get("progress").and_then(Value::as_f64).map(norm_pct);
            if let Some(pct) = pct {
                line.push(d::strong_t(crate::api::fmt_suf(&fmt_fixed1(pct), "%")));
            }
            if let Some(total) = info
                .get("total_bytes")
                .and_then(Value::as_u64)
                .filter(|n| *n > 0)
            {
                let size = fmt_bytes(total);
                line.push(d::span_t(
                    "",
                    if pct.is_some() {
                        crate::api::fmt_pre("of ", &size)
                    } else {
                        size
                    },
                ));
            }
            for (key, arrow) in [("download_rate_bps", "↓"), ("upload_rate_bps", "↑")] {
                if key == "upload_rate_bps" && s_field(info, &["backend"]) == "usenet" {
                    continue;
                }
                if let Some(rate) = info.get(key).and_then(Value::as_u64) {
                    line.push(d::span_t(
                        "",
                        crate::api::sbuf!(arrow, " ", fmt_speed(rate)),
                    ));
                }
            }
            if let Some(n) = connections(data) {
                line.push(d::span_t(
                    "",
                    crate::api::sbuf!(n, " ", if n == 1 { "peer" } else { "peers" }, " connected"),
                ));
            }
            let mut head = vec![
                crate::components::dom::el2(
                    "inspect-kicker",
                    d::icon(IconKind::Pipeline, 16),
                    d::text("Transfer details"),
                ),
                d::h3_t("sensitive-text", name),
                d::el("inspect-metrics", line),
            ];
            if let Some(pct) = pct {
                head.push(d::progress_track("progress-fill", pct));
            }
            d::el("inspect-title", head)
        })
    })
}

fn stall_hint(cause: &str, data: &Value) -> &'static str {
    let trackers = arr_field(data, &["trackers"]);
    match cause {
        "zero_peers"
            if trackers.len() == 1 && tracker_tone(s_field(&trackers[0], &["status"])) == "ok" =>
        {
            "The tracker is responding. Your client hasn’t connected to any peers yet."
        }
        "zero_peers" => "No peers are connected. The tracker can provide a fresh peer list.",
        "all_peers_choked" => "Connected peers have the pieces you need, but aren’t sending them.",
        "no_needed_pieces_available" => "Connected peers don’t have the pieces you still need.",
        _ => "No data is arriving. Check the peer list and tracker responses.",
    }
}

#[derive(Clone, PartialEq)]
struct Notice {
    class: &'static str,
    title: String,
    hint: String,
    link: Option<(&'static str, &'static str)>,
    request: bool,
}

fn notice(data: &Value, diag: &Value) -> Option<Notice> {
    let info = data.get("info")?;
    let cause = s_field(diag, &["cause", "stall_cause"]);
    let problem = "inspect-notice fault";
    let warning = "inspect-notice stalled";
    let quiet = "inspect-notice";
    let path = Some(("Check save path", "limits"));
    let mut request = false;
    let (class, title, hint, link) = match cause {
        "" => (quiet, "Checking transfer…", "", None),
        "unavailable" => (
            warning,
            "Diagnosis unavailable",
            "Checking again shortly.",
            None,
        ),
        "disk_full_auto_paused" => (
            problem,
            "Disk write failed",
            "Check free space and write access before resuming.",
            path,
        ),
        "missing_files" => (
            problem,
            "Files missing",
            "Restore the files to the save folder, then recheck the transfer.",
            Some(("View files", "files")),
        ),
        "transfer_error" => (
            problem,
            "Transfer failed",
            "Check the save folder, free space and write access.",
            path,
        ),
        "usenet_error" => (
            problem,
            "Usenet job failed",
            "Check the job history and provider status before retrying.",
            None,
        ),
        "tracker_rejected" => (
            problem,
            "Tracker error",
            "Review the tracker response before retrying.",
            Some(("View trackers", "trackers")),
        ),
        "vpn_kill_switch_blocked" => (
            problem,
            "VPN disconnected",
            "Check VPN connectivity in the fleet console.",
            None,
        ),
        "stalled" | "zero_peers" | "all_peers_choked" | "no_needed_pieces_available" => {
            // Details and diagnosis are fetched independently. Never recommend
            // recovery based on a stall that the latest client data contradicts.
            if i_field(info, &["download_rate_bps"]) > 0
                || (cause == "zero_peers" && connections(data).is_some_and(|n| n > 0))
            {
                return None;
            }
            request = !b_field(info, &["has_tracker_error"])
                && !b_field(info, &["has_other_announce_error"]);
            (warning, "Download stalled", stall_hint(cause, data), None)
        }
        "rate_limited" => (
            quiet,
            "Speed limit reached",
            "",
            Some(("Review limits", "limits")),
        ),
        "healthy" => return None,
        "paused" => (quiet, "Transfer paused", "", None),
        "queued" => (quiet, "Waiting for a free download slot", "", None),
        _ => (
            warning,
            "Check this transfer",
            s_field(diag, &["summary"]),
            None,
        ),
    };
    let action = s_field(diag, &["suggested_action", "recommended_action", "action"]);
    Some(Notice {
        class,
        title: title.into(),
        hint: if action.is_empty() { hint } else { action }.into(),
        link: link.filter(|(_, tab)| inspection::supports_tab(s_field(info, &["backend"]), tab)),
        request,
    })
}

#[derive(Clone)]
pub(super) struct LinkedTitle {
    pub item_id: String,
    pub search: ISearchTarget,
    pub blocklisted: bool,
}

impl PartialEq for LinkedTitle {
    fn eq(&self, other: &Self) -> bool {
        self.item_id == other.item_id
            && self.blocklisted == other.blocklisted
            && self.search.prefer_youtube == other.search.prefer_youtube
            && self.search.youtube_target == other.search.youtube_target
            && self.search.special_episode == other.search.special_episode
            && self.search.item_id == other.search.item_id
            && self.search.title == other.search.title
            && self.search.query == other.search.query
            && self.search.node_id == other.search.node_id
    }
}

pub(super) fn linked_title(data: &Value) -> Option<LinkedTitle> {
    let bindings = arr_field(data.get("provenance")?, &["bindings"]);
    let mut matched = Vec::new();
    let mut item_id: Option<&str> = None;
    for entry in bindings {
        let cid = s_field(&entry["binding"], &["catalog_item_id"]).trim();
        if cid.is_empty() {
            continue;
        }
        match item_id {
            None => item_id = Some(cid),
            Some(existing) if existing == cid => {}
            Some(_) => return None,
        }
        matched.push(entry);
    }
    let cid = item_id?;
    let first = matched[0];
    let title = s_field(first, &["title"]).trim();
    let kind = s_field(first, &["kind"]).trim();
    let node_id = matched.iter().find_map(|b| {
        b.get("search_node_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    });
    let node_entry = node_id.as_deref().and_then(|nid| {
        matched
            .iter()
            .find(|b| s_field(b, &["search_node_id"]) == nid)
    });
    let node_kind = node_entry
        .map(|b| s_field(b, &["search_node_kind"]))
        .unwrap_or("");
    let node_idx = node_entry.and_then(|b| b.get("search_node_index").and_then(Value::as_i64));
    let node_sec =
        node_entry.and_then(|b| b.get("search_node_secondary_index").and_then(Value::as_i64));
    let node_title = node_entry
        .map(|b| s_field(b, &["search_node_title"]).trim())
        .unwrap_or("");
    let search_title = if let Some(entry) = node_entry {
        let _ = entry;
        let suffix = match (node_kind, node_idx, node_sec) {
            ("season", Some(idx), _) => crate::api::fmt_pre("Season ", &idx),
            ("special", _, _) => "Specials".into(),
            ("episode", Some(s), Some(e)) => format!("S{s:02}E{e:02}"),
            ("episode", Some(e), None) => crate::api::fmt_pre("Episode ", &e),
            _ if !node_title.is_empty() => node_title.into(),
            _ => String::new(),
        };
        if suffix.is_empty() {
            title.to_string()
        } else {
            crate::api::sbuf!(title, " › ", suffix)
        }
    } else {
        title.to_string()
    };
    let special_episode = node_kind == "episode" && node_idx == Some(0);
    let blocklisted = matched
        .iter()
        .all(|b| b_field(&b["binding"], &["blocklisted"]));
    Some(LinkedTitle {
        item_id: cid.to_owned(),
        search: ISearchTarget {
            prefer_youtube: false,
            youtube_target: crate::state::YouTubeTarget::for_item(kind, node_kind == "episode"),
            special_episode,
            item_id: cid.to_owned(),
            title: search_title,
            query: String::new(),
            node_id,
        },
        blocklisted,
    })
}

pub(super) fn blocklist_confirm(hash: String) -> crate::state::DangerConfirmReq {
    crate::state::DangerConfirmReq {
        title: "Blocklist release".to_string(),
        subtitle: hash.clone(),
        blast_summary:
            "Monarr will block future grabs of this release and allow Interactive Search to approve another release of the same quality. The current transfer stays in the client and its files stay on disk."
                .to_string(),
        confirm_label: "Blocklist release".to_string(),
        ack_label: Some(
            "I understand that removing this transfer requires a separate review.".to_string(),
        ),
        endpoint: transfer_ep(&hash, "/blocklist"),
        method: "POST".to_string(),
        payload: json!({ "reason": "manual_blocklist" }),
        on_done_msg: "Release blocklisted".to_string(),
    }
}

pub(super) fn diagnosis(app: AppState, inspector: Inspector, hash: String) -> AnyView {
    let report = Memo::new(move |_| {
        inspector
            .data
            .with(|data| inspector.diag.with(|diag| notice(data, diag)))
    });
    let can_ask = Memo::new(move |_| {
        inspector.requests.writable.get()
            && inspector.data.with(|v| {
                v.get("info").is_some_and(|i| {
                    matches!(s_field(i, &["backend"]), "qbittorrent" | "transmission")
                })
            })
    });
    let linked = Memo::new(move |_| inspector.data.with(linked_title));
    let remove_meta = Memo::new(move |_| {
        inspector.data.with(|v| {
            let inf = v.get("info")?;
            let name = s_field(inf, &["name"]);
            let label = if name.is_empty() {
                s_field(inf, &["info_hash"]).to_string()
            } else {
                name.to_string()
            };
            Some((
                label,
                b_field(inf, &["is_private"]),
                s_field(inf, &["tracker_domain", "tracker_host"]).to_string(),
            ))
        })
    });
    let requests = inspector.requests;
    let request = requests.status(hash.clone());
    d::dyn_v(move || {
        let mut body = Vec::new();
        let tab = inspector.tab.get();
        let report = report.get();
        let stalled = report.as_ref().is_some_and(|n| n.request);
        let is_problem = report.as_ref().is_some_and(|n| {
            matches!(n.class, "inspect-notice fault" | "inspect-notice stalled")
                && n.title != "Diagnosis unavailable"
        });
        let can_search = app.auth.with(|a| a.is_admin);
        let lt = linked.get();
        let writable = can_ask.get();
        let mut class = "inspect-notice";
        let mut actions = Vec::new();
        if let Some(n) = report {
            class = n.class;
            let mut message = vec![d::strong_t(n.title)];
            if !n.hint.is_empty() {
                message.push(d::div_t("sensitive-text", n.hint));
            }
            if stalled && writable && lt.as_ref().is_some_and(|l| !l.blocklisted) {
                message.push(crate::components::dom::div_s("field-hint", "Blocklist this release first if you want Interactive Search to approve another release of the same quality."));
            }
            if class != "inspect-notice" {
                body.push(d::icon(
                    if class == "inspect-notice fault" {
                        IconKind::Alert
                    } else {
                        IconKind::Warn
                    },
                    20,
                ));
            }
            body.push(d::el("inspect-explanation", message));
            if let Some((label, target)) = n.link.filter(|(_, target)| *target != tab) {
                actions.push(d::btn("btn", label, move || {
                    inspector.tab.set(target.into())
                }));
            }
        }
        if writable && (stalled || tab == "trackers") && inspection::valid_hash(&hash) {
            let target = hash.clone();
            body.push(crate::components::dom::div_s(
                "inspect-explanation",
                "Request peers asks the tracker for more connections.",
            ));
            actions.push(d::btn_dyn_title(
                if stalled { "btn primary" } else { "btn" },
                Box::new(move || matches!(request.get(), Some(Request::Sending | Request::Sent))),
                Box::new(|| "Ask the tracker for more connections"),
                Box::new(move || {
                    match request.get() {
                        None => "Request peers",
                        Some(Request::Sending) => "Requesting…",
                        Some(Request::Sent) => "Request sent",
                        Some(Request::Unconfirmed) => "Retry request",
                    }
                    .into()
                }),
                Box::new(move || requests.send(&target)),
            ));
        }
        if is_problem && inspection::valid_hash(&hash) {
            if can_search {
                if let Some(ref title) = lt {
                    let search = title.search.clone();
                    actions.push(d::btn("btn", "Find another release", move || {
                        app.isearch_target.set(Some(search.clone()))
                    }));
                }
            }
            if writable {
                let mut extra = Vec::new();
                if lt.as_ref().is_some_and(|l| l.blocklisted) {
                    extra.push(crate::components::dom::badge_s("warn", "Blocklisted"));
                } else {
                    let h_b = hash.clone();
                    extra.push(d::btn("btn", "Blocklist", move || {
                        app.danger_confirm.set(Some(blocklist_confirm(h_b.clone())))
                    }));
                }
                let h_r = hash.clone();
                let meta = remove_meta.get();
                extra.push(d::btn("btn danger", "Remove", move || {
                    if !app.can_review_change() {
                        return;
                    }
                    let (label, is_private, tracker) = meta
                        .clone()
                        .unwrap_or_else(|| (h_r.clone(), false, String::new()));
                    app.transfer_remove_target.set(Some(TransferRemoveTarget {
                        hashes: vec![h_r.clone()],
                        label,
                        is_private,
                        tracker,
                    }));
                }));
                actions.push(d::details_box(
                    "inspect-more",
                    "btn",
                    d::text("More actions"),
                    extra,
                ));
            }
            if can_search {
                if let Some(ref title) = lt {
                    let item_id = title.item_id.clone();
                    actions.push(d::btn("btn ghost", "Open in Library", move || {
                        inspector.hash.set(None);
                        app.detail_target.set(Some(DetailTarget {
                            item_id: item_id.clone(),
                            initial_tab: "overview".into(),
                        }));
                    }));
                }
            }
            if !actions.is_empty() {
                body.push(d::el("inspect-notice-actions", actions));
            }
        } else {
            body.extend(actions);
        }
        if writable && (stalled || tab == "trackers") && inspection::valid_hash(&hash) {
            body.push(d::dyn_v(move || match request.get() {
                Some(Request::Unconfirmed) => crate::components::dom::div_s(
                    "inspect-feedback",
                    "Couldn’t confirm the request. Check the tracker response before retrying.",
                ),
                _ => d::empty(),
            }));
        }
        if body.is_empty() {
            d::empty()
        } else {
            d::el_role(class, "status", String::new(), false, body)
        }
    })
}

pub(super) fn tracker_heading(info: &Value, private: bool) -> AnyView {
    let mut heading = vec![crate::components::dom::h3_s("", "Tracker reports")];
    if b_field(info, &["has_tracker_error"]) {
        heading.push(crate::components::dom::badge_s("danger", "Tracker error"));
    }
    if b_field(info, &["has_tracker_warning"]) {
        heading.push(crate::components::dom::badge_s("warn", "Tracker warning"));
    }
    if b_field(info, &["has_other_announce_error"]) {
        heading.push(crate::components::dom::badge_s("warn", "Announce error"));
    }
    if private {
        heading.push(d::span_kids(
            "tracker-lock",
            vec![
                d::icon(IconKind::Lock, 15),
                d::text("Private torrent · Tracker list locked"),
            ],
        ));
    }
    d::el("tracker-heading", heading)
}

fn host(url: &str) -> &str {
    url.split_once("://")
        .and_then(|(_, rest)| rest.split(['/', '?', '#']).next())
        .and_then(|authority| authority.rsplit('@').next())
        .filter(|s| !s.is_empty())
        .unwrap_or("Tracker")
}

pub(super) fn tracker_row(tr: &Value, actions: AnyView) -> AnyView {
    let url = s_field(tr, &["url"]);
    let status = s_field(tr, &["status"]);
    let msg = s_field(tr, &["msg"]);
    let mut title = vec![
        d::icon(IconKind::Globe, 18),
        d::strong_cls("sensitive-text", host(url).into()),
        d::status_badge(
            tracker_tone(status),
            if status.is_empty() {
                "Unknown".into()
            } else {
                cap_first_ascii(&status.replace('_', " "))
            },
        ),
    ];
    if let Some(tier) = tr.get("tier").and_then(Value::as_u64) {
        title.push(d::span_t(
            "tracker-tier",
            crate::api::fmt_pre("Tier ", &tier),
        ));
    }
    let mut report = vec![d::el("tracker-name", title)];
    if !msg.is_empty() {
        report.push(d::div_t("tracker-message sensitive-text", msg.into()));
    }
    let stats = [
        ("num_seeds", "Seeders"),
        ("num_leeches", "Leechers"),
        ("num_peers", "Peers reported"),
    ]
    .map(|(key, label)| {
        crate::components::dom::el2(
            "",
            d::span_t("", label.into()),
            d::strong_t(count(&tr[key])),
        )
    });
    report.push(d::el("tracker-stats", stats.into()));
    if !url.is_empty() {
        report.push(crate::components::dom::el2(
            "tracker-tools",
            d::details_box(
                "tracker-url",
                "",
                d::text("Tracker URL"),
                vec![d::div_t("mono sensitive-text", url.into())],
            ),
            actions,
        ));
    }
    d::article("tracker-report", report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usenet_has_no_peer_count_or_torrent_limit_action() {
        let data = json!({"info":{"backend":"usenet","num_seeds":0,"num_leechs":0}});
        assert_eq!(connections(&data), None);
        assert!(notice(&data, &json!({"cause":"rate_limited"}))
            .unwrap()
            .link
            .is_none());
    }

    #[test]
    fn tracker_reports_are_not_client_connections() {
        let mut d = json!({
            "info":{"num_seeds":0,"num_leechs":0},
            "trackers":[{"status":"working","num_seeds":1,"num_peers":1}],
            "peers":[]
        });
        assert_eq!(connections(&d), Some(0));
        assert!(stall_hint("zero_peers", &d).contains("responding"));
        let diag = json!({"cause":"zero_peers"});
        assert!(notice(&d, &diag).is_some());
        d["info"]["num_seeds"] = json!(1);
        assert!(notice(&d, &diag).is_none());
        d["info"]["num_seeds"] = json!(-1);
        assert_eq!(connections(&d), None);
        assert_eq!(count(&json!(-1)), "—");
        assert_eq!(count(&Value::Null), "—");
        assert_eq!(count(&json!(0)), "0");
        assert_eq!(tracker_tone("not working"), "danger");
        assert_eq!(tracker_tone("not_contacted"), "info");
        assert_eq!(
            host("https://user:pass@example.test/REDACTED/announce?token=secret"),
            "example.test"
        );
    }

    #[test]
    fn linked_title_resolves_unambiguous_binding_and_rejects_multi_title_or_missing() {
        let season = json!({
            "provenance": { "bindings": [{
                "binding": { "catalog_item_id": "tv-1", "blocklisted": false },
                "title": "Glass Harbor", "kind": "tv",
                "search_node_id": "tv-1:s1", "search_node_kind": "season",
                "search_node_index": 1
            }] }
        });
        let lt = linked_title(&season).unwrap();
        assert_eq!(lt.item_id, "tv-1");
        assert!(!lt.blocklisted);
        assert_eq!(lt.search.node_id.as_deref(), Some("tv-1:s1"));
        assert_eq!(lt.search.title, "Glass Harbor › Season 1");

        let ep = json!({
            "provenance": { "bindings": [{
                "binding": { "catalog_item_id": "tv-1", "blocklisted": true },
                "title": "Glass Harbor", "kind": "tv",
                "search_node_id": "tv-1:s1e2", "search_node_kind": "episode",
                "search_node_index": 1, "search_node_secondary_index": 2
            }] }
        });
        let ep_lt = linked_title(&ep).unwrap();
        assert!(ep_lt.blocklisted);
        assert_eq!(ep_lt.search.title, "Glass Harbor › S01E02");

        let multi = json!({
            "provenance": { "bindings": [
                { "binding": { "catalog_item_id": "tv-1" }, "title": "One", "kind": "tv" },
                { "binding": { "catalog_item_id": "tv-2" }, "title": "Two", "kind": "tv" }
            ] }
        });
        assert!(linked_title(&multi).is_none());
        assert!(linked_title(&json!({})).is_none());
    }
}
