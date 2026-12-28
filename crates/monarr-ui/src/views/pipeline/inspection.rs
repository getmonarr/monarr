//! The read-only inspector uses the same scoped lookup as the live inspector.
//! A name, a release ID or a positional file offset is never an identity.
use super::*;
use std::collections::BTreeMap;

pub(crate) use crate::state::PeerRequest as Request;

#[derive(Clone, Copy)]
pub(crate) struct PeerRequests {
    // Home banners rebuild as unrelated widgets finish loading. Keep the request
    // attached to the transfer across refreshes and changes in queue order.
    by_hash: RwSignal<BTreeMap<String, Request>>,
    app: AppState,
    pub writable: Memo<bool>,
    pub refresh: RwSignal<()>,
}

impl PeerRequests {
    pub fn new(app: AppState, readiness: Option<RwSignal<Value>>) -> Self {
        Self {
            writable: Memo::new(move |_| {
                app.auth.with(|auth| auth.is_admin)
                    && app.module_active("bt-external")
                    && !app
                        .status
                        .with(crate::views::settings_setup::runtime_locked)
                    && !readiness
                        .is_some_and(|r| r.with(|v| b_field(v, &["lock_runtime_mutations"])))
            }),
            by_hash: app.peer_requests,
            app,
            refresh: RwSignal::new(()),
        }
    }

    pub fn status(self, hash: String) -> Memo<Option<Request>> {
        let hash = hash.to_ascii_lowercase();
        Memo::new(move |_| self.by_hash.with(|m| m.get(&hash).copied()))
    }

    pub fn reconcile(self, rows: &[Value]) {
        self.by_hash.update(|m| {
            m.retain(|hash, request| {
                *request == Request::Sending
                    // The Home response is capped. Omission is not proof of recovery.
                    || !rows.iter().any(|row| {
                        s_field(row, &["info_hash"]).eq_ignore_ascii_case(hash)
                            && s_field(row, &["state"]) != "Stalled"
                    })
            });
        });
    }

