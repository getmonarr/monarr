//! How long to keep sharing, set by looking at what it touches. Every transfer
//! stands where its sharing time puts it. Move the line to see who still owes.
use crate::api::{arr_field, b_field, f_field, fmt_fixed2, i_field, s_field, spawn_req_cb};
use crate::components::dom as d;
use crate::json_lite::{json, Value};
use crate::state::{AppState, DangerConfirmReq};
use crate::views::overview::count;
use crate::views::pipeline::wall::Wall;
use leptos::prelude::*;
use std::collections::HashMap;
use std::sync::Arc;

const COLUMNS: usize = 64;
const RULES: &str = "/api/v1/guardian/rules/tracker";

#[derive(Clone, Debug, PartialEq)]
struct Rule {
    id: String,
    name: String,
    domain: String,
    hours: f64,
    ratio: f64,
    /// Paused rules, and rules that do not hold transfers back, protect nothing.
    holds: bool,
}

/// One transfer that has finished downloading.
#[derive(Clone, Debug, PartialEq)]
struct Dot {
    hash: String,
    hours: f64,
    ratio: f64,
}

#[derive(Clone, Debug, PartialEq)]
struct Shelf {
    rule: Rule,
    /// Sent back as it came, apart from the two numbers.
    record: Value,
    dots: Vec<Dot>,
    complete: bool,
    /// Whether any rule may hold a transfer back at all.
    enforced: bool,
}

/// This tracker sets its own floor for each kind of release. The audit does not
/// say which kind a transfer is, so counts under the higher floor are a minimum.
fn own_floor(domain: &str) -> Option<(f64, f64)> {
    let host = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    ["broadcasthe.net", "landof.tv"]
        .iter()
        .any(|d| host == *d || host.ends_with(&format!(".{d}")))
        .then_some((24.0, 120.0))
}

fn owes(dot: &Dot, domain: &str, hours: f64, ratio: f64) -> bool {
    let floor = own_floor(domain);
    let hours = floor.map_or(hours, |(least, _)| hours.max(least));
    // Without a ratio of its own, this tracker accepts one to one.
    let ratio = if floor.is_some() && ratio <= 0.0 {
        1.0
    } else {
        ratio
    };
    dot.hours < hours && (ratio <= 0.0 || dot.ratio < ratio)
}

fn shelves(rules: &Value, audit: &Value) -> Vec<Shelf> {
    let entries = arr_field(audit, &["entries"]);
    // Turned off for everything, no rule holds a transfer back.
    let enforced = audit.get("hnr_enforced").and_then(Value::as_bool) != Some(false);
    // The server uses the first rule that is on, in this order.
    let mut records: Vec<&Value> = arr_field(rules, &["tracker_rules"]).iter().collect();
    records.sort_by_key(|r| (!b_field(r, &["enabled"]), i_field(r, &["priority"])));
    let mut out: Vec<Shelf> = records
        .into_iter()
        .map(|record| {
            let domain = s_field(record, &["tracker_domain"]).to_string();
            let name = s_field(record, &["display_name"]);
            Shelf {
                rule: Rule {
                    id: s_field(record, &["id"]).into(),
                    name: if name.is_empty() {
                        domain.clone()
                    } else {
                        name.into()
                    },
                    hours: f_field(record, &["min_seed_hours"]).max(0.0),
                    ratio: f_field(record, &["min_ratio"]).max(0.0),
                    holds: enforced
                        && b_field(record, &["enabled"])
                        && b_field(record, &["enforce_hnr"]),
                    domain,
                },
                record: record.clone(),
                dots: Vec::new(),
                complete: super::guardian::complete_audit(audit),
                enforced,
            }
        })
        .collect();
    for entry in entries {
        // A download that is not finished has not started to share.
        if s_field(entry, &["classification"]) == "active_downloading" {
            continue;
        }
        let host = s_field(entry, &["tracker_domain"]).to_ascii_lowercase();
        if let Some(shelf) = out.iter_mut().find(|s| {
            let domain = s.rule.domain.trim_start_matches('.').to_ascii_lowercase();
            !domain.is_empty()
                && (host == domain
                    || host.ends_with(&format!(".{domain}"))
                    || (own_floor(&host).is_some() && own_floor(&domain).is_some()))
        }) {
            shelf.dots.push(Dot {
                hash: s_field(entry, &["info_hash"]).to_ascii_lowercase(),
                hours: f_field(entry, &["seed_time_hours"]).max(0.0),
                ratio: f_field(entry, &["ratio"]),
            });
        }
    }
    out.retain(|s| !s.dots.is_empty() && !s.rule.id.is_empty());
    out.sort_by_key(|s| std::cmp::Reverse(s.dots.len()));
    out
}

