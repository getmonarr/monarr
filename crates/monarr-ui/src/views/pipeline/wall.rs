//! Every transfer as a small poster, so what is wrong or unfinished stands out
//! from what is fine. Real buttons, one Tab stop: arrow keys move between them.
use super::inspection::{valid_hash, Inspector};
use super::*;
use crate::state::TransferFocus;
use crate::views::overview::{open_workspace, transfer_title};
use std::sync::Arc;
use web_sys::{Element, HtmlElement};

/// Where a transfer is on its way into the library, most urgent first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Stage {
    Wrong,
    Coming,
    Paused,
    Importing,
    Here,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Frame {
    pub hash: String,
    /// The library's name, or a readable release name without one.
    pub name: String,
    pub part: String,
    pub poster: Option<String>,
    /// The title's position on the sheet of small posters.
    pub place: Option<usize>,
    pub stage: Stage,
    pub missing: bool,
    pub percent: i64,
    pub eta: i64,
    pub bytes: u64,
    pub added: i64,
    pub seeded: i64,
    pub tracker: String,
}

impl Frame {
    pub(super) fn state(&self) -> String {
        match self.stage {
            Stage::Wrong if self.missing => "Files are missing".into(),
            Stage::Wrong if self.percent < 100 => format!("Stopped at {}%", self.percent),
            Stage::Wrong => "Stopped with an error".into(),
            Stage::Coming if self.eta > 0 => format!(
                "{}% here, {} left",
                self.percent,
                crate::api::fmt_duration(self.eta)
            ),
            Stage::Coming => format!("{}% here", self.percent),
            Stage::Paused => format!("Paused at {}%", self.percent),
            Stage::Importing => "Here, not in the library yet".into(),
            Stage::Here => "Here".into(),
        }
    }

    pub(super) fn title(&self) -> String {
        match self.part.as_str() {
            "" => self.name.clone(),
            part => format!("{} {part}", self.name),
        }
    }

    fn label(&self) -> String {
        format!(
            "{}. {}. {}",
            self.title(),
            self.state(),
            fmt_bytes(self.bytes)
        )
    }

    fn class(&self) -> &'static str {
        match self.stage {
            Stage::Wrong if self.missing => " torn",
            Stage::Wrong => " snapped",
            Stage::Coming => " coming",
            Stage::Paused => " coming paused",
            Stage::Importing | Stage::Here => "",
        }
    }
}

#[derive(Default)]
pub(crate) struct Wall {
    pub frames: Vec<Frame>,
    /// Address of the sheet of small posters and how many sit side by side.
    pub sheet: Option<(String, usize)>,
}

fn stage(row: &Value, unfinished: bool) -> Stage {
    let state = s_field(row, &["state"]);
    if state == "error" || b_field(row, &["stalled"]) || b_field(row, &["missing_files"]) {
        Stage::Wrong
    } else if !unfinished {
        if b_field(row, &["importing"]) {
            Stage::Importing
        } else {
            Stage::Here
        }
    } else if state == "paused" {
        Stage::Paused
    } else {
        Stage::Coming
    }
}

impl Wall {
    pub(crate) fn parse(v: &Value) -> Option<Self> {
        let rows = v.get("transfers")?.as_array()?;
        let titles = arr_field(v, &["titles"]);
        let mut frames: Vec<Frame> = rows
            .iter()
            .map(|row| {
                let place = row
                    .get("title")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .filter(|n| *n < titles.len());
                let title = place.map(|n| &titles[n]);
                let progress = row.get("progress").and_then(Value::as_f64);
                Frame {
                    hash: s_field(row, &["info_hash"]).into(),
                    name: title.map_or_else(
                        || transfer_title(s_field(row, &["name"])),
                        |t| s_field(t, &["title"]).into(),
                    ),
                    part: s_field(row, &["part"]).into(),
                    poster: title
                        .map(|t| s_field(t, &["poster_url"]).to_string())
                        .filter(|url| !url.is_empty()),
                    place,
                    stage: stage(row, progress.is_some()),
                    missing: b_field(row, &["missing_files"]),
                    // An unfinished download must not read as complete.
                    percent: progress.map_or(100, |p| ((p * 100.0) as i64).clamp(0, 99)),
                    eta: i_field(row, &["eta_secs"]),
                    bytes: row
                        .get("total_bytes")
                        .and_then(Value::as_u64)
                        .unwrap_or_default(),
                    added: i_field(row, &["added_at"]),
                    seeded: i_field(row, &["seed_time_secs"]),
                    tracker: s_field(row, &["tracker"]).into(),
                }
            })
            .collect();
        crate::api::sort_slice_by(&mut frames, |a, b| {
            b.added.cmp(&a.added).then_with(|| a.hash.cmp(&b.hash))
        });
        let sheet = v.get("sheet").and_then(|sheet| {
            let url = s_field(sheet, &["url"]);
            let columns = sheet.get("columns")?.as_u64()? as usize;
            // A style property resolves addresses on its own terms, so give it a full one.
            let origin = crate::api::window().location().origin().ok()?;
            (!url.is_empty() && columns > 0).then(|| (format!("{origin}{url}"), columns))
        });
        Some(Self { frames, sheet })
    }
}

