use super::*;
use std::collections::BTreeSet;

const ENDPOINT: &str = "/api/v1/auth/plex/friends";
const LIMIT: usize = 500;
const UNKNOWN: &str = "Couldn’t confirm which accounts were created. Check Users below before reviewing Plex friends again.";
const TOKEN: &str =
    "Link your Plex administrator account in Manage → Plex, then review friends again.";

struct Friend {
    id: String,
    username: String,
}

enum Step {
    Start,
    Loading,
    Choose(Vec<Friend>, u64),
    Creating,
    Notice(String),
}

pub(super) fn render(app: AppState) -> AnyView {
    let step = RwSignal::new(Step::Start);
    d::details_box(
        "work-disclosure",
        "",
        d::text("Import Plex friends"),
        vec![d::dyn_v(move || {
            if app.incognito.get() {
                return d::div_s(
                    "field-hint",
                    "Turn off Private mode to review Plex friends.",
                );
            }
            step.with(|current| match current {
                Step::Choose(friends, skipped) => choices(app, step, friends, *skipped),
                Step::Creating => status("Creating requester accounts…".into()),
                Step::Loading => status("Loading Plex friends…".into()),
                Step::Start | Step::Notice(_) => d::el2(
                    "stack g-8 maxw-340",
                    if let Step::Notice(message) = current {
                        status(message.clone())
                    } else {
                        d::div_s("field-hint", "Choose who gets a requester account. Reviewing the list creates no accounts.")
                    },
                    d::btn("btn sm", "Review Plex friends", move || review(app, step)),
                ),
            })
        })],
    )
}

fn status(message: String) -> AnyView {
    d::el_role(
        "field-hint",
        "status",
        String::new(),
        false,
        vec![d::text_s(message)],
    )
}

fn review(app: AppState, step: RwSignal<Step>) {
    if app.incognito.get_untracked()
        || !step.with_untracked(|s| matches!(s, Step::Start | Step::Notice(_)))
    {
        return;
    }
    step.set(Step::Loading);
    run_api(
        "GET",
        ENDPOINT.into(),
        Value::Null,
        Box::new(move |v| {
            let next = if app.incognito.get_untracked() {
                Step::Start
            } else {
                parse_review(&v).unwrap_or_else(|| {
                    Step::Notice("Couldn’t read the Plex list. Review it again.".into())
                })
            };
            let _ = step.try_set(next);
        }),
        Box::new(move |error| {
            let message = if error.contains("Plex admin token not configured") {
                TOKEN
            } else {
                "Couldn’t load friends. Check the connection and access token in Manage → Plex."
            };
            let _ = step.try_set(Step::Notice(message.into()));
        }),
        None,
    );
}

fn parse_review(v: &Value) -> Option<Step> {
    let skipped = v["skipped"].as_u64()?;
    let mut friends = Vec::new();
    let mut ids = BTreeSet::new();
    for row in v["friends"].as_array()? {
        let id = row["id"].as_str()?;
        let username = row["username"].as_str()?;
        if id.trim().is_empty() || username.trim().is_empty() || !ids.insert(id.trim()) {
            return None;
        }
        friends.push(Friend {
            id: id.into(),
            username: username.into(),
        });
    }
    if friends.is_empty() {
        return Some(Step::Notice(format!(
            "No Plex friends available to add. Skipped {skipped}."
        )));
    }
    Some(Step::Choose(friends, skipped))
}