/// Time runs along the bottom so that each step is a multiple, not a sum: the
/// first days matter as much as the later months.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Scale {
    most: f64,
}

impl Scale {
    fn new(shelf: &Shelf) -> Self {
        let longest = shelf.dots.iter().map(|d| d.hours).fold(0.0, f64::max);
        Self {
            most: longest.max(shelf.rule.hours * 2.0).max(24.0 * 30.0) * 1.05,
        }
    }

    /// From 0 at no time to 1 at the longest.
    fn at(self, hours: f64) -> f64 {
        ((hours.max(0.0) / 6.0 + 1.0).ln() / (self.most / 6.0 + 1.0).ln()).clamp(0.0, 1.0)
    }

    /// Back to hours, rounded to a step a person would choose.
    fn hours(self, at: f64) -> f64 {
        let raw = ((self.most / 6.0 + 1.0).powf(at.clamp(0.0, 1.0)) - 1.0) * 6.0;
        let step = match raw {
            r if r < 72.0 => 1.0,
            r if r < 24.0 * 14.0 => 12.0,
            r if r < 24.0 * 90.0 => 24.0,
            _ => 24.0 * 7.0,
        };
        (raw / step).round() * step
    }

    /// The next step from here, so no key press is lost to rounding.
    fn nudge(self, hours: f64, by: f64) -> f64 {
        let start = self.at(hours);
        (1..=200)
            .map(|n| self.hours(start + by * f64::from(n) / 1000.0))
            .find(|next| (next - hours) * by > 0.01)
            .unwrap_or(hours)
    }
}

fn long(hours: f64) -> String {
    let days = hours / 24.0;
    if hours < 1.0 {
        "no time".into()
    } else if hours < 48.0 {
        format!("{} hours", hours.round() as i64)
    } else if (days - days.round()).abs() < 0.01 {
        format!("{} days", count(days.round() as u64))
    } else {
        let whole = days.floor();
        format!(
            "{whole} days {} hours",
            (hours - whole * 24.0).round() as i64
        )
    }
}

/// What the numbers mean for the transfers there are.
fn told(shelf: &Shelf, hours: f64, ratio: f64) -> (String, String) {
    let rule = &shelf.rule;
    let owing = |h: f64, r: f64| {
        shelf
            .dots
            .iter()
            .filter(|d| owes(d, &rule.domain, h, r))
            .count()
    };
    if !shelf.enforced {
        return (
            "Seeding protection is off for every tracker.".into(),
            "No rule holds anything until it is on again.".into(),
        );
    }
    if !rule.holds {
        return (
            "This rule is off, so it protects nothing.".into(),
            "Turn it on below to hold transfers until they have shared enough.".into(),
        );
    }
    let (now, then) = (owing(rule.hours, rule.ratio), owing(hours, ratio));
    let least = own_floor(&rule.domain).is_some_and(|(_, most)| hours < most);
    let number = |n: usize| count(n as u64);
    let main = match (then, least) {
        (0, false) => "Every transfer has shared enough.".to_string(),
        (n, _) => format!(
            "{}{} still owe{} time.",
            if least { "At least " } else { "" },
            number(n),
            if n == 1 && !least { "s" } else { "" }
        ),
    };
    let same = (hours - rule.hours).abs() < 0.01 && (ratio - rule.ratio).abs() < 0.001;
    let rest = if same {
        format!(
            "The other {} have shared enough.",
            number(shelf.dots.len().saturating_sub(then))
        )
    } else if then > now {
        format!("{} more than today would be held.", number(then - now))
    } else if then < now {
        format!(
            "{}{} fewer than today would be held.",
            if least { "Up to " } else { "" },
            number(now - then)
        )
    } else {
        "The same transfers as today.".into()
    };
    (main, rest)
}