/// A position in `Wall::frames` and the size it is drawn at.
pub(crate) type Place = (usize, u8);

pub(crate) type Report = RwSignal<Option<Result<Arc<Wall>, ()>>>;

/// The least time between two reads of the full list.
const PACE: f64 = 20_000.0;

/// The full list is large and most of it never changes, so it is read at a
/// slower pace: when the page refreshes, or when `changed` tracks a change.
pub(crate) fn report(app: AppState, changed: impl Fn() + Send + Sync + 'static) -> Report {
    let report: Report = RwSignal::new(None);
    let last = StoredValue::new(0.0_f64);
    let busy = StoredValue::new(false);
    let late = RwSignal::new(());
    let timer = StoredValue::new(None::<TimeoutHandle>);
    on_cleanup(move || {
        if let Some(timer) = timer.try_get_value().flatten() {
            timer.clear();
        }
    });
    Effect::new(move |_| {
        let _ = app.refresh_tick.get();
        changed();
        late.track();
        let wait = if busy.get_value() {
            PACE
        } else {
            PACE - (js_sys::Date::now() - last.get_value())
        };
        if wait > 0.0 {
            // Too soon. One read later covers every request until then.
            if timer.with_value(Option::is_none) {
                let again = move || {
                    let _ = timer.try_set_value(None);
                    let _ = late.try_set(());
                };
                let wait = std::time::Duration::from_millis(wait.min(PACE) as u64);
                timer.set_value(set_timeout_with_handle(again, wait).ok());
            }
            return;
        }
        busy.set_value(true);
        spawn_req_res(
            "GET",
            "/api/v1/transfers/wall".into(),
            None,
            Box::new(move |result| {
                let _ = busy.try_set_value(false);
                let wall = result.ok().as_ref().and_then(Wall::parse);
                // Ask again at the next check after a failure.
                if wall.is_some() {
                    let _ = last.try_set_value(js_sys::Date::now());
                }
                // Keep what is on screen when one check fails.
                if wall.is_some() || report.try_get_untracked().flatten().is_none() {
                    let _ = report.try_set(Some(wall.map(Arc::new).ok_or(())));
                }
            }),
        );
    });
    report
}

/// Frame widths in pixels, largest first. The stylesheet uses the same numbers.
const WIDTHS: [f64; 5] = [104.0, 72.0, 50.0, 36.0, 26.0];
const GAPS: [f64; 5] = [12.0, 8.0, 6.0, 4.0, 3.0];

/// Room for the last gap on each line, so a full line ends at the page edge.
const OVERHANG: f64 = GAPS[0];

pub(super) fn per_row(size: usize, width: f64) -> usize {
    (((width + GAPS[size]) / (WIDTHS[size] + GAPS[size])).round() as usize).max(1)
}

/// Stretch or shrink a size a little so whole lines run edge to edge.
fn flush(size: usize, width: f64) -> f64 {
    let each = (width + GAPS[size]) / per_row(size, width) as f64 - GAPS[size];
    (each * 100.0).floor().max(100.0) / 100.0
}

/// The newest are the largest. Fill whole rows so no line mixes two sizes.
pub(super) fn receding(count: usize, width: f64, rows: &[usize]) -> Vec<u8> {
    let mut sizes = Vec::with_capacity(count);
    for (size, rows) in rows.iter().enumerate() {
        let room = per_row(size, width).saturating_mul(*rows);
        sizes.resize(count.min(sizes.len().saturating_add(room)), size as u8);
    }
    sizes
}

pub(crate) fn touch() -> bool {
    crate::api::window().navigator().max_touch_points() > 0
        && crate::api::window()
            .match_media("(pointer: coarse)")
            .ok()
            .flatten()
            .is_some_and(|m| m.matches())
}