fn choices(app: AppState, step: RwSignal<Step>, friends: &[Friend], skipped: u64) -> AnyView {
    let selected = RwSignal::new(BTreeSet::<usize>::new());
    let count = move || selected.with(BTreeSet::len);
    let filter = d::sig_str("");
    let query = Memo::new(move |_| filter.get().trim().to_lowercase());
    let mut body = vec![d::div_t(
        "field-hint",
        format!(
            "Choose who gets a requester account. Signing in requires access to this Plex server. {} available · {skipped} skipped",
            friends.len()
        ),
    )];
    if friends.len() > 10 {
        body.push(d::input_aria(
            "search",
            "input-sm w-full",
            "Filter Plex friends",
            "Filter Plex friends",
            filter,
            None,
        ));
    }
    let rows = friends.iter().enumerate().map(|(index, friend)| {
        let label = friend.username.clone();
        let name = label.to_lowercase();
        let checked = move || selected.with(|set| set.contains(&index));
        view! {
            <label class="check-row brk-word mw-0 shrink-0" hidden=move || !checked() && !query.with(|q| name.contains(q))>
                <input type="checkbox" class="shrink-0"
                    prop:checked=checked
                    disabled=move || !checked() && count() == LIMIT
                    on:change=move |ev| selected.update(|set| {
                        if event_target_checked(&ev) {
                            if set.len() < LIMIT {
                                set.insert(index);
                            }
                        } else {
                            set.remove(&index);
                        }
                    })
                />
                <span class="mw-0">{label}</span>
            </label>
        }.into_any()
    }).collect();
    body.push(d::el("stack g-4 scroll-sm ofy-auto", rows));
    body.push(d::dyn_v(move || {
        let n = count();
        if n == LIMIT {
            status(format!(
                "Limit reached. Create up to {LIMIT} accounts at a time."
            ))
        } else if !query.with(String::is_empty) {
            let filter = query.get();
            let found = step.with(|s| match s {
                Step::Choose(list, _) => list
                    .iter()
                    .any(|f| f.username.to_lowercase().contains(&filter)),
                _ => false,
            });
            if found {
                status("Selected friends stay visible while you filter.".into())
            } else {
                status("No matching friends. Clear the filter to see everyone.".into())
            }
        } else {
            d::empty()
        }
    }));
    body.push(d::btn_dyn(
        || "btn sm primary",
        move || count() == 0,
        move || match count() {
            0 => "Create requester accounts".into(),
            1 => "Create 1 requester account".into(),
            n => format!("Create {n} requester accounts"),
        },
        move || selected.with_untracked(|set| create(app, step, set)),
    ));
    body.push(d::btn("btn sm", "Cancel", move || step.set(Step::Start)));
    d::el("stack g-8 maxw-340", body)
}

fn create(app: AppState, step: RwSignal<Step>, selected: &BTreeSet<usize>) {
    let count = selected.len();
    if app.incognito.get_untracked() || !(1..=LIMIT).contains(&count) {
        return;
    }
    let Some(friends) = step.with_untracked(|s| {
        let Step::Choose(list, _) = s else {
            return None;
        };
        selected
            .iter()
            .map(|index| {
                let friend = list.get(*index)?;
                Some(json!({"id": friend.id, "username": friend.username}))
            })
            .collect::<Option<Vec<Value>>>()
    }) else {
        return;
    };
    // Discard the selection before sending. Even an ambiguous response needs a new review.
    step.set(Step::Creating);
    run_api(
        "POST",
        ENDPOINT.into(),
        json!({"friends": friends}),
        Box::new(move |v| {
            let message = result_message(&v, count as u64).unwrap_or_else(|| UNKNOWN.into());
            let _ = step.try_set(Step::Notice(message));
        }),
        Box::new(move |error| {
            let message = if error.contains("Plex friends changed") {
                "The Plex friends list changed. Review it again before creating accounts."
            } else if error.contains("Plex admin token not configured") {
                TOKEN
            } else {
                UNKNOWN
            };
            let _ = step.try_set(Step::Notice(message.into()));
        }),
        Some(Box::new(move || app.trigger_refresh())),
    );
}

fn result_message(v: &Value, requested: u64) -> Option<String> {
    let imported = v["imported"].as_u64()?;
    let skipped = v["skipped"].as_u64()?;
    let failed = v["failed"].as_u64()?;
    if imported.checked_add(skipped)?.checked_add(failed)? != requested {
        return None;
    }
    let mut result = format!("Created {imported} · Skipped {skipped} · Failed {failed}");
    if failed > 0 {
        result.push_str(". Check Users below before reviewing the list again.");
    }
    Some(result)
}