/// The changed rule, ready to send, and whether it protects less than before.
fn revised(shelf: &Shelf, hours: f64, ratio: f64) -> (Value, bool) {
    let mut record = shelf.record.clone();
    if let Some(fields) = record.as_object_mut() {
        fields.insert("min_seed_hours".into(), json!(hours));
        fields.insert("min_ratio".into(), json!(ratio));
        fields.remove("updated_at");
    }
    // No ratio at all means time is the only way out, the strictest there is.
    // A tracker with its own floor accepts one to one instead.
    let own = own_floor(&shelf.rule.domain).is_some();
    let reach = |r: f64| match r {
        r if r > 0.0 => r,
        _ if own => 1.0,
        _ => f64::INFINITY,
    };
    let weaker =
        shelf.rule.holds && (hours < shelf.rule.hours || reach(ratio) < reach(shelf.rule.ratio));
    (record, weaker)
}

type Draft = Option<(String, f64, f64)>;

/// What a refresh does to the chart while a change is being made.
#[derive(Debug, PartialEq)]
enum Refresh {
    /// Only the transfers moved on. Hold still under the reader's hand.
    Hold,
    /// The rule itself changed. Compare the draft with the rule as it is now,
    /// or a change that protects less could pass for one that protects more.
    Rebase,
    /// Nothing is being changed, or the change has been saved.
    Settle,
}

fn refresh(shown: &[Shelf], next: &[Shelf], draft: &Draft) -> Refresh {
    let Some((id, hours, ratio)) = draft else {
        return Refresh::Settle;
    };
    let same = |s: &&Shelf| s.rule.id == *id;
    match next.iter().find(same) {
        Some(s) if (s.rule.hours, s.rule.ratio) == (*hours, *ratio) => Refresh::Settle,
        Some(s)
            if shown
                .iter()
                .find(same)
                .is_some_and(|now| now.record == s.record) =>
        {
            Refresh::Hold
        }
        Some(_) => Refresh::Rebase,
        None => Refresh::Settle,
    }
}

/// Puts a saved rule in place at once, so nothing is compared with the old one
/// while the refresh is on its way.
fn put(rules: &mut Value, record: &Value) {
    let id = s_field(record, &["id"]).to_string();
    let list = rules
        .as_object_mut()
        .and_then(|all| all.get_mut("tracker_rules"))
        .and_then(Value::as_array_mut);
    if let Some(slot) = list.and_then(|l| l.iter_mut().find(|r| s_field(r, &["id"]) == id)) {
        *slot = record.clone();
    }
}

