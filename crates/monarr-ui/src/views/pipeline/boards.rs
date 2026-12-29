//! Activity as frames: how far along each transfer is, or what removing it
//! would do. The list keeps every column and control.
use super::inspection::Inspector;
use super::wall::{self, Board, Frame, Place, Report, Stage, Wall};
use super::*;
use crate::views::overview::{poster, transfer_title};

pub(super) const LIST: &str = "list";
const SPACE: &str = "space";
const STAGE: &str = "stage";
const STORAGE: &str = "monarr_activity_view";
/// Beyond this many, a stage reads better as a count than as a row of posters.
const MAX_CARDS: usize = 24;

pub(super) fn arrangement() -> RwSignal<String> {
    let saved = crate::api::get_stored(STORAGE)
        .filter(|view| matches!(view.as_str(), STAGE | SPACE | LIST));
    RwSignal::new(saved.unwrap_or_else(|| STAGE.into()))
}

pub(super) fn picker(arrange: RwSignal<String>) -> AnyView {
    let buttons = [
        (STAGE, "By stage"),
        (SPACE, "By space"),
        (LIST, "As a list"),
    ]
    .into_iter()
    .map(|(view, label)| {
        let on = move || arrange.with(|now| now == view);
        view! {
            <button type="button" class="seg-btn" class:active=on
                aria-pressed=move || on().to_string()
                on:click=move |_| {
                    crate::api::set_stored(STORAGE, view, true);
                    arrange.set(view.into());
                }>{label}</button>
        }
        .into_any()
    })
    .collect::<Vec<_>>();
    view! { <div class="segmented" role="group" aria-label="Arrange transfers">{buttons}</div> }
        .into_any()
}

/// Everything both arrangements read.
#[derive(Clone, Copy)]
pub(super) struct Boards {
    pub app: AppState,
    pub arrange: RwSignal<String>,
    pub rows: RwSignal<Vec<Arc<TransferRow>>>,
    pub inspector: Inspector,
}

/// Where a row is, from the same live values as the list.
fn stage(row: &TransferRow) -> Stage {
    if needs_attention(row) {
        Stage::Wrong
    } else if row.pct < 100.0 {
        match transfer_bucket(&row.state, &row.client_state) {
            TransferBucket::Paused => Stage::Paused,
            _ => Stage::Coming,
        }
    } else if row.verification == Verification::ImportPending {
        Stage::Importing
    } else {
        Stage::Here
    }
}

/// Complete and healthy, so it belongs under Seeding.
fn finished(row: &TransferRow) -> bool {
    matches!(stage(row), Stage::Here | Stage::Importing)
}

/// How many finished transfers upload, wait for a peer, or are paused.
fn seeding_line(all: usize, up: usize, paused: usize) -> String {
    let ready = all.saturating_sub(up + paused);
    let count = |n: usize| wall::thousands(n as u64);
    let mut line = match (up, ready) {
        (0, _) => crate::api::fmt_suf(&count(ready), " ready for anyone who asks."),
        (_, 0) => crate::api::fmt_suf(&count(up), " uploading now."),
        (_, 1) => format!(
            "{} uploading now. The other 1 is ready for anyone who asks.",
            count(up)
        ),
        _ => format!(
            "{} uploading now. The other {} are ready for anyone who asks.",
            count(up),
            count(ready)
        ),
    };
    if paused > 0 {
        line.push_str(&crate::api::fmt_wrap(" ", &count(paused), " paused."));
    }
    line
}

/// A row that is not simply here, with what the wall knows about its title.
fn live(row: &TransferRow, wall: Option<&Wall>) -> Option<Frame> {
    let stage = stage(row);
    if matches!(stage, Stage::Here | Stage::Importing) {
        return None;
    }
    let known = wall.and_then(|w| w.frames.iter().find(|f| f.hash == row.hash));
    Some(Frame {
        hash: row.hash.clone(),
        name: known.map_or_else(|| transfer_title(&row.name), |f| f.name.clone()),
        part: known.map(|f| f.part.clone()).unwrap_or_default(),
        poster: known.and_then(|f| f.poster.clone()),
        place: None,
        stage,
        missing: row.client_state.eq_ignore_ascii_case("missingFiles"),
        // An unfinished download must not read as complete.
        percent: if row.pct < 100.0 {
            (row.pct as i64).clamp(0, 99)
        } else {
            100
        },
        eta: if stage == Stage::Coming {
            row.eta().unwrap_or(0)
        } else {
            0
        },
        bytes: row.total_bytes,
        added: 0,
        seeded: 0,
        tracker: row.tracker.clone(),
    })
}

/// Soonest first, then furthest along.
fn soonest(a: &Frame, b: &Frame) -> std::cmp::Ordering {
    let eta = |f: &Frame| if f.eta > 0 { f.eta } else { i64::MAX };
    eta(a)
        .cmp(&eta(b))
        .then(b.percent.cmp(&a.percent))
        .then_with(|| a.hash.cmp(&b.hash))
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!(
        "{} {}",
        wall::thousands(n as u64),
        if n == 1 { one } else { many }
    )
}

/// What removing a transfer would do, from the seeding audit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Loss {
    /// Only it holds its files, and nothing says to keep it.
    Frees,
    /// Only it holds its files, but a rule or a tag keeps it.
    Kept,
    Owed,
    NotFiled,
    Unknown,
    /// Something else holds the same files.
    Shared,
}

impl Loss {
    /// The last one is the largest by far and gets its own column.
    const ALL: [Self; 6] = [
        Self::Frees,
        Self::Kept,
        Self::Owed,
        Self::NotFiled,
        Self::Unknown,
        Self::Shared,
    ];