    pub fn send(self, hash: &str) {
        if !self.app.current_session() || !self.writable.get_untracked() || !valid_hash(hash) {
            return;
        }
        let hash = hash.to_ascii_lowercase();
        if self
            .by_hash
            .with_untracked(|m| matches!(m.get(&hash), Some(Request::Sending | Request::Sent)))
        {
            return;
        }
        self.by_hash.update(|m| {
            m.insert(hash.clone(), Request::Sending);
        });
        spawn_req_res(
            "POST",
            transfer_ep(&hash, "/reannounce"),
            Some(json!({})),
            Box::new(move |result| {
                if !self.app.current_session() {
                    return;
                }
                let confirmed = result.is_ok_and(|v| {
                    b_field(&v, &["ok"]) && s_field(&v, &["info_hash"]).eq_ignore_ascii_case(&hash)
                });
                let state = if confirmed {
                    Request::Sent
                } else {
                    Request::Unconfirmed
                };
                let _ = self.by_hash.try_update(|m| m.insert(hash.clone(), state));
                // Permit a fresh, explicit request after a cooldown. Elapsed
                // time never sends a request or treats it as successful.
                if state == Request::Sent {
                    set_timeout(
                        move || {
                            if self.app.current_session() {
                                let _ = self.by_hash.try_update(|m| {
                                    if m.get(&hash) == Some(&Request::Sent) {
                                        m.remove(&hash);
                                    }
                                });
                            }
                        },
                        std::time::Duration::from_secs(300),
                    );
                }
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

pub(crate) fn valid_hash(hash: &str) -> bool {
    matches!(hash.len(), 40 | 64) && hash.bytes().all(|b| b.is_ascii_hexdigit())
}

// Only qBittorrent supplies map locations per torrent. The Globe endpoint
// accepts v1 hashes, while the inspector can also open a v2 hash.
pub(super) fn supports_globe(backend: &str, hash: &str) -> bool {
    backend.eq_ignore_ascii_case("qbittorrent") && hash.len() == 40 && valid_hash(hash)
}

pub(super) fn supports_tab(backend: &str, tab: &str) -> bool {
    match tab {
        "general" | "files" => true,
        "limits" | "peers" => backend.eq_ignore_ascii_case("qbittorrent"),
        "trackers" => {
            backend.eq_ignore_ascii_case("qbittorrent")
                || backend.eq_ignore_ascii_case("transmission")
        }
        _ => false,
    }
}

/// The main panel refreshes independently of the editable client tools.
pub(super) fn overview(data: &Value) -> AnyView {
    let info = &data["info"];
    let row = TransferRow::from_value(info);
    let (tone, icon, label) = if row.state.eq_ignore_ascii_case("completed") {
        ("ok", IconKind::Check, "complete".to_string())
    } else {
        transfer_status_visual(&row.state, &row.client_state)
    };
    let mut client = match row.backend.as_str() {
        "qbittorrent" => "qBittorrent",
        "transmission" => "Transmission",
        "usenet" => "Usenet",
        "monarr_swarm" => "Mycelium",
        other => other,
    }
    .to_string();
    if !row.instance_id.is_empty() && !client.eq_ignore_ascii_case(&row.instance_id) {
        client = crate::api::sbuf!(client, " · ", row.instance_id);
    }
    let mut stats = vec![
        d::el2(
            "kv-item",
            d::div_s("kv-key", "Status"),
            hk::badge_icon(tone, label, icon),
        ),
        kv_item("Client", "kv-val sensitive-text brk-word", client),
        kv_item("Downloaded", "kv-val mono", fmt_bytes(row.downloaded_bytes)),
    ];
    if row.backend != "usenet" {
        stats.extend([
            kv_item("Uploaded", "kv-val mono", fmt_bytes(row.uploaded_bytes)),
            kv_item("Share ratio", "kv-val mono", fmt_fixed2(row.ratio)),
            kv_item("Time seeding", "kv-val mono", fmt_duration(row.seed_secs)),
        ]);
    }
    let mut body = vec![d::el("kv-grid", stats)];
    let verification = row.verification.description();
    if !verification.is_empty() {
        body.push(d::div_s("field-hint", verification));
    }
    let mut paths = vec![pk::kv_line(
        "Save folder · ",
        "mono sensitive-text",
        "overflow-wrap:anywhere;",
        str_or_dash(row.save_path.clone()),
    )];
    for (label, key) in [("Category · ", "category"), ("Tags · ", "tags")] {
        push_kv_if(
            &mut paths,
            label,
            "sensitive-text",
            "overflow-wrap:anywhere;",
            metrics::cell_text(&row, key),
        );
    }
    if supports_tab(&row.backend, "trackers") {
        paths.push(pk::kv_line(
            if row.is_private {
                "Private tracker · "
            } else {
                "Tracker · "
            },
            "sensitive-text",
            "overflow-wrap:anywhere;",
            str_or_dash(s_field(info, &["tracker_domain", "tracker_host"]).to_string()),
        ));
    }
    body.push(d::el("subbox stack g-6", paths));
    d::el("stack", body)
}

pub(super) fn release_details(data: &Value) -> AnyView {
    let info = &data["info"];
    let row = TransferRow::from_value(info);
    let mut paths = Vec::new();
    for job in row.jobs() {
        paths.push(pk::kv_line(
            "Job ID · ",
            "mono sensitive-text",
            "overflow-wrap:anywhere;",
            job.into(),
        ));
    }
    for (label, value) in [
        ("Content path · ", s_field(data, &["content_path"])),
        (
            "Info hash v2 · ",
            s_field(data, &["info_hash_v2", "infohash_v2"]),
        ),
        ("Tracker status · ", s_field(info, &["tracker_status"])),
        ("Created by · ", s_field(data, &["created_by"])),
        ("Comment · ", s_field(data, &["comment"])),
    ] {
        push_kv_if(
            &mut paths,
            label,
            "sensitive-text",
            "overflow-wrap:anywhere;",
            value.to_owned(),
        );
    }
    let piece_size = i_field(data, &["piece_size"]).max(0) as u64;
    let wasted = i_field(data, &["total_wasted"]).max(0) as u64;
    if piece_size > 0 || wasted > 0 {
        paths.push(pk::kv_line(
            "Piece size / wasted · ",
            "mono",
            "",
            crate::api::sbuf!(fmt_bytes(piece_size), " / ", fmt_bytes(wasted)),
        ));
    }
    let pieces = |key| i_field(data, &[key]).max(i_field(info, &[key])).max(0);
    if pieces("pieces_num") > 0 {
        paths.push(pk::kv_line(
            "Pieces · ",
            "mono",
            "",
            crate::api::sbuf!(pieces("pieces_have"), " / ", pieces("pieces_num")),
        ));
    }
    d::el("stack g-6", paths)
}

#[derive(Clone, Copy)]
pub(crate) struct Inspector {
    pub(super) hash: RwSignal<Option<String>>,
    pub(super) data: RwSignal<Value>,
    pub(super) diag: RwSignal<Value>,
    pub(super) tab: RwSignal<String>,
    pub(super) requests: PeerRequests,
}

impl Inspector {
    pub fn new(requests: PeerRequests) -> Self {
        Self {
            hash: RwSignal::new(None),
            data: d::sig_null(),
            diag: d::sig_null(),
            tab: d::sig_str("general"),
            requests,
        }
    }

    pub fn open(self, hash: String, tab: &'static str) {
        if self.hash.try_set(Some(hash)).is_some() {
            return;
        }
        self.data.set(Value::Null);
        self.diag.set(Value::Null);
        self.tab.set(tab.into());
    }

    // Home can inspect a torrent without navigating away or loading a full
    // queue. Usenet controls still require an independently matched queue row.
    pub fn on_home(self, app: AppState) -> AnyView {
        let admin = expect_context::<crate::AdminViews>();
        let last_esc = RwSignal::new(app.escape_tick.get_untracked());
        k::effect(Box::new(move || {
            let cur = app.escape_tick.get();
            if cur != last_esc.get_untracked() {
                last_esc.set(cur);
                self.hash.set(None);
            }
        }));
        k::effect(Box::new(move || {
            if !app.module_active("bt-external") {
                self.hash.set(None);
            }
        }));
        d::dyn_v(move || {
            let Some(hash) = self.hash.get() else {
                return d::empty();
            };
            if let Some(pending) = admin.pending() {
                let close = move || self.hash.set(None);
                return k::modal_shell(
                    "backdrop",
                    "modal-card narrow",
                    "Transfer details".into(),
                    Box::new(close),
                    vec![
                        crate::components::dom::h3_s("", "Transfer details"),
                        d::btn("btn", "Close", close),
                    ],
                    vec![pending],
                    None,
                );
            }
            if let Ok(timer) = set_interval_with_handle(
                move || {
                    if document_is_visible()
                        && !inspecting()
                        && self.data.with_untracked(|v| v.get("info").is_some())
                    {
                        if let Some(h) = self.hash.get_untracked() {
                            refresh_inspector(h, self.hash, self.data, self.diag);
                        }
                    }
                },
                std::time::Duration::from_secs(2),
            ) {
                on_cleanup(move || timer.clear());
            }
            transfer_inspector_drawer(app, hash, None, self)
        })
    }
}

pub(super) fn checked_transfer(
    reply: Result<Value, crate::api::ApiError>,
    hash: &str,
    instance: Option<&str>,
) -> Value {
    let reason = match reply {
        Ok(v) => {
            if v.get("info").is_some_and(|info| {
                s_field(info, &["info_hash"]).eq_ignore_ascii_case(hash)
                    && instance.is_none_or(|id| s_field(info, &["instance_id"]) == id)
            }) {
                return v;
            }
            "The transfer changed. Check the client and reopen it from the queue."
        }
        Err(e) => match e.status {
            401 | 403 => "You do not have access to this transfer.",
            404 | 410 => {
                "This transfer is no longer in the queue. Check History for the import result."
            }
            409 => "Several clients match this transfer. Check their queues before trying again.",
            _ if e.message.to_ascii_lowercase().contains("multiple") => {
                "Multiple clients match this hash. No transfer selected."
            }
            _ => "Transfer lookup failed. Check client connectivity and try again.",
        },
    };
    json!({"inspect_error":reason})
}

pub(super) fn retry_panel(reason: &str, retry: impl Fn() + 'static) -> AnyView {
    crate::components::dom::el2(
        "stack",
        d::div_t("field-hint", reason.to_string()),
        d::btn("btn sm", "Retry lookup", retry),
    )
}

pub(crate) fn transfer_preview(
    hash: String,
    instance: Option<String>,
    index: Option<usize>,
) -> AnyView {
    if !valid_hash(&hash) {
        return crate::components::dom::div_s(
            "field-hint",
            "No torrent hash recorded. Live inspection unavailable.",
        );
    }
    let data = d::sig_null();
    let refresh = RwSignal::new(0u32);
    k::effect(Box::new(move || {
        let ticket = refresh.get();
        let h = hash.clone();
        let client = instance.clone();
        spawn_req_res(
            "GET",
            transfer_ep(&h, ""),
            None,
            Box::new(move |res| {
                if refresh.try_get_untracked() == Some(ticket) {
                    let _ = data.try_set(checked_transfer(res, &h, client.as_deref()));
                }
            }),
        );
    }));
    d::dyn_v(move || {
        let v = data.get();
        if let Some(reason) = v.get("inspect_error").and_then(Value::as_str) {
            return retry_panel(reason, move || {
                data.set(Value::Null);
                refresh.update(|n| *n += 1);
            });
        }
        let Some(info) = v.get("info") else {
            return crate::components::dom::div_s("field-hint", "Checking transfer…");
        };
        let mut items = vec![
            crate::components::dom::div_s("field-label", "Live transfer · Read only"),
            sk::sensitive(s_field(info, &["name"]).to_string()),
            sk::sensitive(s_field(info, &["instance_id"]).to_string()),
            d::div_t(
                "field-hint",
                format!(
                    "{} · {} · {}% downloaded",
                    s_field(info, &["state"]),
                    fmt_bytes(i_field(info, &["total_bytes"]).max(0) as u64),
                    fmt_fixed1(norm_pct(f_field(info, &["progress"])))
                ),
            ),
        ];
        let files = arr_field(info, &["files"]);
        let matched: Vec<_> = files
            .iter()
            .filter(|file| {
                index.is_none_or(|slot| {
                    file.get("index").and_then(Value::as_u64) == Some(slot as u64)
                })
            })
            .collect();
        if matched.is_empty() || (index.is_some() && matched.len() != 1) {
            items.push(crate::components::dom::div_s(
                "field-hint",
                "File detail unavailable or ambiguous.",
            ));
        } else {
            for file in matched {
                items.push(crate::components::dom::el3(
                    "flex wrap",
                    sk::sensitive(s_field(file, &["path"]).to_string()),
                    d::div_t(
                        "field-hint",
                        fmt_bytes(i_field(file, &["size_bytes"]).max(0) as u64),
                    ),
                    verification::file_badge(file),
                ));
            }
        }
        d::el("stack", items)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspector_only_offers_sections_reported_by_the_client() {
        for backend in ["usenet", "monarr_swarm", "transmission", "qbittorrent"] {
            assert!(supports_tab(backend, "general"));
            assert!(supports_tab(backend, "files"));
            assert_eq!(supports_tab(backend, "limits"), backend == "qbittorrent");
            assert_eq!(supports_tab(backend, "peers"), backend == "qbittorrent");
            assert_eq!(
                supports_tab(backend, "trackers"),
                matches!(backend, "qbittorrent" | "transmission")
            );
        }
        for tab in ["peers", "limits", "trackers"] {
            assert!(supports_tab("qBittorrent", tab));
        }
    }

    #[test]
    fn globe_shortcuts_require_a_mappable_transfer() {
        let hash = "A".repeat(40);
        for backend in ["qbittorrent", "qBittorrent"] {
            assert!(supports_globe(backend, &hash));
            assert!(!supports_globe(backend, &"b".repeat(64)));
            assert!(!supports_globe(backend, &"z".repeat(40)));
        }
        for backend in ["usenet", "monarr_swarm", "transmission", ""] {
            assert!(!supports_globe(backend, &hash));
        }
    }

    #[test]
    fn mismatched_transfer_cannot_open_actions() {
        let payload = json!({"info":{"info_hash":"ABC", "instance_id":"a"}});
        assert!(checked_transfer(Ok(payload.clone()), "abc", Some("a"))
            .get("info")
            .is_some());
        assert!(checked_transfer(Ok(payload.clone()), "abc", Some("b"))
            .get("info")
            .is_none());
        assert!(checked_transfer(Ok(payload), "def", None)
            .get("info")
            .is_none());
    }
}