type Nodes = HashMap<String, HtmlElement>;

#[derive(Clone, Copy)]
pub(crate) struct Board {
    root: NodeRef<leptos::html::Div>,
    nodes: StoredValue<Nodes, LocalStorage>,
    pub hover: RwSignal<Option<(String, f64, f64)>>,
}

fn html(el: Element) -> Option<HtmlElement> {
    el.dyn_into::<HtmlElement>().ok()
}

fn visible(el: &HtmlElement, bottom: f64) -> Option<(f64, f64, f64)> {
    let r = el.get_bounding_client_rect();
    (r.bottom() > 0.0 && r.top() < bottom && r.width() > 0.0)
        .then(|| (r.left(), r.top(), r.width()))
}

/// Most frames a move may animate. More than this stutters, so it cuts instead.
const MAX_MOVING: usize = 700;

impl Board {
    pub(crate) fn new() -> Self {
        Self {
            root: NodeRef::new(),
            nodes: StoredValue::new_local(Nodes::new()),
            hover: RwSignal::new(None),
        }
    }

    pub(crate) fn width(self) -> f64 {
        self.root.get_untracked().map_or(0.0, |root| {
            (f64::from(root.client_width()) - OVERHANG).max(0.0)
        })
    }

    /// Draw these frames in order. A frame keeps its element between drawings, so
    /// focus survives and the frame can move to its new place.
    pub(crate) fn draw(self, wall: &Wall, places: &[Place]) {
        let Some(root) = self.root.try_get_untracked().flatten() else {
            return;
        };
        let Some(doc) = crate::api::window().document() else {
            return;
        };
        let bottom = crate::api::window()
            .inner_height()
            .ok()
            .and_then(|h| h.as_f64())
            .unwrap_or(900.0);
        let focused = doc
            .active_element()
            .filter(|el| root.contains(Some(el)))
            .and_then(html);
        let style = HtmlElement::style(&root);
        let width = self.width();
        for size in 0..WIDTHS.len() {
            let _ = style.set_property(&format!("--w{size}"), &format!("{}px", flush(size, width)));
        }
        if let Some((url, columns)) = &wall.sheet {
            let _ = style.set_property("--sheet", &format!("url(\"{url}\")"));
            let _ = style.set_property("--columns", &columns.to_string());
        }
        self.nodes.update_value(|nodes| {
            let before: HashMap<String, (f64, f64, f64)> = nodes
                .iter()
                .filter_map(|(hash, el)| Some((hash.clone(), visible(el, bottom)?)))
                .collect();
            let mut keep = Nodes::with_capacity(places.len());
            let mut order = Vec::with_capacity(places.len());
            for &(at, size) in places {
                let Some(frame) = wall.frames.get(at) else {
                    continue;
                };
                let node = nodes
                    .remove(&frame.hash)
                    .or_else(|| doc.create_element("button").ok().and_then(html));
                let Some(node) = node else { continue };
                paint(&node, frame, size, wall);
                order.push(node.clone());
                keep.insert(frame.hash.clone(), node);
            }
            for gone in nodes.values() {
                Element::remove(gone);
            }
            // Most drawings change little. Move only what is out of place.
            let mut next = root.first_child();
            for node in &order {
                if next.as_ref().is_some_and(|at| at.is_same_node(Some(node))) {
                    next = node.next_sibling();
                } else {
                    let _ = root.insert_before(node, next.as_ref());
                }
            }
            *nodes = keep;
            slide(nodes, &before, bottom);
        });
        match focused {
            Some(el) if el.is_connected() => {
                let _ = el.focus();
            }
            _ => {
                let stop = root.query_selector(".shot[tabindex='0']").ok().flatten();
                if stop.is_none() {
                    if let Some(first) = root.query_selector(".shot").ok().flatten() {
                        let _ = first.set_attribute("tabindex", "0");
                    }
                }
            }
        }
    }

    /// Say which frames are chosen. Each becomes a toggle button.
    pub(crate) fn press(self, chosen: &BTreeSet<String>) {
        let _ = self.nodes.try_with_value(|nodes| {
            for (hash, el) in nodes {
                let on = if chosen.contains(hash) {
                    "true"
                } else {
                    "false"
                };
                if el.get_attribute("aria-pressed").as_deref() != Some(on) {
                    let _ = el.set_attribute("aria-pressed", on);
                }
            }
        });
    }