    fn words(self) -> (&'static str, &'static str) {
        match self {
            Self::Frees => (
                "Unshared files",
                "These may be your only copies. You can keep them in place or move them to .RecycleBin.",
            ),
            Self::Kept => (
                "Kept by a rule",
                "Some or all of their files exist nowhere else, but a seeding rule or a tag keeps them. Monarr will not remove them until that changes.",
            ),
            Self::Owed => (
                "Still owed",
                "Their trackers are owed seeding time. Removing them early can cost you standing.",
            ),
            Self::NotFiled => (
                "Not in the library yet",
                "Monarr is still adding these. Wait until they are filed.",
            ),
            Self::Unknown => (
                "Not checked",
                "Monarr could not tell what removing these would do.",
            ),
            Self::Shared => (
                "Mostly shared",
                "The library or another transfer uses most of these files. Shared files stay in place.",
            ),
        }
    }

    fn gives(self) -> bool {
        matches!(self, Self::Frees | Self::Kept)
    }
}

/// What the audit says about one transfer.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Verdict {
    loss: Loss,
    /// Bytes held only by this transfer, including any that could move to .RecycleBin.
    frees: u64,
    /// A rule, a tag or a debt stops Monarr from removing it.
    held: bool,
}

impl Verdict {
    const UNKNOWN: Self = Self {
        loss: Loss::Unknown,
        frees: 0,
        held: false,
    };
}

/// Only what the server measured counts. A guess here could cost the only copy.
fn verdict(entry: Option<&Value>, stage: Stage) -> Verdict {
    let Some(entry) = entry else {
        return Verdict::UNKNOWN;
    };
    let class = s_field(entry, &["classification"]);
    let held = matches!(
        class,
        "protected_hn_r" | "protected_tag" | "protected_bonus"
    );
    let of = |loss| Verdict {
        loss,
        frees: 0,
        held,
    };
    if stage == Stage::Importing {
        return of(Loss::NotFiled);
    }
    if class == "protected_hn_r" {
        return of(Loss::Owed);
    }
    // A tracker that is not answering, or a download that has only just ended,
    // has not been checked for what it owes.
    if !held
        && !matches!(
            class,
            "eligible_for_prune" | "unregistered" | "protected_hardlink"
        )
    {
        return of(Loss::Unknown);
    }
    let bytes = |key: &str| entry.get(key).and_then(Value::as_u64);
    let (Some(on_disk), Some(frees)) = (bytes("disk_bytes"), bytes("only_here_bytes")) else {
        return of(Loss::Unknown);
    };
    // Notes and samples are rarely filed with the film. They are not space.
    if frees == 0 || frees < on_disk / 20 {
        return of(Loss::Shared);
    }
    Verdict {
        frees,
        ..of(if held { Loss::Kept } else { Loss::Frees })
    }
}

type Verdicts = HashMap<String, Verdict>;

/// `None` when the answer is not an audit. Incomplete audits prove nothing about
/// shared files, so omit unverified estimates of unshared bytes.
fn verdicts(audit: &Value, wall: &Wall) -> Option<Verdicts> {
    let entries: HashMap<&str, &Value> = audit
        .get("entries")?
        .as_array()?
        .iter()
        .map(|e| (s_field(e, &["info_hash"]), e))
        .collect();
    let partial = b_field(audit, &["hydration_degraded"]);
    Some(
        wall.frames
            .iter()
            .map(|f| {
                let verdict = match verdict(entries.get(f.hash.as_str()).copied(), f.stage) {
                    v if partial && v.loss.gives() => Verdict {
                        held: v.held,
                        ..Verdict::UNKNOWN
                    },
                    v => v,
                };
                (f.hash.clone(), verdict)
            })
            .collect(),
    )
}

/// How many transfers stand in a group, and the bytes its first line names.
type Sum = (usize, u64);

/// What the groups add up to, for the line at the top.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Sums {
    frees: Sum,
    kept: Sum,
    unknown: usize,
}

fn space_line(sums: Sums) -> (String, String) {
    let Sums {
        frees,
        kept,
        unknown,
    } = sums;
    if frees.0 > 0 {
        return (
            format!(
                "{} {} {} in unshared files.",
                plural(frees.0, "transfer", "transfers"),
                if frees.0 == 1 { "has" } else { "have" },
                fmt_bytes(frees.1)
            ),
            if unknown > 0 {
                format!(
                    "Another {} could not be checked.",
                    wall::thousands(unknown as u64)
                )
            } else {
                "Files in .RecycleBin still use disk space.".into()
            },
        );
    }
    if kept.0 > 0 {
        return (
            "No files ready to move.".into(),
            format!(
                "{} {} {}, but a rule or a tag keeps {}.",
                plural(kept.0, "transfer", "transfers"),
                if kept.0 == 1 { "holds" } else { "hold" },
                fmt_bytes(kept.1),
                if kept.0 == 1 { "it" } else { "them" }
            ),
        );
    }
    if unknown > 0 {
        return (
            "No unshared files confirmed.".into(),
            format!(
                "{} could not be checked.",
                plural(unknown, "transfer", "transfers")
            ),
        );
    }
    (
        "No files ready to move.".into(),
        "These transfers share files, are still importing or need more seeding time.".into(),
    )
}

const GIB: u64 = 1 << 30;
const HEAVY: [u64; 4] = [40 * GIB, 15 * GIB, 5 * GIB, GIB];

/// Bigger files are drawn bigger. Whole lines share one size, so the picture
/// stays readable. Expects the largest first.
fn by_weight(bytes: &[u64], width: f64, smallest: usize) -> Vec<u8> {
    let mut sizes: Vec<u8> = Vec::with_capacity(bytes.len());
    for (size, limit) in HEAVY.iter().enumerate().take(smallest) {
        let left = bytes[sizes.len()..].iter().filter(|b| *b >= limit).count();
        let each = wall::per_row(size, width);
        let take = ((left as f64 / each as f64).round() as usize) * each;
        sizes.resize(bytes.len().min(sizes.len() + take), size as u8);
    }
    sizes.resize(bytes.len(), smallest as u8);
    sizes
}