pub(super) fn chart(app: AppState, rules: RwSignal<Value>, audit: RwSignal<Value>) -> AnyView {
    let draft: RwSignal<Draft> = RwSignal::new(None);
    let shown: RwSignal<Arc<Vec<Shelf>>> = RwSignal::new(Arc::default());
    let picked = d::sig_str("");
    let wall = RwSignal::new(Option::<Arc<Wall>>::None);
    crate::api::spawn_req_res(
        "GET",
        "/api/v1/transfers/wall".into(),
        None,
        // Without posters the chart still works with plain frames.
        Box::new(move |res| {
            if let Some(found) = res.ok().as_ref().and_then(Wall::parse) {
                let _ = wall.try_set(Some(Arc::new(found)));
            }
        }),
    );
    Effect::new(move |_| {
        let next = rules.with(|r| audit.with(|a| shelves(r, a)));
        match draft.with(|draft| shown.with_untracked(|now| refresh(now, &next, draft))) {
            Refresh::Hold => return,
            Refresh::Rebase => {}
            Refresh::Settle => {
                if draft.with_untracked(Option::is_some) {
                    draft.set(None);
                }
            }
        }
        if shown.with_untracked(|now| **now != next) {
            shown.set(Arc::new(next));
        }
    });
    let shelf = Memo::new(move |_| {
        let id = picked.get();
        shown.with(|all| {
            all.iter()
                .find(|s| s.rule.id == id)
                .or(all.first())
                .cloned()
                .map(Arc::new)
        })
    });
    let current = Memo::new(move |_| shelf.with(|s| s.as_ref().map(|s| s.rule.id.clone())));
    let names = move || {
        let all = shown.get();
        if all.len() < 2 {
            return d::empty();
        }
        let current = current.get();
        let names: Vec<AnyView> = all
            .iter()
            .map(|s| {
                let (id, name) = (s.rule.id.clone(), s.rule.name.clone());
                let on = current.as_ref() == Some(&id);
                view! {
                    <button type="button" class="btn" aria-pressed=on.to_string()
                        on:click=move |_| { draft.set(None); picked.set(id.clone()) }>
                        <span class="sensitive-text">{name}</span>
                        <span class="quiet num">{count(s.dots.len() as u64)}</span>
                    </button>
                }
                .into_any()
            })
            .collect();
        view! { <div class="rule-names" role="group" aria-label="Tracker">{names}</div> }.into_any()
    };
    // Only another tracker draws this anew. A refresh fills in what is already
    // on the page, so nobody loses a number they are typing.
    d::dyn_v(move || {
        // Read it. Tracking alone would never work it out the first time.
        current.get();
        let Some(first) = shelf.get_untracked() else {
            return d::empty();
        };
        let shelf = Memo::new(move |_| {
            shelf
                .get()
                .filter(|s| s.rule.id == first.rule.id)
                .unwrap_or_else(|| Arc::clone(&first))
        });
        view! {
            <section class="rule" aria-label="How long to keep sharing">
                {names}
                {one(app, shelf, picked, draft, rules, wall)}
            </section>
        }
        .into_any()
    })
}

