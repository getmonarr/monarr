//! Client logs are read-only. Hide exact records within this open dialog only.
//! IDs alone are insufficient because qBittorrent restarts its numbering.
use super::*;
use std::collections::BTreeSet;

type Hidden = BTreeMap<(String, String), BTreeSet<String>>;

#[derive(Clone, Copy)]
pub(super) struct LogView {
    hidden: RwSignal<Hidden>,
    reason: RwSignal<String>,
    reveal: RwSignal<bool>,
}

fn local_stamp(seconds: i64) -> String {
    if seconds <= 0 {
        return "Time unknown".into();
    }
    let stamp = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(seconds as f64 * 1000.0));
    if !stamp.get_time().is_finite() {
        return "Time unknown".into();
    }
    format!(
        "{}-{:02}-{:02} {:02}:{:02}:{:02}",
        stamp.get_full_year(),
        stamp.get_month() + 1,
        stamp.get_date(),
        stamp.get_hours(),
        stamp.get_minutes(),
        stamp.get_seconds()
    )
}

fn groups<'a>(rows: &'a [Value], reason: &str) -> BTreeMap<&'a str, Vec<&'a Value>> {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for row in rows {
        if reason.is_empty() || reason == s_field(row, &["reason"]) {
            groups.entry(s_field(row, &["ip"])).or_default().push(row);
        }
    }
    for entries in groups.values_mut() {
        crate::api::sort_slice_by_key(entries, |e| std::cmp::Reverse(i_field(e, &["timestamp"])));
    }
    groups
}

impl LogView {
    pub(super) fn new() -> Self {
        Self {
            hidden: RwSignal::new(Hidden::new()),
            reason: d::sig_str(""),
            reveal: d::sig_bool(false),
        }
    }

    pub(super) fn reset(self) {
        self.hidden.set(Hidden::new());
        self.reset_filter();
    }

    pub(super) fn reset_filter(self) {
        self.reason.set(String::new());
        self.reveal.set(false);
    }