/// A finger needs frames it can hit, so touch screens show fewer until asked.
fn smallest() -> usize {
    if wall::touch() {
        2
    } else {
        4
    }
}

fn capped(places: Vec<Place>, width: f64, all: bool) -> (Vec<Place>, usize) {
    let total = places.len();
    let room = wall::per_row(2, width) * 6;
    if all || !wall::touch() || total <= room {
        return (places, 0);
    }
    (places.into_iter().take(room).collect(), total)
}

/// Draw once the page has its new layout, so the width is the one people see.
fn after_layout(draw: impl FnOnce() + 'static) {
    request_animation_frame(draw);
}

fn show_all(total: RwSignal<usize>, all: RwSignal<bool>) -> AnyView {
    d::dyn_v(move || match total.get() {
        0 => d::empty(),
        n => d::btn_aria(
            "btn sm",
            crate::api::fmt_pre("Show all ", &wall::thousands(n as u64)),
            String::new(),
            String::new(),
            false,
            move || all.set(true),
        ),
    })
}

impl Boards {
    pub(super) fn listed(self) -> bool {
        self.arrange.with(|view| view == LIST)
    }

    /// The first line answers the question each arrangement is for.
    pub(super) fn headline(self, freed: RwSignal<Option<Sums>>) -> AnyView {
        let Self {
            app, arrange, rows, ..
        } = self;
        let line = move || {
            let (first, rest) = match arrange.get().as_str() {
                SPACE => match freed.get() {
                    None => ("What removing would do.".into(), "Checking…".into()),
                    Some(sums) => space_line(sums),
                },
                STAGE => (
                    format!(
                        "{} down, {} up.",
                        fmt_speed(app.dl_rate_bps.get()),
                        fmt_speed(app.ul_rate_bps.get())
                    ),
                    rows.with(|rows| arrival_line(rows)),
                ),
                _ => rows.with(|rows| {
                    let bytes = rows
                        .iter()
                        .fold(0u64, |n, r| n.saturating_add(r.total_bytes));
                    (
                        crate::api::fmt_suf(&plural(rows.len(), "transfer", "transfers"), "."),
                        crate::api::fmt_suf(&fmt_bytes(bytes), " in all."),
                    )
                }),
            };
            vec![
                d::text_s(first),
                d::span_t("quiet", crate::api::fmt_pre(" ", &rest)),
            ]
            .into_any()
        };
        d::h2_cls("workspace-title headline", vec![d::dyn_v(line)])
    }

    pub(super) fn view(self, freed: RwSignal<Option<Sums>>) -> AnyView {
        let present = Memo::new(move |_| {
            self.rows
                .with(|rows| rows.iter().map(|r| r.hash.clone()).collect::<BTreeSet<_>>())
        });
        let report = wall::report(self.app, move || present.track());
        d::dyn_v(move || {
            if self.arrange.with(|view| view == SPACE) {
                self.by_space(report, present, freed)
            } else {
                self.by_stage(report, present)
            }
        })
    }

    fn by_stage(self, report: Report, present: Memo<BTreeSet<String>>) -> AnyView {
        let moving = Memo::new(move |_| {
            let wall = report.get().and_then(Result::ok);
            let mut frames: Vec<Frame> = self.rows.with(|rows| {
                rows.iter()
                    .filter_map(|row| live(row, wall.as_deref()))
                    .collect()
            });
            crate::api::sort_slice_by(&mut frames, soonest);
            frames
        });
        let shelf = [
            (Stage::Wrong, "Needs you"),
            (Stage::Coming, "Arriving"),
            (Stage::Paused, "Paused"),
        ]
        .into_iter()
        .map(|(stage, title)| self.stage_group(moving, stage, title))
        .collect::<Vec<_>>();

        let board = Board::new();
        let again = RwSignal::new(());
        wall::on_resize(again);
        let all = crate::components::dom::sig_bool(false);
        let hidden = crate::components::dom::sig_usize(0);
        let lit = crate::components::dom::sig_set_str();
        let light = move || {
            let now = self.rows.try_with_untracked(|rows| {
                rows.iter()
                    .filter(|r| r.ul > 0 && finished(r))
                    .map(|r| r.hash.clone())
                    .collect::<BTreeSet<_>>()
            });
            if let Some(now) = now {
                board.light(&now);
                let _ = lit.try_set(now);
            }
        };
        let draw = move || {
            let Some(Some(Ok(wall))) = report.try_get_untracked() else {
                return;
            };
            let (Some(present), Some(moving), Some(all)) = (
                present.try_get_untracked(),
                moving.try_get_untracked(),
                all.try_get_untracked(),
            ) else {
                return;
            };
            let places = wall
                .frames
                .iter()
                .enumerate()
                .filter(|(_, f)| {
                    present.contains(&f.hash) && !moving.iter().any(|m| m.hash == f.hash)
                })
                .map(|(at, _)| (at, smallest() as u8))
                .collect();
            let (places, more) = capped(places, board.width(), all);
            hidden.set(more);
            board.draw(&wall, &places);
            light();
        };
        let settled = Memo::new(move |_| {
            moving.with(|m| m.iter().map(|f| f.hash.clone()).collect::<BTreeSet<_>>())
        });
        // Finished transfers, and how many of them are paused.
        let done = Memo::new(move |_| {
            self.rows.with(|rows| {
                let mut counts = (0usize, 0usize);
                for row in rows.iter().filter(|r| finished(r)) {
                    counts.0 += 1;
                    let bucket = transfer_bucket(&row.state, &row.client_state);
                    counts.1 += usize::from(bucket == TransferBucket::Paused);
                }
                counts
            })
        });
        Effect::new(move |_| {
            again.track();
            present.track();
            settled.with(|_| ());
            all.track();
            report.track();
            after_layout(draw);
        });
        // Rates change every second. The lights follow at a calmer pace.
        let last = StoredValue::new(0.0_f64);
        Effect::new(move |_| {
            self.rows.track();
            let now = js_sys::Date::now();
            if now - last.get_value() >= 6_000.0 {
                last.set_value(now);
                light();
            }
        });
        let summary = move || match report.get() {
            None => "Loading…".to_string(),
            Some(Err(())) => "The list of transfers could not be read.".into(),
            Some(Ok(_)) => {
                let (all, paused) = done.get();
                seeding_line(all, lit.with(BTreeSet::len), paused)
            }
        };
        let rate = move |hash: &str| {
            self.rows
                .try_with_untracked(|rows| {
                    rows.iter()
                        .find(|r| r.hash == hash && r.ul > 0)
                        .map(|r| crate::api::fmt_pre("Uploading ", &fmt_speed(r.ul)))
                })
                .flatten()
        };
        view! {
            <div class="stages">{shelf}</div>
            <section class="wall-block" aria-label="Seeding">
                <div class="sheet-head">
                    <h3>"Seeding"</h3>
                    <span>{summary}</span>
                    {show_all(hidden, all)}
                </div>
                {board.view("Seeding, newest first", || false, wall::opener(self.app, self.inspector))}
                {board.loupe(report, rate)}
            </section>
        }
        .into_any()
    }