    /// Full colour for the frames in use now. The rest step back.
    pub(crate) fn light(self, lit: &BTreeSet<String>) {
        let _ = self.nodes.try_with_value(|nodes| {
            for (hash, el) in nodes {
                let _ = el
                    .class_list()
                    // Dimming only means something next to frames that are lit.
                    .toggle_with_force("idle", !lit.is_empty() && !lit.contains(hash));
            }
        });
    }

    fn frame_at(target: Option<web_sys::EventTarget>) -> Option<HtmlElement> {
        let el = target?.dyn_into::<Element>().ok()?;
        el.closest(".shot").ok().flatten().and_then(html)
    }

    fn point(self, target: Option<web_sys::EventTarget>) {
        let next = Self::frame_at(target).map(|el| {
            let r = el.get_bounding_client_rect();
            let hash = el.get_attribute("data-hash").unwrap_or_default();
            (hash, r.left() + r.width() / 2.0, r.top())
        });
        if self.hover.with_untracked(|now| *now != next) {
            self.hover.set(next);
        }
    }

    /// Up and down go to the nearest frame on the next line, whatever its size.
    fn step(self, from: &HtmlElement, key: &str) -> Option<HtmlElement> {
        let root = self.root.get_untracked()?;
        let all: Vec<HtmlElement> =
            std::iter::successors(root.first_element_child(), Element::next_element_sibling)
                .filter(|el| el.class_list().contains("shot"))
                .filter_map(html)
                .collect();
        let at = all.iter().position(|el| el == from)?;
        let next = match key {
            "ArrowLeft" => at.checked_sub(1)?,
            "ArrowRight" => at + 1,
            "Home" => 0,
            "End" => all.len() - 1,
            _ => {
                let down = key == "ArrowDown";
                let middle = from.offset_left() + from.offset_width() / 2;
                let line = |el: &HtmlElement| el.offset_top();
                let here = line(from);
                let next_line = if down {
                    all[at..].iter().map(line).find(|y| *y > here)?
                } else {
                    all[..at].iter().rev().map(line).find(|y| *y < here)?
                };
                all.iter()
                    .enumerate()
                    .filter(|(_, el)| line(el) == next_line)
                    .min_by_key(|(_, el)| {
                        (el.offset_left() + el.offset_width() / 2 - middle).abs()
                    })?
                    .0
            }
        };
        all.get(next).cloned()
    }

    pub(crate) fn view(
        self,
        label: &'static str,
        dim: impl Fn() -> bool + Send + Sync + 'static,
        open: impl Fn(String) + 'static,
    ) -> AnyView {
        view! {
            <div class="wall" class:hurt=dim role="group" aria-label=label node_ref=self.root
                on:click=move |ev| {
                    if let Some(hash) = Self::frame_at(ev.target())
                        .and_then(|el| el.get_attribute("data-hash"))
                    {
                        self.hover.set(None);
                        open(hash);
                    }
                }
                on:mouseover=move |ev| self.point(ev.target())
                on:mouseleave=move |_| self.hover.set(None)
                on:focusin=move |ev| self.point(ev.target())
                on:focusout=move |_| self.hover.set(None)
                on:keydown=move |ev| {
                    let key = ev.key();
                    if !matches!(key.as_str(), "ArrowLeft" | "ArrowRight" | "ArrowUp" | "ArrowDown" | "Home" | "End")
                        || ev.meta_key() || ev.ctrl_key() || ev.alt_key()
                    {
                        return;
                    }
                    let Some(from) = Self::frame_at(ev.target()) else { return };
                    ev.prevent_default();
                    if let Some(next) = self.step(&from, &key) {
                        // A click can focus a frame that is not the Tab stop.
                        let stop = self.root.get_untracked().and_then(|root| {
                            root.query_selector(".shot[tabindex='0']").ok().flatten()
                        });
                        if let Some(stop) = stop {
                            let _ = stop.set_attribute("tabindex", "-1");
                        }
                        let _ = next.set_attribute("tabindex", "0");
                        let _ = next.focus();
                    }
                }></div>
        }
        .into_any()
    }