fn one(
    app: AppState,
    shelf: Memo<Arc<Shelf>>,
    picked: RwSignal<String>,
    draft: RwSignal<Draft>,
    rules: RwSignal<Value>,
    wall: RwSignal<Option<Arc<Wall>>>,
) -> AnyView {
    let busy = d::sig_bool(false);
    let saved = Memo::new(move |_| shelf.with(|s| (s.rule.hours, s.rule.ratio)));
    let values = Memo::new(move |_| {
        draft
            .with(|draft| {
                let draft = draft.as_ref()?;
                shelf
                    .with(|s| s.rule.id == draft.0)
                    .then_some((draft.1, draft.2))
            })
            .unwrap_or_else(|| saved.get())
    });
    let change = Callback::new(move |(hours, ratio): (f64, f64)| {
        let id = shelf.with_untracked(|s| s.rule.id.clone());
        // Stay on this tracker, even when another grows past it meanwhile.
        if picked.with_untracked(|p| *p != id) {
            picked.set(id.clone());
        }
        draft.set(((hours, ratio) != saved.get_untracked()).then_some((id, hours, ratio)));
    });
    let number = move |raw: String, most: f64| {
        raw.trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && (0.0..=most).contains(v))
    };
    let trim = |v: f64| {
        let text = fmt_fixed2(v);
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    };
    // What is not a number puts back the one before.
    let typed = move |ev: web_sys::Event, most: f64, was: f64| {
        let next = number(event_target_value(&ev), most);
        if next.is_none() {
            event_target::<web_sys::HtmlInputElement>(&ev).set_value(&trim(was));
        }
        next
    };

    let words = Memo::new(move |_| {
        let (hours, ratio) = values.get();
        shelf.with(|s| told(s, hours, ratio))
    });
    let notes = Memo::new(move |_| {
        let (floor, complete) = shelf.with(|s| (own_floor(&s.rule.domain), s.complete));
        let mut notes = Vec::new();
        if let Some((episode, season)) = floor {
            if values.get().0 < season {
                notes.push(format!(
                    "This tracker always needs {} for an episode and {} for a season, whatever is set here.",
                    long(episode),
                    long(season)
                ));
            }
        }
        if !complete {
            notes.push("The last audit was incomplete, so more transfers may be affected.".into());
        }
        notes.join(" ")
    });

    let save = move || {
        let shelf = shelf.get_untracked();
        let (hours, ratio) = values.get_untracked();
        let (record, weaker) = revised(&shelf, hours, ratio);
        if weaker {
            let (main, rest) = words.get_untracked();
            app.danger_confirm.set(Some(DangerConfirmReq {
                title: "Share for less time?".into(),
                subtitle: shelf.rule.name.clone(),
                blast_summary: format!("{main} {rest} {}", notes.get_untracked()),
                confirm_label: "Save rule".into(),
                ack_label: Some("I understand this rule will protect fewer transfers.".into()),
                endpoint: RULES.into(),
                method: "POST".into(),
                payload: record,
                on_done_msg: "Rule saved".into(),
            }));
            return;
        }
        let sent = record.clone();
        spawn_req_cb(
            app,
            "POST",
            RULES.into(),
            Some(record),
            Some(busy),
            "The rule was not saved",
            Box::new(move |_| {
                let _ = rules.try_update(|rules| put(rules, &sent));
                app.toast("ok", "Rule saved");
                app.trigger_refresh();
            }),
        );
    };
    let changed = move || draft.with(Option::is_some);

    view! {
        <h3 class="rule-line">
            "Share for at least "
            <input type="number" inputmode="decimal" min="0" max="100000" step="any"
                aria-label="Least hours to share"
                prop:value=move || trim(values.get().0)
                on:change=move |ev| {
                    let (hours, ratio) = values.get_untracked();
                    if let Some(hours) = typed(ev, 100_000.0, hours) {
                        change.run((hours, ratio));
                    }
                } />
            " hours, or until ratio "
            <input type="number" inputmode="decimal" min="0" max="9999" step="any"
                aria-label="Ratio that is also enough"
                prop:value=move || trim(values.get().1)
                on:change=move |ev| {
                    let (hours, ratio) = values.get_untracked();
                    if let Some(ratio) = typed(ev, 9_999.0, ratio) {
                        change.run((hours, ratio));
                    }
                } />
            "."
        </h3>
        <p class="rule-told" role="status">
            <strong>{move || words.get().0}</strong>
            " "
            {move || words.get().1}
            <span class="rule-note">{move || notes.get()}</span>
        </p>
        <div class="rule-save" class:off=move || !changed()>
            <button type="button" class="btn primary" disabled=move || !changed() || busy.get()
                on:click=move |_| save()>
                {move || if busy.get() { "Saving…" } else { "Save rule" }}
            </button>
            <button type="button" class="btn" disabled=move || !changed() || busy.get()
                on:click=move |_| draft.set(None)>"Put it back"</button>
        </div>
        {plot(shelf, values, change, wall)}
        <p class="rule-key">
            "Each poster is a transfer. The longer it has been shared, the further right it stands. Drag the line."
        </p>
    }
    .into_any()
}