    fn stage_group(self, moving: Memo<Vec<Frame>>, stage: Stage, title: &'static str) -> AnyView {
        let mine = Memo::new(move |_| {
            moving.with(|all| {
                all.iter()
                    .filter(|f| f.stage == stage)
                    .cloned()
                    .collect::<Vec<_>>()
            })
        });
        let count = Memo::new(move |_| mine.with(Vec::len));
        let wrong = stage == Stage::Wrong;
        d::show_if(
            move || count.get() > 0,
            move || {
                let more = d::dyn_v(move || {
                    if count.get() <= MAX_CARDS {
                        return d::empty();
                    }
                    d::btn("btn sm", "See them all in the list", move || {
                        self.arrange.set(LIST.into())
                    })
                });
                view! {
                    <section class="stage-group" aria-label=title>
                        <div class="sheet-head">
                            <h3 class:wrong-text=wrong>{title}</h3>
                            <span>{move || wall::thousands(count.get() as u64)}</span>
                            {more}
                        </div>
                        <div class="arrivals">
                            <For each=move || mine.with(|all| {
                                    all.iter().take(MAX_CARDS).cloned().collect::<Vec<_>>()
                                })
                                key=|f| (f.hash.clone(), f.name.clone(), f.poster.is_some(), f.missing)
                                children=move |f| self.card(mine, f) />
                        </div>
                    </section>
                }
                .into_any()
            },
        )
    }

    fn card(self, all: Memo<Vec<Frame>>, frame: Frame) -> AnyView {
        let hash = frame.hash.clone();
        let class = match frame.stage {
            Stage::Wrong if frame.missing => "frame torn",
            Stage::Wrong => "frame snapped",
            Stage::Paused => "frame paused",
            _ => "frame",
        };
        let wrong = frame.stage == Stage::Wrong;
        let title = frame.title();
        let picture = frame.poster.clone().unwrap_or_default();
        let live = Memo::new(move |_| {
            all.with(|all| {
                all.iter()
                    .find(|f| f.hash == hash)
                    .map(|f| (f.percent, f.state()))
            })
            .unwrap_or_default()
        });
        let hash = frame.hash;
        let inspector = self.inspector;
        d::btn_kids(
            "arrival",
            String::new(),
            String::new(),
            Box::new(move || inspector.open(hash.clone(), "general")),
            vec![
                poster(class, picture, Box::new(move || live.get().0)),
                d::strong_cls("sensitive-text", title),
                d::span_dyn(
                    if wrong { "wrong-text" } else { "field-hint" },
                    Box::new(move || live.get().1),
                ),
            ],
        )
    }