    /// The frame under the pointer or focus, large enough to recognise.
    pub(crate) fn loupe(
        self,
        report: Report,
        extra: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    ) -> AnyView {
        d::dyn_v(move || {
            let Some((hash, x, y)) = self.hover.try_get().flatten() else {
                return d::empty();
            };
            let Some(Ok(wall)) = report.get_untracked() else {
                return d::empty();
            };
            let Some(frame) = wall.frames.iter().find(|f| f.hash == hash) else {
                return d::empty();
            };
            let mut lines = vec![
                d::strong_cls("sensitive-text", frame.title()),
                d::span_t(
                    if frame.stage == Stage::Wrong {
                        "wrong-text"
                    } else {
                        ""
                    },
                    frame.state(),
                ),
                d::span_t("", fmt_bytes(frame.bytes)),
            ];
            if !frame.tracker.is_empty() {
                lines.push(d::span_t("sensitive-text", frame.tracker.clone()));
            }
            if let Some(line) = extra(&frame.hash) {
                lines.push(d::span_t("", line));
            }
            let picture = frame.poster.clone().map(|url| {
                view! { <img src=url alt="" class="loupe-poster" /> }
            });
            view! {
                <div class="loupe" class:below={y < 330.0} aria-hidden="true"
                    style:--x=format!("{x}px") style:--y=format!("{y}px")>
                    {picture}
                    <div>{lines}</div>
                </div>
            }
            .into_any()
        })
    }
}

fn paint(node: &HtmlElement, frame: &Frame, size: u8, wall: &Wall) {
    let large = size < 3 && frame.poster.is_some();
    let small = !large && wall.sheet.is_some() && frame.poster.is_some();
    let picture = if large {
        " large"
    } else if small {
        ""
    } else {
        " bare"
    };
    let idle = if node.class_list().contains("idle") {
        " idle"
    } else {
        ""
    };
    let class = format!("shot s{size}{}{picture}{idle}", frame.class());
    if node.class_name() != class {
        node.set_class_name(&class);
    }
    let label = frame.label();
    if node.get_attribute("aria-label").as_deref() != Some(&label) {
        let _ = node.set_attribute("aria-label", &label);
    }
    if !node.has_attribute("data-hash") {
        let _ = node.set_attribute("type", "button");
        let _ = node.set_attribute("tabindex", "-1");
        let _ = node.set_attribute("data-hash", &frame.hash);
    }
    let style = node.style();
    let set = |key: &str, value: String| {
        if style.get_property_value(key).ok().as_ref() != Some(&value) {
            let _ = style.set_property(key, &value);
        }
    };
    if let (true, Some(url)) = (large, &frame.poster) {
        let origin = crate::api::window().location().origin().unwrap_or_default();
        set("--poster", format!("url(\"{origin}{url}\")"));
    }
    if let (true, Some(place), Some((_, columns))) = (small, frame.place, &wall.sheet) {
        set("--column", (place % columns).to_string());
        set("--row", (place / columns).to_string());
    }
    if frame.percent < 100 {
        set("--p", format!("{}%", frame.percent));
    }
}

/// Start each visible frame where it was, then let it travel to where it is.
fn slide(nodes: &Nodes, before: &HashMap<String, (f64, f64, f64)>, bottom: f64) {
    let mut moving = Vec::new();
    for (hash, el) in nodes {
        let Some(&(x, y, w)) = before.get(hash) else {
            continue;
        };
        let r = el.get_bounding_client_rect();
        if r.width() <= 0.0 || (r.top() > bottom * 1.5 && y > bottom) {
            continue;
        }
        let (dx, dy, scale) = (x - r.left(), y - r.top(), w / r.width());
        if dx.abs() > 1.0 || dy.abs() > 1.0 || (scale - 1.0).abs() > 0.02 {
            moving.push((el.clone(), dx, dy, scale));
        }
    }
    if moving.is_empty() || moving.len() > MAX_MOVING {
        return;
    }
    for (el, dx, dy, scale) in &moving {
        let from = format!("translate({dx}px,{dy}px) scale({scale})");
        let _ = el.style().set_property("transform", &from);
    }
    request_animation_frame(move || {
        for (el, ..) in &moving {
            let _ = el.class_list().add_1("moving");
            let _ = el.style().remove_property("transform");
        }
        set_timeout(
            move || {
                for (el, ..) in &moving {
                    let _ = el.class_list().remove_1("moving");
                }
            },
            std::time::Duration::from_millis(480),
        );
    });
}

/// Open a transfer without leaving the page when its details can be shown here.
pub(crate) fn opener(app: AppState, inspector: Inspector) -> impl Fn(String) + Copy {
    move |hash: String| {
        if valid_hash(&hash) {
            return inspector.open(hash, "general");
        }
        app.transfer_focus.set(Some(TransferFocus::Inspect {
            hash,
            tab: "general",
        }));
        open_workspace(app, Route::Pipeline(PipelineTab::Transfers));
    }
}