    pub(super) fn render(
        self,
        id: String,
        kind: RwSignal<String>,
        logs: &Value,
        rules: &Value,
    ) -> Vec<AnyView> {
        let key = (id, kind.get());
        let peers = key.1 == "peers";
        let mut out = vec![d::segmented(
            vec![("main", "Application"), ("peers", "Peer events")],
            kind,
        )];
        if peers {
            out.push(crate::components::dom::div_s("field-hint", "Historical events only. A past block does not identify the rule or prove a peer is still blocked. Review current rules in Settings."));
            let summary = if rules.is_null() {
                "Checking current rules…".into()
            } else if rules.get("load_error").is_some() {
                "Current rules unavailable. Refresh to retry.".into()
            } else {
                let filter = match rules["ip_filter_enabled"].as_bool() {
                    Some(true) => "on",
                    Some(false) => "off",
                    None => "unknown",
                };
                let manual = rules["banned_ips"]
                    .as_str()
                    .map(|v| {
                        v.lines()
                            .filter(|s| !s.trim().is_empty())
                            .count()
                            .to_string()
                    })
                    .unwrap_or_else(|| "unknown".into());
                format!("Client settings · Checked {} local · File filter {filter} · Manual bans {manual}",
                        local_stamp(i_field(rules,&["checked_at"])))
            };
            out.push(d::div_t("field-hint", summary));
        }
        if logs.is_null() || logs.get("load_error").is_some() || b_field(logs, &["restricted"]) {
            let message = if logs.is_null() {
                "Loading events…"
            } else if b_field(logs, &["restricted"]) {
                "Log access restricted. Events are unavailable."
            } else {
                s_field(logs, &["load_error"])
            };
            out.push(d::div_t("field-hint", message.into()));
            return out;
        }
        let all = arr_field(logs, &["entries"]);
        let hidden = self
            .hidden
            .with(|m| m.get(&key).cloned().unwrap_or_default());
        let visible: Vec<_> = all
            .iter()
            .filter(|e| !hidden.contains(&e.to_string()))
            .cloned()
            .collect();
        let mut actions = vec![];
        if !visible.is_empty() {
            let keys = key.clone();
            let ids: Vec<_> = visible.iter().map(ToString::to_string).collect();
            actions.push(d::btn("btn xs", "Clear view", move || {
                self.hidden.update(|m| {
                    m.entry(keys.clone())
                        .or_default()
                        .extend(ids.iter().cloned())
                });
                self.reason.set(String::new());
            }));
        }
        if !hidden.is_empty() {
            actions.push(d::btn("btn xs", "Undo clear", move || {
                self.hidden.update(|m| {
                    m.remove(&key);
                });
            }));
        }
        if !actions.is_empty() {
            actions.push(crate::components::dom::span_s(
                "field-hint",
                "Clearing this view hides the loaded events. History and rules stay intact.",
            ));
            out.push(d::el("flex wrap", actions));
        }
        if visible.is_empty() {
            out.push(crate::components::dom::div_s(
                "field-hint",
                "No events to show.",
            ));
        } else if peers {
            let reasons: BTreeSet<_> = visible
                .iter()
                .map(|e| s_field(e, &["reason"]))
                .filter(|s| !s.is_empty())
                .collect();
            let opts: Vec<(String, String)> =
                std::iter::once((String::new(), "All reasons".to_string()))
                    .chain(reasons.into_iter().map(|s| (s.to_string(), s.to_string())))
                    .collect();
            let reason_sig = self.reason;
            let opts_for_sel = opts.clone();
            out.push(crate::components::dom::el2(
                "flex wrap",
                d::select_ex(
                    "",
                    "input-sm",
                    "Filter by reason",
                    Box::new(move || reason_sig.get()),
                    Box::new(move |v| reason_sig.set(v)),
                    Box::new(move || opts_for_sel.clone()),
                ),
                d::checkbox_row("check-row", "Reveal addresses", self.reveal),
            ));
            let grouped = groups(&visible, &self.reason.get());
            let count = grouped
                .values()
                .flatten()
                .filter(|e| b_field(e, &["blocked"]))
                .count();
            let event = if count == 1 { "event" } else { "events" };
            let noun = if grouped.len() == 1 {
                "address"
            } else {
                "addresses"
            };
            out.push(d::strong_t(format!(
                "{count} blocked {event} · {} {noun}",
                grouped.len()
            )));
            for (n, (peer, items)) in grouped.into_iter().enumerate() {
                let label = if self.reveal.get() {
                    peer.to_owned()
                } else {
                    format!("Peer {}", n + 1)
                };
                let last = items[0];
                let reason = s_field(last, &["reason"]);
                let summary = format!(
                    "{label} · {} events · Last {} local · {}",
                    items.len(),
                    local_stamp(i_field(last, &["timestamp"])),
                    if reason.is_empty() {
                        "Unknown reason"
                    } else {
                        reason
                    }
                );
                let events = items
                    .into_iter()
                    .map(|e| {
                        d::div_t(
                            "field-hint sensitive-text",
                            format!(
                                "{} · {} · {}",
                                local_stamp(i_field(e, &["timestamp"])),
                                if b_field(e, &["blocked"]) {
                                    "Blocked"
                                } else {
                                    "Peer event"
                                },
                                or_dash(s_field(e, &["reason"]))
                            ),
                        )
                    })
                    .collect();
                out.push(d::details_box(
                    "subbox",
                    "",
                    d::span_t("sensitive-text", summary),
                    events,
                ));
            }
        } else {
            let rows = visible
                .iter()
                .rev()
                .map(|e| {
                    d::tr_cells(vec![
                        d::td_t("", local_stamp(i_field(e, &["timestamp"]))),
                        d::td_t("", s_field(e, &["kind"]).into()),
                        d::td_t("sensitive-text fs-12", s_field(e, &["message"]).into()),
                    ])
                })
                .collect();
            out.push(d::table_wrap(
                &["Time (local)", "Level", "Message"],
                "",
                rows,
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn peer_events_group_and_restart_does_not_hide_new_activity() {
        let mut rows = Vec::new();
        for (peer, count) in [24, 23, 16, 13, 6, 6, 4, 3].into_iter().enumerate() {
            for _ in 0..count {
                rows.push(json!({"ip":peer.to_string(),"id":rows.len(),"timestamp":100,"reason":"filter","blocked":true}));
            }
        }
        let compact = groups(&rows, "filter");
        assert_eq!(compact.len(), 8);
        assert_eq!(compact.values().map(Vec::len).sum::<usize>(), 95);
        assert!(groups(&rows, "unknown").is_empty());
        let mut restarted = rows[0].clone();
        restarted["timestamp"] = json!(110);
        let hidden: BTreeSet<_> = rows.iter().map(ToString::to_string).collect();
        assert!(!hidden.contains(&restarted.to_string()));
    }
}