    fn by_space(
        self,
        report: Report,
        present: Memo<BTreeSet<String>>,
        freed: RwSignal<Option<Sums>>,
    ) -> AnyView {
        let audit = RwSignal::new(Option::<Result<Value, ()>>::None);
        // The last check failed, so what is shown is from an earlier one.
        let old = crate::components::dom::sig_bool(false);
        let app = self.app;
        let busy = StoredValue::new(false);
        Effect::new(move |_| {
            // A new list of transfers needs a new answer about each of them.
            report.track();
            let _ = app.refresh_tick.get();
            if busy.get_value() {
                return;
            }
            busy.set_value(true);
            spawn_req_res(
                "GET",
                "/api/v1/guardian/audit".into(),
                None,
                Box::new(move |result| {
                    let _ = busy.try_set_value(false);
                    let result = result.map_err(|_| ());
                    let _ = old.try_set(result.is_err());
                    if result.is_ok() || audit.try_get_untracked().flatten().is_none() {
                        let _ = audit.try_set(Some(result));
                    }
                }),
            );
        });
        let known = Memo::new(move |_| {
            let wall = report.get()?.ok()?;
            audit.with(|a| verdicts(a.as_ref()?.as_ref().ok()?, &wall))
        });
        // Positions on the wall for each group, largest first.
        let groups = Memo::new(move |_| {
            let mut groups: HashMap<u8, Vec<usize>> = HashMap::new();
            let Some(Ok(wall)) = report.get() else {
                return groups;
            };
            known.with(|known| {
                let Some(known) = known else { return };
                present.with(|present| {
                    for (at, f) in wall.frames.iter().enumerate() {
                        if matches!(f.stage, Stage::Here | Stage::Importing)
                            && present.contains(&f.hash)
                        {
                            let verdict = known.get(&f.hash).unwrap_or(&Verdict::UNKNOWN);
                            groups.entry(verdict.loss as u8).or_default().push(at);
                        }
                    }
                });
            });
            for list in groups.values_mut() {
                crate::api::sort_slice_by_key(list, |at| std::cmp::Reverse(wall.frames[*at].bytes));
            }
            groups
        });
        // Show unshared bytes where known and total size for the other groups.
        let total = move |loss: Loss| {
            let Some(Ok(wall)) = report.get() else {
                return (0, 0);
            };
            groups.with(|g| {
                known.with(|known| {
                    g.get(&(loss as u8)).map_or((0, 0), |list| {
                        let bytes = list
                            .iter()
                            .filter_map(|at| wall.frames.get(*at))
                            .map(|f| match known.as_ref().and_then(|k| k.get(&f.hash)) {
                                Some(v) if loss.gives() => v.frees,
                                _ => f.bytes,
                            })
                            .fold(0u64, u64::saturating_add);
                        (list.len(), bytes)
                    })
                })
            })
        };
        Effect::new(move |_| {
            freed.set(known.with(Option::is_some).then(|| Sums {
                frees: total(Loss::Frees),
                kept: total(Loss::Kept),
                unknown: total(Loss::Unknown).0,
            }))
        });
        // Each choice remembers why it was made. When that no longer holds, or
        // the transfer has left the board, it is not chosen any more.
        let chosen = RwSignal::new(Chosen::new());
        let dropped = crate::components::dom::sig_usize(0);
        let place = move |hash: &str| {
            known
                .with_untracked(|k| k.as_ref().map(|k| k.get(hash).copied()))
                .map(|v| v.unwrap_or(Verdict::UNKNOWN).loss)
        };
        Effect::new(move |_| {
            let Some(Ok(wall)) = report.get() else {
                return;
            };
            let now: HashMap<&str, Loss> = groups.with(|g| {
                Loss::ALL
                    .iter()
                    .flat_map(|loss| {
                        g.get(&(*loss as u8))
                            .into_iter()
                            .flatten()
                            .filter_map(|at| Some((wall.frames.get(*at)?.hash.as_str(), *loss)))
                    })
                    .collect()
            });
            let left = chosen.with_untracked(|c| still(c, &now));
            let gone = chosen.with_untracked(Chosen::len) - left.len();
            if gone > 0 {
                dropped.set(gone);
                chosen.set(left);
            }
        });
        let again = RwSignal::new(());
        wall::on_resize(again);
        let mut sections = Loss::ALL
            .into_iter()
            .map(|loss| {
                let board = Board::new();
                let all = crate::components::dom::sig_bool(false);
                let hidden = crate::components::dom::sig_usize(0);
                let count = Memo::new(move |_| total(loss));
                let draw = move || {
                    let Some(Some(Ok(wall))) = report.try_get_untracked() else {
                        return;
                    };
                    let Some(list) = groups
                        .try_with_untracked(|g| g.get(&(loss as u8)).cloned())
                        .map(Option::unwrap_or_default)
                    else {
                        return;
                    };
                    let list: Vec<usize> = list
                        .into_iter()
                        .filter(|at| *at < wall.frames.len())
                        .collect();
                    let bytes: Vec<u64> = list.iter().map(|at| wall.frames[*at].bytes).collect();
                    let width = board.width();
                    let sizes = by_weight(&bytes, width, smallest());
                    let (places, more) = capped(
                        list.into_iter().zip(sizes).collect(),
                        width,
                        all.try_get_untracked().unwrap_or(true),
                    );
                    hidden.set(more);
                    board.draw(&wall, &places);
                    let _ = chosen.try_with_untracked(|c| board.press(&keys(c)));
                };
                Effect::new(move |_| {
                    again.track();
                    groups.with(|_| ());
                    all.track();
                    after_layout(draw);
                });
                Effect::new(move |_| chosen.with(|c| board.press(&keys(c))));
                let (title, why) = loss.words();
                let choose_all = (loss == Loss::Frees).then(|| {
                    d::dyn_v(move || {
                        let (n, _) = count.get();
                        let label = if n == 1 {
                            "Choose it".to_string()
                        } else {
                            crate::api::fmt_pre("Choose all ", &wall::thousands(n as u64))
                        };
                        d::btn_aria(
                            "btn sm",
                            label,
                            String::new(),
                            String::new(),
                            false,
                            move || {
                                let Some(Ok(wall)) = report.get_untracked() else {
                                    return;
                                };
                                groups.with_untracked(|g| {
                                    let Some(list) = g.get(&(loss as u8)) else {
                                        return;
                                    };
                                    dropped.set(0);
                                    chosen.update(|c| {
                                        c.extend(
                                            list.iter()
                                                .filter_map(|at| wall.frames.get(*at))
                                                .map(|f| (f.hash.clone(), loss)),
                                        )
                                    });
                                });
                            },
                        )
                    })
                });
                view! {
                    <section class="space-group" class:shared=loss == Loss::Shared
                        aria-label=title hidden=move || count.get().0 == 0>
                        <h3>{title}</h3>
                        <p>
                            <strong>{move || {
                                let (n, bytes) = count.get();
                                crate::api::sbuf!(wall::thousands(n as u64), ", ", fmt_bytes(bytes), ". ")
                            }}</strong>
                            {why}
                        </p>
                        <div class="flex wrap g-6">{choose_all}{show_all(hidden, all)}</div>
                        {board.view(title, || false, move |hash| {
                            dropped.set(0);
                            let loss = place(&hash).unwrap_or(loss);
                            chosen.update(|c| {
                                if c.remove(&hash).is_none() {
                                    c.insert(hash, loss);
                                }
                            })
                        })}
                        {board.loupe(report, move |_| Some(loss.words().0.into()))}
                    </section>
                }
                .into_any()
            })
            .collect::<Vec<_>>();
        let shared = sections.pop();
        let notice = d::dyn_v(move || {
            let failed = matches!(report.get(), Some(Err(())))
                || audit.with(|a| {
                    a.as_ref().is_some_and(|a| {
                        a.as_ref()
                            .map_or(true, |a| a.get("entries").is_none_or(|e| !e.is_array()))
                    })
                });
            if failed {
                return d::el_role(
                    "banner warn",
                    "status",
                    String::new(),
                    false,
                    vec![
                        d::text("Monarr could not check what removing these would do."),
                        d::btn("btn sm", "Try again", move || app.trigger_refresh()),
                    ],
                );
            }
            if known.with(Option::is_none) {
                return crate::components::dom::p_s(
                    "field-hint",
                    "Checking what each transfer shares…",
                );
            }
            if audit.with(|a| matches!(a, Some(Ok(a)) if b_field(a, &["hydration_degraded"]))) {
                return crate::components::dom::p_s(
                    "field-hint",
                    "Some files could not be checked. Unshared file sizes are unavailable.",
                );
            }
            if old.get() {
                return d::el_role(
                    "banner",
                    "status",
                    String::new(),
                    false,
                    vec![
                        d::text("The latest check failed, so this may be out of date."),
                        d::btn("btn sm", "Try again", move || app.trigger_refresh()),
                    ],
                );
            }
            d::empty()
        });
        view! {
            {notice}
            <div class="spaces"><div class="space-lose">{sections}</div>{shared}</div>
            {self.tray(report, known, chosen, dropped)}
        }
        .into_any()
    }