fn plot(
    shelf: Memo<Arc<Shelf>>,
    values: Memo<(f64, f64)>,
    change: Callback<(f64, f64)>,
    wall: RwSignal<Option<Arc<Wall>>>,
) -> AnyView {
    let wide = crate::api::window()
        .inner_width()
        .ok()
        .and_then(|w| w.as_f64())
        .is_none_or(|w| w > 720.0);
    let columns = if wide { COLUMNS } else { COLUMNS / 2 };
    let scale = Memo::new(move |_| shelf.with(|s| Scale::new(s)));
    let placed = Memo::new(move |_| shelf.with(|s| stacked(&s.dots, scale.get(), columns)));
    let tallest = move || placed.with(|p| p.iter().map(|(_, up, _)| *up).max().unwrap_or(0).max(1));
    let ratio = Memo::new(move |_| values.get().1);
    let ticks = move || {
        let scale = scale.get();
        [
            (24.0, "1 day"),
            (24.0 * 7.0, "1 week"),
            (24.0 * 30.0, "1 month"),
            (24.0 * 91.0, "3 months"),
            (24.0 * 365.0, "1 year"),
            (24.0 * 365.0 * 3.0, "3 years"),
        ]
        .into_iter()
        .filter(|(hours, _)| *hours < scale.most * 0.95)
        .map(|(hours, name)| {
            view! { <span style=format!("--x:{:.4}", scale.at(hours))>{name}</span> }
        })
        .collect::<Vec<_>>()
    };
    let dots = move || {
        let wall = wall.get();
        let places: HashMap<String, usize> = wall
            .iter()
            .flat_map(|w| &w.frames)
            .filter_map(|f| Some((f.hash.to_ascii_lowercase(), f.place?)))
            .collect();
        let across = wall
            .as_ref()
            .and_then(|w| w.sheet.as_ref())
            .map_or(1, |s| s.1);
        let shelf = shelf.get();
        placed
            .get()
            .iter()
            .map(|(column, up, at)| {
                let dot = &shelf.dots[*at];
                let mut style = format!("--c:{column};--n:{up}");
                let place = places.get(&dot.hash);
                if let Some(place) = place {
                    style.push_str(&format!(
                        ";--column:{};--row:{}",
                        place % across,
                        place / across
                    ));
                }
                let (bare, had) = (place.is_none(), dot.ratio);
                view! {
                    <i style=style class:bare=bare
                        class:paid=move || { let r = ratio.get(); r > 0.0 && had >= r }></i>
                }
            })
            .collect::<Vec<_>>()
    };
    let sheet = move || wall.with(|w| w.as_ref().and_then(|w| w.sheet.clone()));
    view! {
        <div class="rule-chart"
            style:--x=move || format!("{:.4}", scale.get().at(values.get().0))
            style:--across=columns.to_string()
            style:--most=move || tallest().to_string()
            style:--sheet=move || sheet().map(|(url, _)| format!("url(\"{url}\")"))
            style:--columns=move || sheet().map(|(_, n)| n.to_string())>
            <div class="rule-plot" aria-hidden="true">
                <div class="rule-dots">{dots}</div>
                <div class="rule-owing"></div>
                <output class="rule-flag">{move || long(values.get().0)}</output>
                <div class="rule-ticks">{ticks}</div>
            </div>
            <input type="range" min="0" max="1000" step="1" aria-label="Least time to share"
                aria-valuetext=move || long(values.get().0)
                prop:value=move || (scale.get().at(values.get().0) * 1000.0).round().to_string()
                on:input=move |ev| {
                    if let Ok(at) = event_target_value(&ev).parse::<f64>() {
                        change.run((scale.get_untracked().hours(at / 1000.0), values.get_untracked().1));
                    }
                }
                on:keydown=move |ev| {
                    let by = match ev.key().as_str() {
                        "ArrowRight" | "ArrowUp" => 1.0,
                        "ArrowLeft" | "ArrowDown" => -1.0,
                        _ => return,
                    };
                    ev.prevent_default();
                    let (hours, ratio) = values.get_untracked();
                    change.run((scale.get_untracked().nudge(hours, by), ratio));
                } />
        </div>
    }
    .into_any()
}

