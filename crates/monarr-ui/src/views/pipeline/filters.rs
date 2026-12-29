use super::*;
use std::collections::BTreeMap;

#[derive(Clone, Copy)]
pub(super) struct Filters {
    pub(super) state: RwSignal<String>,
    pub(super) category: RwSignal<String>,
    pub(super) tag: RwSignal<String>,
    pub(super) tracker: RwSignal<String>,
}

impl Filters {
    pub(super) fn new() -> Self {
        Self {
            state: hk::sig_str("all"),
            category: hk::sig_str("all"),
            tag: hk::sig_str("all"),
            tracker: hk::sig_str("all"),
        }
    }

    pub(super) fn clear(self) {
        for filter in [self.state, self.category, self.tag, self.tracker] {
            filter.set("all".into());
        }
    }

    pub(super) fn active(self) -> bool {
        [self.state, self.category, self.tag, self.tracker]
            .into_iter()
            .any(|filter| filter.with(|value| value != "all"))
    }

    pub(super) fn selected(self) -> Selected {
        Selected {
            state: self.state.get(),
            category: self.category.get(),
            tag: self.tag.get(),
            tracker: self.tracker.get(),
        }
    }

    pub(super) fn sidebar(
        self,
        transfers: RwSignal<Vec<Arc<TransferRow>>>,
        scroll_top: RwSignal<f64>,
    ) -> AnyView {
        let groups = [
            (Group::Status, self.state),
            (Group::Categories, self.category),
            (Group::Tags, self.tag),
            (Group::Trackers, self.tracker),
        ]
        .into_iter()
        .map(|(group, selected)| group.section(transfers, selected, scroll_top))
        .collect::<Vec<_>>();
        view! { <aside class="queue-sidebar" aria-label="Transfer filters">{groups}</aside> }
            .into_any()
    }
}

// Read each signal once per queue update, outside the row loop. Named values
// start with '=' so a real tag called "all" is distinct from the reset option.
pub(super) struct Selected {
    state: String,
    category: String,
    tag: String,
    tracker: String,
}

impl Selected {
    pub(super) fn matches(&self, row: &TransferRow) -> bool {
        self.category
            .strip_prefix('=')
            .is_none_or(|name| row.category == name)
            && self
                .tracker
                .strip_prefix('=')
                .is_none_or(|name| row.tracker == name)
            && self.tag.strip_prefix('=').is_none_or(|name| {
                if name.is_empty() {
                    row.visible_tags().next().is_none()
                } else {
                    row.visible_tags().any(|tag| tag == name)
                }
            })
            && (self.state == "all" || transfer_matches_state(row, &self.state))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    Status,
    Categories,
    Tags,
    Trackers,
}

impl Group {
    fn counts(self, rows: &[Arc<TransferRow>]) -> BTreeMap<String, usize> {
        let mut tally = BTreeMap::<&str, usize>::new();
        for row in rows {
            let key = match self {
                Self::Status => {
                    if needs_attention(row) {
                        *tally.entry("attention").or_default() += 1;
                    }
                    if row.dl > 0 || row.ul > 0 {
                        *tally.entry("active").or_default() += 1;
                    }
                    if row.pct >= 100. {
                        *tally.entry("completed").or_default() += 1;
                    }
                    match transfer_bucket(&row.state, &row.client_state) {
                        TransferBucket::StalledDl => {
                            *tally.entry("stalled_dl").or_default() += 1;
                            "downloading"
                        }
                        TransferBucket::Downloading => "downloading",
                        TransferBucket::Seeding => {
                            if row.ul == 0 {
                                *tally.entry("idle_seed").or_default() += 1;
                            }
                            "seeding"
                        }
                        TransferBucket::Paused => "paused",
                        TransferBucket::Error => "error",
                        TransferBucket::Checking => "checking",
                        TransferBucket::Queued => "queued",
                    }
                }
                Self::Categories => &row.category,
                Self::Trackers => &row.tracker,
                Self::Tags => {
                    let mut unique = BTreeSet::new();
                    for tag in row.visible_tags() {
                        if unique.insert(tag) {
                            *tally.entry(tag).or_default() += 1;
                        }
                    }
                    if !unique.is_empty() {
                        continue;
                    }
                    ""
                }
            };
            *tally.entry(key).or_default() += 1;
        }
        let mut counts = BTreeMap::new();
        for (name, count) in tally {
            let key = if self == Self::Status {
                name.to_owned()
            } else {
                crate::api::sbuf!("=", name)
            };
            counts.insert(key, count);
        }
        counts.insert("all".into(), rows.len());
        counts
    }