    /// What is chosen, how much is unshared, and the way to a preview.
    fn tray(
        self,
        report: Report,
        known: Memo<Option<Verdicts>>,
        chosen: RwSignal<Chosen>,
        dropped: RwSignal<usize>,
    ) -> AnyView {
        let Self {
            app,
            rows,
            inspector,
            ..
        } = self;
        let sums = Memo::new(move |_| {
            let Some(Ok(wall)) = report.get() else {
                return Weight::default();
            };
            chosen.with(|chosen| known.with(|known| weigh(&wall, known.as_ref(), chosen)))
        });
        let moved = move || {
            let n = dropped.get();
            (n > 0).then(|| {
                format!(
                    " {} no longer chosen, because what removing {} does has changed.",
                    if n == 1 {
                        "One is".into()
                    } else {
                        format!("{} are", wall::thousands(n as u64))
                    },
                    if n == 1 { "it" } else { "them" }
                )
            })
        };
        d::show_if(
            move || chosen.with(|c| !c.is_empty()) || dropped.get() > 0,
            move || {
                let any = move || chosen.with(|c| !c.is_empty());
                view! {
                    <div class="tray" role="region" aria-label="Chosen transfers">
                        <p role="status">
                            <strong>{move || any().then(|| format!(
                                "{} chosen, {}. ",
                                wall::thousands(chosen.with(Chosen::len) as u64),
                                fmt_bytes(sums.get().all)
                            ))}</strong>
                            {move || any().then(|| weight_line(sums.get()))}
                            {moved}
                        </p>
                        {d::show_if(any, move || {
                            d::btn("btn primary", "See what removing does", move || {
                                if !app.can_review_change() {
                                    return;
                                }
                                let hashes: Vec<String> =
                                    chosen.with_untracked(|c| c.keys().cloned().collect());
                                if let Some(target) =
                                    rows.with_untracked(|rows| target(rows, hashes))
                                {
                                    app.transfer_remove_target.set(Some(target));
                                }
                            })
                        })}
                        {d::show_if(
                            move || chosen.with(|c| c.len() == 1),
                            move || d::btn("btn", "Details", move || {
                                if let Some(hash) =
                                    chosen.with_untracked(|c| c.keys().next().cloned())
                                {
                                    inspector.open(hash, "general");
                                }
                            }),
                        )}
                        {d::btn("btn", "Choose none", move || {
                            dropped.set(0);
                            chosen.set(Chosen::new());
                        })}
                    </div>
                }
                .into_any()
            },
        )
    }
}

/// Every chosen transfer, with what removing it did when it was chosen.
type Chosen = std::collections::BTreeMap<String, Loss>;

fn keys(chosen: &Chosen) -> BTreeSet<String> {
    chosen.keys().cloned().collect()
}

