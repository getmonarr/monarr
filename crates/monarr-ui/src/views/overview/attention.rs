use super::*;
use crate::views::pipeline::transfer_ep;
use std::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Request {
    Sending,
    Sent,
    Unconfirmed,
}

#[derive(Clone, Copy)]
pub(super) struct PeerRequests {
    // Home banners rebuild as unrelated widgets finish loading. Keep the request
    // attached to the transfer across refreshes and changes in queue order.
    by_hash: RwSignal<BTreeMap<String, Request>>,
    pub refresh: RwSignal<()>,
}

impl PeerRequests {
    pub fn new() -> Self {
        Self {
            by_hash: RwSignal::new(BTreeMap::new()),
            refresh: RwSignal::new(()),
        }
    }

    pub fn reconcile(self, rows: &[Value]) {
        self.by_hash.update(|m| {
            m.retain(|hash, request| {
                *request == Request::Sending
                    || rows.iter().any(|row| {
                        s_field(row, &["info_hash"]) == hash
                            && s_field(row, &["state"]) == "Stalled"
                    })
            });
        });
    }

    fn send(self, hash: &str) {
        if self
            .by_hash
            .with_untracked(|m| matches!(m.get(hash), Some(Request::Sending | Request::Sent)))
        {
            return;
        }
        let hash = hash.to_string();
        self.by_hash.update(|m| {
            m.insert(hash.clone(), Request::Sending);
        });
        spawn_req_res(
            "POST",
            transfer_ep(&hash, "/reannounce"),
            Some(json!({})),
            Box::new(move |result| {
                let confirmed = result.is_ok_and(|v| {
                    b_field(&v, &["ok"]) && s_field(&v, &["info_hash"]).eq_ignore_ascii_case(&hash)
                });
                let state = if confirmed {
                    Request::Sent
                } else {
                    Request::Unconfirmed
                };
                let _ = self.by_hash.try_update(|m| m.insert(hash, state));
                // Let the four-second queue cache expire. Only a new snapshot
                // can tell us whether the download has actually resumed.
                set_timeout(
                    move || {
                        let _ = self.refresh.try_set(());
                    },
                    std::time::Duration::from_secs(5),
                );
            }),
        );
    }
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
            hint: "Check the Usenet job history and provider status before retrying.",
            label: "Review job",
            tab: "general",
            ask_tracker: false,
        };
    }
    if b_field(row, &["missing_files"]) {
        return Guidance {
            hint: "Restore the missing files to the save folder, then choose Recheck under Transfer actions.",
            label: "Check save path",
            tab: "limits",
            ask_tracker: false,
        };
    }
    if b_field(row, &["tracker_error"]) {
        return Guidance {
            hint: "A tracker reported an error. Check its response before retrying.",
            label: "Check trackers",
            tab: "trackers",
            ask_tracker: false,
        };
    }
    if s_field(row, &["state"]) != "Stalled" {
        return Guidance {
            hint: "Check the client diagnosis and save folder before retrying.",
            label: "Diagnose error",
            tab: "general",
            ask_tracker: false,
        };
    }
    let seeds = row.get("num_seeds").and_then(Value::as_u64);
    let peers = row.get("num_leechs").and_then(Value::as_u64);
    let (hint, label, tab) = match (seeds, peers) {
        (Some(0), Some(0)) => (
            "No peers are connected. Check whether the tracker is reachable.",
            "Check trackers",
            "trackers",
        ),
        (Some(0), _) => (
            "No seeders are connected. Other peers may have the pieces you need.",
            "View peers",
            "peers",
        ),
        (Some(1..), _) | (_, Some(1..)) => (
            "Peers are connected but aren’t sending data. Check their progress.",
            "View peers",
            "peers",
        ),
        _ => (
            "No data is arriving. Check peer availability or request more peers.",
            "View peers",
            "peers",
        ),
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
    can_request: bool,
    requests: PeerRequests,
) -> AnyView {
    let hash = s_field(row, &["info_hash"]).to_string();
    let state = s_field(row, &["state"]);
    let error = state == "Error";
    let guide = guidance(row);
    let (hint, actions) = if can_request
        && guide.ask_tracker
        && matches!(hash.len(), 40 | 64)
        && hash.bytes().all(|c| c.is_ascii_hexdigit())
    {
        peer_actions(app, requests, hash, guide)
    } else {
        let action = if hash.is_empty() {
            btn("btn sm", "View queue", move || open_queue(app))
        } else {
            inspect(app, &hash, guide.label, guide.tab)
        };
        (div_t("field-hint", guide.hint.into()), action)
    };
    el(
        if error {
            "banner danger transfer-alert"
        } else {
            "banner warn transfer-alert"
        },
        vec![
            el(
                "f-1 stack g-4",
                vec![
                    el(
                        "flex wrap",
                        vec![
                            status_badge(if error { "danger" } else { "warn" }, state.into()),
                            strong_cls("sensitive-text fg-1", s_field(row, &["name"]).into()),
                        ],
                    ),
                    hint,
                ],
            ),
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
    let key = hash.clone();
    let request = Memo::new(move |_| requests.by_hash.with(|m| m.get(&key).copied()));
    let hint = el_role(
        "field-hint",
        "status",
        String::new(),
        false,
        vec![dyn_v(move || {
            text(match request.get() {
                Some(Request::Sending) => "Asking the tracker for more peers…",
                Some(Request::Sent) => {
                    "Peer request sent. If the download stays stalled, check the tracker response."
                }
                Some(Request::Unconfirmed) => {
                    "Couldn’t confirm the peer request. Check the tracker response before retrying."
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
        let trackers = || inspect(app, &hash, "Check trackers", "trackers");
        let buttons = match request.get() {
            None => vec![send("btn sm primary", "Ask tracker for peers"), details()],
            Some(Request::Sending) => vec![
                btn_dis("btn sm", "Requesting…".into(), true, || {}),
                details(),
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
    let hash = hash.to_string();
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
