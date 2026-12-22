use super::*;
use crate::views::pipeline::inspection::{valid_hash, Inspector, PeerRequests, Request};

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
            label: "Check save path",
            tab: "limits",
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
    Guidance {
        hint,
        label,
        tab,
        ask_tracker: matches!(backend, "qbittorrent" | "transmission"),
    }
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
    let guide = guidance(row);
    let (hint, actions) = if can_request && guide.ask_tracker && valid_hash(&hash) {
        peer_actions(app, requests, hash, guide)
    } else {
        let action = if hash.is_empty() {
            btn("btn sm", "View queue", move || open_queue(app))
        } else {
            inspect(app, &hash, guide.label, guide.tab)
        };
        (div_t("field-hint", guide.hint.into()), action)
    };
    let name = s_field(row, &["name"]);
    let (picture, title, state) = match poster {
        Some(fault) => (Some(fault.poster), fault.title, fault.state),
        None => (None, transfer_title(name), state.into()),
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
    let reason = vec![
        release,
        el(
            "transfer-status",
            vec![span_t("transfer-state", state), hint],
        ),
    ];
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

fn peer_actions(
    app: AppState,
    requests: PeerRequests,
    hash: String,
    guide: Guidance,
) -> (AnyView, AnyView) {
    let request = requests.status(hash.clone());
    let hint = el_role(
        "field-hint",
        "status",
        String::new(),
        false,
        vec![dyn_v(move || {
            text(match request.get() {
                Some(Request::Sending) => "Contacting the tracker…",
                Some(Request::Sent) => "Peer request sent. Waiting for the download to resume.",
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
        let buttons = match request.get() {
            None => vec![send("btn sm primary", "Request peers"), details()],
            Some(Request::Sending) => vec![
                btn_dis("btn sm", "Requesting…".into(), true, || {}),
                trackers(),
            ],
            Some(Request::Sent) => vec![inspect(app, &hash, "View peers", "peers"), trackers()],
            Some(Request::Unconfirmed) => vec![send("btn sm", "Retry request"), trackers()],
        };
        buttons.into_any()
    });
    (hint, actions)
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
        assert_eq!(guidance(&row).tab, "limits");
        assert!(!guidance(&row).ask_tracker);
        row["backend"] = "usenet".into();
        assert_eq!(guidance(&row).tab, "general");
        assert!(!guidance(&row).ask_tracker);
        assert!(!guidance(&json!({"state":"Stalled"})).ask_tracker);
        assert!(!guidance(&json!({"state":"Error","backend":"qbittorrent"})).ask_tracker);
    }
}
