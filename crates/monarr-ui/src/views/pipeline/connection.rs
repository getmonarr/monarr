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
                return d::h3_t("", "Transfer details".into());
            };
            let name = crate::views::overview::transfer_title(s_field(info, &["name"]));
            let mut line = Vec::new();
            let pct = info.get("progress").and_then(Value::as_f64).map(norm_pct);
            if let Some(pct) = pct {
                line.push(d::strong_t(format!("{}%", fmt_fixed1(pct))));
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
                        format!("of {size}")
                    } else {
                        size
                    },
                ));
            }
            for (key, arrow) in [("download_rate_bps", "↓"), ("upload_rate_bps", "↑")] {
                if let Some(rate) = info.get(key).and_then(Value::as_u64) {
                    line.push(d::span_t("", format!("{arrow} {}", fmt_speed(rate))));
                }
            }
            if let Some(n) = connections(data) {
                line.push(d::span_t(
                    "",
                    format!("{n} {} connected", if n == 1 { "peer" } else { "peers" }),
                ));
            }
            let mut head = vec![
                d::el(
                    "inspect-kicker",
                    vec![d::icon(IconKind::Pipeline, 16), d::text("Transfer details")],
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
        link,
        request,
    })
}

pub(super) fn diagnosis(inspector: Inspector, hash: String) -> AnyView {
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
    let requests = inspector.requests;
    let request = requests.status(hash.clone());
    d::dyn_v(move || {
        let mut body = Vec::new();
        let tab = inspector.tab.get();
        let report = report.get();
        let stalled = report.as_ref().is_some_and(|n| n.request);
        let mut class = "inspect-notice";
        if let Some(n) = report {
            class = n.class;
            let mut message = vec![d::strong_t(n.title)];
            if !n.hint.is_empty() {
                message.push(d::div_t("sensitive-text", n.hint));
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
                body.push(d::btn("btn", label, move || {
                    inspector.tab.set(target.into())
                }));
            }
        }
        if can_ask.get() && (stalled || tab == "trackers") && inspection::valid_hash(&hash) {
            let target = hash.clone();
            if body.is_empty() {
                body.push(d::div_t(
                    "inspect-explanation",
                    "Ask the tracker for an updated peer list.".into(),
                ));
            }
            body.push(d::btn_dyn_title(
                if stalled { "btn primary" } else { "btn" },
                Box::new(move || matches!(request.get(), Some(Request::Sending | Request::Sent))),
                Box::new(|| "Reannounce this transfer to its trackers"),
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
            body.push(d::dyn_v(move || match request.get() {
                Some(Request::Unconfirmed) => d::div_t(
                    "inspect-feedback",
                    "Couldn’t confirm the request. Check the tracker response before retrying."
                        .into(),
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
    let mut heading = vec![d::h3_t("", "Tracker reports".into())];
    if b_field(info, &["has_tracker_error"]) {
        heading.push(d::status_badge("danger", "Tracker error".into()));
    }
    if b_field(info, &["has_tracker_warning"]) {
        heading.push(d::status_badge("warn", "Tracker warning".into()));
    }
    if b_field(info, &["has_other_announce_error"]) {
        heading.push(d::status_badge("warn", "Announce error".into()));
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
        title.push(d::span_t("tracker-tier", format!("Tier {tier}")));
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
        d::el(
            "",
            vec![d::span_t("", label.into()), d::strong_t(count(&tr[key]))],
        )
    });
    report.push(d::el("tracker-stats", stats.into()));
    if !url.is_empty() {
        report.push(d::el(
            "tracker-tools",
            vec![
                d::details_box(
                    "tracker-url",
                    "",
                    d::text("Tracker URL"),
                    vec![d::div_t("mono sensitive-text", url.into())],
                ),
                actions,
            ],
        ));
    }
    d::article("tracker-report", report)
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