/// The choices that still mean what they meant.
fn still(chosen: &Chosen, now: &HashMap<&str, Loss>) -> Chosen {
    chosen
        .iter()
        .filter(|(hash, loss)| now.get(hash.as_str()) == Some(*loss))
        .map(|(hash, loss)| (hash.clone(), *loss))
        .collect()
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Weight {
    all: u64,
    frees: u64,
    held: usize,
}

/// Total size, confirmed unshared bytes, and what is held.
fn weigh(wall: &Wall, known: Option<&Verdicts>, chosen: &Chosen) -> Weight {
    wall.frames
        .iter()
        .filter(|f| chosen.contains_key(&f.hash))
        .fold(Weight::default(), |sum, f| {
            let v = known
                .and_then(|k| k.get(&f.hash))
                .unwrap_or(&Verdict::UNKNOWN);
            Weight {
                all: sum.all.saturating_add(f.bytes),
                frees: sum.frees.saturating_add(v.frees),
                held: sum.held + usize::from(v.held),
            }
        })
}

fn weight_line(sum: Weight) -> String {
    // One that is held stops the whole request, so that comes first.
    match (sum.held, sum.frees) {
        (1, _) => "A rule, a tag or a tracker holds one of them, so Monarr will not remove these together.".into(),
        (n, _) if n > 1 => format!(
            "Rules, tags or trackers hold {} of them, so Monarr will not remove these.",
            wall::thousands(n as u64)
        ),
        (_, 0) => "Check the preview to see which files can move.".into(),
        (_, bytes) => format!("About {} in unshared files. Moving them to .RecycleBin keeps that space in use.", fmt_bytes(bytes)),
    }
}

/// The same request the list makes, so both go through one preview.
fn target(rows: &[Arc<TransferRow>], hashes: Vec<String>) -> Option<TransferRemoveTarget> {
    let picked: Vec<&TransferRow> = rows
        .iter()
        .map(std::ops::Deref::deref)
        .filter(|r| hashes.contains(&r.hash))
        .collect();
    let first = picked.first()?;
    let one = hashes.len() == 1;
    Some(TransferRemoveTarget {
        label: if one {
            first.name.clone()
        } else {
            crate::api::fmt_suf(&hashes.len(), " selected transfers")
        },
        tracker: if one {
            first.tracker.clone()
        } else {
            "Multiple trackers".into()
        },
        is_private: picked.iter().any(|r| r.is_private),
        hashes,
    })
}

fn arrival_line(rows: &[Arc<TransferRow>]) -> String {
    let coming: Vec<i64> = rows
        .iter()
        .filter(|r| stage(r) == Stage::Coming)
        .map(|r| r.eta().unwrap_or(0))
        .collect();
    let last = coming.iter().copied().max().unwrap_or_default();
    match coming.len() {
        0 => "Nothing is arriving.".into(),
        // One transfer without an estimate makes "all" a guess.
        n if coming.iter().any(|eta| *eta <= 0) => {
            format!("{} on the way.", plural(n, "transfer", "transfers"))
        }
        1 => format!("One transfer, here in {}.", fmt_duration(last)),
        n => format!(
            "All {} are here in {}.",
            wall::thousands(n as u64),
            fmt_duration(last)
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(state: &str, client: &str, progress: f64, eta: i64) -> Arc<TransferRow> {
        Arc::new(TransferRow::from_value(&json!({
            "info_hash": format!("{state}{client}{eta}"), "name": "Glass.Harbor.S01E04.720p.WEB",
            "state": state, "client_state": client, "progress": progress, "eta_secs": eta,
            "total_bytes": 5 * GIB, "backend": "qbittorrent",
        })))
    }

    #[test]
    fn stages_follow_the_same_rules_as_the_list() {
        assert!(stage(&row("downloading", "stalledDL", 0.4, 0)) == Stage::Wrong);
        assert!(stage(&row("error", "missingFiles", 1.0, 0)) == Stage::Wrong);
        assert!(stage(&row("downloading", "downloading", 0.4, 60)) == Stage::Coming);
        assert!(stage(&row("queued", "queuedDL", 0.0, 0)) == Stage::Coming);
        assert!(stage(&row("paused", "pausedDL", 0.4, 0)) == Stage::Paused);
        // An idle seed is fine, and so is a finished one that was paused.
        assert!(stage(&row("seeding", "stalledUP", 1.0, 0)) == Stage::Here);
        assert!(stage(&row("paused", "pausedUP", 1.0, 0)) == Stage::Here);
        assert!(live(&row("seeding", "uploading", 1.0, 0), None).is_none());
        let frame = live(&row("downloading", "downloading", 0.999, 60), None).unwrap();
        assert_eq!((frame.percent, frame.eta), (99, 60));
        assert_eq!(frame.name, "Glass Harbor S01E04 · 720p");
    }

    #[test]
    fn arrivals_only_promise_a_time_when_every_estimate_is_known() {
        let coming = |eta| row("downloading", "downloading", 0.4, eta);
        assert_eq!(arrival_line(&[]), "Nothing is arriving.");
        assert_eq!(arrival_line(&[coming(720)]), "One transfer, here in 12m.");
        assert_eq!(
            arrival_line(&[coming(60), coming(720)]),
            "All 2 are here in 12m."
        );
        assert_eq!(
            arrival_line(&[coming(60), coming(0)]),
            "2 transfers on the way."
        );
        // qBittorrent sends this for a transfer that will never finish.
        assert_eq!(
            arrival_line(&[coming(60), coming(8_640_000)]),
            "2 transfers on the way."
        );
    }

    #[test]
    fn the_seeding_line_counts_each_finished_transfer_once() {
        assert_eq!(seeding_line(5, 0, 0), "5 ready for anyone who asks.");
        assert_eq!(
            seeding_line(5, 2, 0),
            "2 uploading now. The other 3 are ready for anyone who asks."
        );
        assert_eq!(
            seeding_line(5, 2, 2),
            "2 uploading now. The other 1 is ready for anyone who asks. 2 paused."
        );
        assert_eq!(seeding_line(2, 2, 0), "2 uploading now.");
    }

    fn entry(class: &str, on_disk: u64, only_here: u64) -> Value {
        json!({ "info_hash": "a", "classification": class, "shared_hardlinks": 0,
            "disk_bytes": on_disk, "only_here_bytes": only_here })
    }

    #[test]
    fn only_what_the_server_measured_can_promise_space() {
        let of = |e: Value| {
            let v = verdict(Some(&e), Stage::Here);
            (v.loss, v.frees, v.held)
        };
        assert_eq!(
            of(entry("eligible_for_prune", 700, 700)),
            (Loss::Frees, 700, false)
        );
        // Part of it is in the library. Only the rest comes back.
        assert_eq!(
            of(entry("unregistered", 700, 300)),
            (Loss::Frees, 300, false)
        );
        // Monarr refuses to remove these, so they are never offered.
        assert_eq!(
            of(entry("protected_bonus", 700, 700)),
            (Loss::Kept, 700, true)
        );
        assert_eq!(of(entry("protected_tag", 700, 0)), (Loss::Shared, 0, true));
        // Time still owed matters more than the space.
        assert_eq!(of(entry("protected_hn_r", 700, 700)), (Loss::Owed, 0, true));
        // A note left out of the library is not space.
        assert_eq!(
            of(entry("eligible_for_prune", 700, 30)),
            (Loss::Shared, 0, false)
        );
        // Nobody has checked what these owe.
        for class in ["pending_reannounce", "active_downloading", ""] {
            assert_eq!(of(entry(class, 700, 700)).0, Loss::Unknown, "{class}");
        }
        // No measurement means no answer, even without a second link.
        let bare = json!({ "classification": "eligible_for_prune", "shared_hardlinks": 0 });
        assert_eq!(of(bare).0, Loss::Unknown);
        assert_eq!(verdict(None, Stage::Here), Verdict::UNKNOWN);
        assert_eq!(
            verdict(
                Some(&entry("eligible_for_prune", 700, 700)),
                Stage::Importing
            )
            .loss,
            Loss::NotFiled
        );
    }

    #[test]
    fn only_a_complete_audit_can_promise_free_space() {
        let wall = Wall::parse(&json!({ "transfers": [
            { "info_hash": "a", "name": "A", "state": "seeding", "total_bytes": 7 },
            { "info_hash": "b", "name": "B", "state": "seeding", "total_bytes": 5 },
        ]}))
        .unwrap();
        let chosen = Chosen::from([("a".into(), Loss::Frees), ("b".into(), Loss::Unknown)]);
        let weight = |known: Option<&Verdicts>| {
            let w = weigh(&wall, known, &chosen);
            (w.all, w.frees, w.held)
        };
        let mut audit = json!({ "entries": [entry("eligible_for_prune", 7, 6)] });
        let known = verdicts(&audit, &wall).unwrap();
        assert_eq!(known["b"], Verdict::UNKNOWN);
        assert_eq!(weight(Some(&known)), (12, 6, 0));
        assert_eq!(weight(None), (12, 0, 0));
        audit["hydration_degraded"] = json!(true);
        let known = verdicts(&audit, &wall).unwrap();
        assert_eq!(weight(Some(&known)), (12, 0, 0));
        assert!(verdicts(&json!({ "error": "no" }), &wall).is_none());
        let held = verdicts(&json!({ "entries": [entry("protected_tag", 7, 7)] }), &wall).unwrap();
        assert_eq!(weight(Some(&held)), (12, 7, 1));
        assert!(weight_line(weigh(&wall, Some(&held), &chosen)).contains("will not remove"));
    }

    #[test]
    fn a_choice_ends_when_its_reason_does() {
        let chosen = Chosen::from([("a".into(), Loss::Frees), ("b".into(), Loss::Frees)]);
        assert_eq!(
            still(
                &chosen,
                &HashMap::from([("a", Loss::Frees), ("b", Loss::Frees)])
            ),
            chosen
        );
        // One now owes time and one has left the board.
        assert!(still(&chosen, &HashMap::from([("a", Loss::Owed)])).is_empty());
    }

    #[test]
    fn the_first_line_never_claims_more_than_is_known() {
        let line = |frees, kept, unknown| {
            let (a, b) = space_line(Sums {
                frees,
                kept,
                unknown,
            });
            format!("{a} {b}")
        };
        assert_eq!(
            line((3, 2 * GIB), (1, GIB), 0),
            "3 transfers have 2.00 GiB in unshared files. Files in .RecycleBin still use disk space."
        );
        assert_eq!(
            line((3, 2 * GIB), (1, GIB), 4),
            "3 transfers have 2.00 GiB in unshared files. Another 4 could not be checked."
        );
        assert_eq!(
            line((0, 0), (1, GIB), 4),
            "No files ready to move. 1 transfer holds 1.00 GiB, but a rule or a tag keeps it."
        );
        assert_eq!(
            line((0, 0), (0, 0), 4),
            "No unshared files confirmed. 4 transfers could not be checked."
        );
        assert!(line((0, 0), (0, 0), 0).starts_with("No files ready to move."));
    }

    #[test]
    fn heavier_transfers_are_never_drawn_smaller() {
        let mut bytes: Vec<u64> = (0..900).map(|n| n * n * GIB / 9_000).collect();
        bytes.reverse();
        for width in [0.0, 366.0, 1_374.0] {
            let sizes = by_weight(&bytes, width, 4);
            assert_eq!(sizes.len(), bytes.len());
            assert!(sizes.windows(2).all(|w| w[0] <= w[1]));
        }
        // Two large files do not fill a line, so they share the next size.
        let sizes = by_weight(&[50 * GIB, 45 * GIB, GIB / 2], 1_374.0, 4);
        assert_eq!(sizes, [4, 4, 4]);
        assert!(by_weight(&bytes, 366.0, 2).iter().all(|s| *s <= 2));
        assert!(by_weight(&[], 366.0, 4).is_empty());
    }

    #[test]
    fn removal_goes_through_the_same_preview_as_the_list() {
        let mut a = row("seeding", "uploading", 1.0, 0);
        Arc::make_mut(&mut a).is_private = true;
        let b = row("seeding", "stalledUP", 1.0, 0);
        let one = target(&[a.clone(), b.clone()], vec![b.hash.clone()]).unwrap();
        assert_eq!(one.label, b.name);
        assert!(!one.is_private);
        let both = target(
            &[a.clone(), b.clone()],
            vec![a.hash.clone(), b.hash.clone()],
        )
        .unwrap();
        assert!(both.is_private && both.hashes.len() == 2);
        assert!(target(&[a], vec!["gone".into()]).is_none());
    }
}
