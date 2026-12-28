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
            "The returned transfer does not match this hash and client."
        }
        Err(e) => match e.status {
            401 | 403 => "You do not have access to this transfer.",
            404 | 410 => {
                "No current transfer found. This does not indicate whether import succeeded."
            }
            409 => "Transfer could not be uniquely identified across clients.",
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