    fn section(
        self,
        transfers: RwSignal<Vec<Arc<TransferRow>>>,
        selected: RwSignal<String>,
        scroll_top: RwSignal<f64>,
    ) -> AnyView {
        let (title, missing) = match self {
            Self::Status => ("Status", ""),
            Self::Categories => ("Categories", "Uncategorized"),
            Self::Tags => ("Tags", "Untagged"),
            Self::Trackers => ("Trackers", "No tracker"),
        };
        let counts = Memo::new(move |_| transfers.with(|rows| self.counts(rows)));
        let options = move || {
            if self == Self::Status {
                return state_filter_options();
            }
            counts.with(|map| {
                let mut entries = vec![("all".into(), "All".into()), ("=".into(), missing.into())];
                for key in map.keys() {
                    if let Some(name) = key.strip_prefix('=').filter(|s| !s.is_empty()) {
                        entries.push((key.clone(), name.into()));
                    }
                }
                // Keep a selected value visible even when its last row disappears.
                let current = selected.get();
                if let Some(name) = current.strip_prefix('=').filter(|s| !s.is_empty()) {
                    if !map.contains_key(&current) {
                        entries.push((current.clone(), name.into()));
                    }
                }
                entries
            })
        };
        view! {
            <details open>
                <summary>{title}</summary>
                <For each=options key=|(key, _)| key.clone() children=move |(key, label)| {
                    let pressed = key.clone();
                    let count = key.clone();
                    let icon = (self == Self::Status).then(|| status_icon(&key));
                    let is_sensitive = key.starts_with('=') && key.len() > 1;
                    let label_class = if is_sensitive {
                        "trunc sensitive-text"
                    } else {
                        "trunc"
                    };
                    let app = expect_context::<AppState>();
                    let tip = label.clone();
                    view! {
                        <button type="button" class="queue-filter"
                            aria-pressed=move || selected.with(|s| if s == &pressed {"true"} else {"false"})
                            on:click=move |_| {
                                selected.set(key.clone());
                                scroll_top.set(0.0);
                            }>
                            {icon}
                            <span class=label_class title=move || {
                                if is_sensitive && app.incognito.get() {
                                    None
                                } else {
                                    Some(tip.clone())
                                }
                            }>{label.clone()}</span>
                            <span class="queue-filter-count">
                                {move || counts.with(|m| m.get(&count).copied().unwrap_or_default())}
                            </span>
                        </button>
                    }
                }/>
            </details>
        }.into_any()
    }
}

fn status_icon(key: &str) -> AnyView {
    let (icon, color) = match key {
        "active" => (IconKind::Pipeline, "var(--accent-fg)"),
        "downloading" => (IconKind::Play, "var(--info-fg)"),
        "seeding" => (IconKind::Play, "var(--ok-fg)"),
        "idle_seed" => (IconKind::Clock, "var(--ok-fg)"),
        "completed" => (IconKind::Check, "var(--ok-fg)"),
        "attention" | "stalled_dl" => (IconKind::Warn, "var(--warn-fg)"),
        "paused" => (IconKind::Pause, "var(--ink-3)"),
        "queued" => (IconKind::Clock, "var(--ink-2)"),
        "checking" => (IconKind::Refresh, "var(--violet-fg)"),
        "error" => (IconKind::Alert, "var(--danger-fg)"),
        _ => (IconKind::Menu, "currentColor"),
    };
    view! { <span style:display="inline-flex" style:color=color>{sk::icon(icon, 14)}</span> }
        .into_any()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_and_combined_filters_match_the_rows_even_for_reserved_names() {
        let rows = [
            Arc::new(TransferRow::from_value(&json!({
                "state": "downloading", "client_state": "stalledDL",
                "tags": ["all", "all"], "category": "tv", "tracker_domain": "example.org"
            }))),
            Arc::new(TransferRow::from_value(&json!({
                "state": "seeding", "client_state": "stalledUP", "upload_rate_bps": 1, "tags": ["✓ Monarr Verified"]
            }))),
            Arc::new(TransferRow::from_value(
                &json!({"state":"error", "tags":["tv"]}),
            )),
        ];
        let status = Group::Status.counts(&rows);
        assert_eq!(status["attention"], 2);
        assert!(!transfer_matches_state(&rows[1], "attention"));
        for (name, _) in state_filter_options() {
            assert_eq!(
                status.get(&name).copied().unwrap_or_default(),
                rows.iter()
                    .filter(|row| transfer_matches_state(row, &name))
                    .count()
            );
        }
        let tags = Group::Tags.counts(&rows);
        assert_eq!(tags["all"], 3);
        assert_eq!(tags["=all"], 1);
        assert_eq!(tags["="], 1);
        let mut chosen = Selected {
            state: "downloading".into(),
            category: "=tv".into(),
            tag: "=all".into(),
            tracker: "=example.org".into(),
        };
        assert!(chosen.matches(&rows[0]));
        chosen.tag = "=".into();
        assert!(!chosen.matches(&rows[0]));
        assert!(!chosen.matches(&rows[1]));
        chosen.state = "active".into();
        chosen.category = "=".into();
        chosen.tracker = "=".into();
        assert!(chosen.matches(&rows[1]));
    }
}