/// Redraw when the window's width changes, not on every scroll or keystroke.
pub(crate) fn on_resize(again: RwSignal<()>) {
    let width = StoredValue::new(0.0_f64);
    let handle = window_event_listener(leptos::ev::resize, move |_| {
        let now = crate::api::window()
            .inner_width()
            .ok()
            .and_then(|w| w.as_f64())
            .unwrap_or_default();
        if width.try_get_value().is_some_and(|w| w != now) {
            width.set_value(now);
            let _ = again.try_set(());
        }
    });
    on_cleanup(move || handle.remove());
}

pub(crate) fn home_wall(app: AppState) -> AnyView {
    let queue = expect_context::<crate::shell::nav::Queue>();
    let counts = Memo::new(move |_| {
        queue
            .report
            .with(|v| ["total", "arriving_total", "blocked"].map(|key| i_field(v, &[key])))
    });
    let report = report(app, move || counts.track());
    let board = Board::new();
    let again = RwSignal::new(());
    on_resize(again);
    let shown = crate::components::dom::sig_usize(0);
    let inspector = expect_context::<Inspector>();
    Effect::new(move |_| {
        again.track();
        let Some(Ok(wall)) = report.get() else { return };
        // Everything at once needs a pointer. A finger gets the newest, at a
        // size it can hit, and the rest in Activity.
        let rows: &[usize] = if touch() {
            &[1, 1, 6]
        } else {
            &[1, 1, 2, 3, usize::MAX]
        };
        let sizes = receding(wall.frames.len(), board.width(), rows);
        shown.set(sizes.len());
        let places: Vec<Place> = sizes.into_iter().enumerate().collect();
        board.draw(&wall, &places);
    });
    let summary = move || match report.get() {
        None => "Loading…".to_string(),
        Some(Err(())) => "The list of transfers could not be read.".into(),
        Some(Ok(wall)) => {
            let bytes = wall.frames.iter().map(|f| f.bytes).sum();
            format!(
                "{} transfer{}, {}. {}",
                thousands(wall.frames.len() as u64),
                if wall.frames.len() == 1 { "" } else { "s" },
                fmt_bytes(bytes),
                match shown.get() {
                    n if n > 0 && n < wall.frames.len() => format!("The newest {n}."),
                    _ => "Newest first.".into(),
                }
            )
        }
    };
    view! {
        <section class="wall-block" aria-label="Everything you have">
            <div class="sheet-head">
                <h3>"Everything you have"</h3>
                <span>{summary}</span>
                {d::btn("btn sm", "Open Activity", move || {
                    open_workspace(app, Route::Pipeline(PipelineTab::Transfers))
                })}
            </div>
            {board.view("Every transfer, newest first", move || queue.needs.get() > 0, opener(app, inspector))}
            {board.loupe(report, |_| None)}
        </section>
    }
    .into_any()
}

pub(crate) fn thousands(n: u64) -> String {
    crate::views::overview::count(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newest_frames_fill_whole_rows_and_nothing_is_dropped() {
        let all = &[1, 1, 2, 3, usize::MAX];
        let sizes = receding(2_122, 1_400.0, all);
        assert_eq!(sizes.len(), 2_122);
        assert!(sizes.windows(2).all(|w| w[0] <= w[1]));
        let of = |size: u8| sizes.iter().filter(|s| **s == size).count();
        assert_eq!(of(0), per_row(0, 1_400.0));
        assert_eq!(of(2), per_row(2, 1_400.0) * 2);
        assert_eq!(receding(3, 1_400.0, all), [0, 0, 0]);
        assert!(receding(0, 0.0, all).is_empty());
        // Before the page has a width, one frame still fits on each line.
        assert_eq!(receding(9, 0.0, all).len(), 9);
        // Without an open end the list stops after the rows asked for.
        assert_eq!(
            receding(2_122, 366.0, &[1, 1, 6]).len(),
            per_row(0, 366.0) + per_row(1, 366.0) + per_row(2, 366.0) * 6
        );
    }

    #[test]
    fn full_rows_run_edge_to_edge() {
        for width in [320.0, 366.0, 900.0, 1_374.0, 2_400.0] {
            for (size, gap) in GAPS.into_iter().enumerate() {
                let n = per_row(size, width) as f64;
                let line = n * (flush(size, width) + gap);
                assert!(line <= width + OVERHANG, "{width} {size}");
                assert!(
                    line + flush(size, width) > width + OVERHANG,
                    "{width} {size}"
                );
                assert!((line - gap - width).abs() < 1.0, "{width} {size}");
            }
        }
    }
}