/// Column, height in the column and which transfer, shortest time at the foot.
fn stacked(dots: &[Dot], scale: Scale, columns: usize) -> Vec<(usize, usize, usize)> {
    let mut order: Vec<usize> = (0..dots.len()).collect();
    order.sort_by(|a, b| dots[*a].hours.total_cmp(&dots[*b].hours));
    let mut heights = vec![0usize; columns];
    order
        .into_iter()
        .map(|at| {
            let column = ((scale.at(dots[at].hours) * columns as f64) as usize)
                .min(columns.saturating_sub(1));
            let up = heights[column];
            heights[column] += 1;
            (column, up, at)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(domain: &str, hours: f64, ratio: f64) -> Value {
        json!({ "tracker_rules": [{ "id": "r1", "tracker_domain": domain, "display_name": "",
            "min_seed_hours": hours, "min_ratio": ratio, "enabled": true, "enforce_hnr": true,
            "delete_policy": "safe_hardlink", "max_ratio": null, "updated_at": "then" }] })
    }

    fn audit(domain: &str, times: &[(f64, f64)]) -> Value {
        let entries: Vec<Value> = times
            .iter()
            .enumerate()
            .map(|(n, (hours, ratio))| {
                json!({ "info_hash": format!("{n:040x}"),
                "tracker_domain": domain, "seed_time_hours": *hours, "ratio": *ratio,
                "classification": "protected_tag" })
            })
            .collect();
        json!({ "generated_at": "2026-12-23T00:00:00Z", "hydration_degraded": false,
            "total_transfers": entries.len(), "entries": entries })
    }

    fn shelf(domain: &str, hours: f64, ratio: f64) -> Shelf {
        let times = [
            (10.0, 0.1),
            (60.0, 0.1),
            (60.0, 2.0),
            (100.0, 0.1),
            (900.0, 0.0),
        ];
        shelves(&rules(domain, hours, ratio), &audit(domain, &times)).remove(0)
    }

    #[test]
    fn counts_who_still_owes_the_way_the_server_does() {
        let s = shelf("tracker.example", 72.0, 1.0);
        assert!(s.complete);
        let (main, rest) = told(&s, 72.0, 1.0);
        assert_eq!(main, "2 still owe time.");
        assert_eq!(rest, "The other 3 have shared enough.");
        // Time or ratio is enough. Without a ratio, only time is.
        assert_eq!(told(&s, 72.0, 0.0).1, "1 more than today would be held.");
        assert_eq!(told(&s, 24.0, 1.0).0, "1 still owes time.");
        assert_eq!(told(&s, 24.0, 1.0).1, "1 fewer than today would be held.");
        assert_eq!(told(&s, 0.0, 1.0).0, "Every transfer has shared enough.");
        let mut off = audit("tracker.example", &[(1.0, 0.0)]);
        off["hnr_enforced"] = json!(false);
        let off = shelves(&rules("tracker.example", 72.0, 1.0), &off).remove(0);
        assert!(told(&off, 72.0, 1.0).0.contains("off for every tracker"));
    }

    #[test]
    fn a_tracker_with_its_own_floor_only_ever_promises_a_minimum() {
        let s = shelf("landof.tv", 120.0, 999.0);
        assert_eq!(told(&s, 120.0, 999.0).0, "4 still owe time.");
        // Below a day the tracker's own minimum still holds the newest.
        assert_eq!(told(&s, 0.0, 999.0).0, "At least 1 still owe time.");
        assert_eq!(
            told(&s, 0.0, 999.0).1,
            "Up to 3 fewer than today would be held."
        );
        // It accepts one to one when the rule names no ratio.
        assert!(!owes(&s.dots[2], "landof.tv", 120.0, 0.0));
        assert!(own_floor("tracker.landof.tv").is_some());
        assert!(own_floor("notlandof.tv").is_none());
    }

    #[test]
    fn a_draft_is_always_compared_with_the_rule_as_it_is_now() {
        let at = |hours: f64| vec![shelf("tracker.example", hours, 1.0)];
        let draft = Some(("r1".to_string(), 100.0, 1.0));
        assert_eq!(refresh(&at(72.0), &at(72.0), &draft), Refresh::Hold);
        assert_eq!(refresh(&at(72.0), &at(100.0), &draft), Refresh::Settle);
        assert_eq!(refresh(&at(72.0), &[], &draft), Refresh::Settle);
        assert_eq!(refresh(&at(72.0), &at(96.0), &None), Refresh::Settle);
        // 100 hours was more than 72. Against 120 it is less, and has to say so.
        assert_eq!(refresh(&at(72.0), &at(120.0), &draft), Refresh::Rebase);
        assert!(!revised(&at(72.0)[0], 100.0, 1.0).1);
        assert!(revised(&at(120.0)[0], 100.0, 1.0).1);

        let mut all = rules("tracker.example", 72.0, 1.0);
        put(&mut all, &revised(&at(72.0)[0], 120.0, 1.0).0);
        let now = shelves(&all, &audit("tracker.example", &[(1.0, 0.0)]));
        assert_eq!(now[0].rule.hours, 120.0);
    }

    #[test]
    fn only_a_rule_that_protects_less_asks_for_confirmation() {
        let s = shelf("tracker.example", 72.0, 1.0);
        assert!(revised(&s, 48.0, 1.0).1);
        assert!(revised(&s, 72.0, 0.5).1);
        assert!(!revised(&s, 96.0, 1.0).1);
        assert!(!revised(&s, 72.0, 0.0).1);
        // Here no ratio is read as one to one, which asks for less than two.
        let s = shelf("landof.tv", 120.0, 2.0);
        assert!(revised(&s, 120.0, 0.0).1);
        assert!(!revised(&shelf("landof.tv", 120.0, 0.5), 120.0, 0.0).1);
        let (record, _) = revised(&s, 96.0, 1.5);
        assert_eq!(f_field(&record, &["min_seed_hours"]), 96.0);
        assert_eq!(s_field(&record, &["delete_policy"]), "safe_hardlink");
        assert!(record.get("updated_at").is_none());
    }

    #[test]
    fn the_line_lands_on_steps_and_every_key_press_moves_it() {
        let scale = Scale { most: 7_600.0 };
        for hours in [0.0, 1.0, 24.0, 72.0, 120.0, 720.0, 4_032.0] {
            assert!(
                (scale.hours(scale.at(hours)) - hours).abs() < 0.01,
                "{hours}"
            );
            let on = scale.nudge(hours, 1.0);
            assert!(on > hours, "{hours} went to {on}");
            if hours > 0.0 {
                assert!(scale.nudge(hours, -1.0) < hours, "{hours}");
            }
        }
        assert_eq!(scale.nudge(0.0, -1.0), 0.0);
        assert_eq!(long(120.0), "5 days");
        assert_eq!(long(36.0), "36 hours");
        assert_eq!(long(84.0), "3 days 12 hours");
    }

    #[test]
    fn unfinished_downloads_and_other_trackers_are_left_out() {
        let entry = |kind: &str| {
            json!({ "info_hash": "a", "tracker_domain": "tracker.example",
                "seed_time_hours": 5.0, "ratio": 0.0, "classification": kind })
        };
        let a = json!({ "entries": [entry("active_downloading"), entry("protected_hn_r")] });
        let s = shelves(&rules("tracker.example", 72.0, 1.0), &a);
        assert_eq!(s[0].dots.len(), 1);
        assert!(shelves(&rules("other.example", 72.0, 1.0), &a).is_empty());
        let columns = stacked(&s[0].dots, Scale::new(&s[0]), 64);
        assert_eq!(columns.len(), 1);
    }
}
