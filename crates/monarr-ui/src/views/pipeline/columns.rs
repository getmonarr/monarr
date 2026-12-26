//! Only allowlisted presentation preferences go into browser storage.
use super::*;
use crate::api::{get_stored, set_stored};

const STORAGE: &str = "monarr_transfer_layout_v1";
const COLUMNS: &[(&str, &str, i32)] = &[
    ("name", "Name", 240),
    ("size", "Size", 84),
    ("progress", "Progress", 72),
    ("state", "Status", 118),
    ("seeds", "Seeds", 50),
    ("peers", "Peers", 50),
    ("down", "Down speed", 74),
    ("up", "Up speed", 74),
    ("eta", "ETA", 76),
    ("ratio", "Ratio", 52),
    ("uploaded", "Uploaded", 92),
    ("seed_time", "Seeding time", 104),
    ("category", "Category", 80),
    ("tracker", "Tracker", 160),
    ("tags", "Tags", 114),
    ("position", "Queue #", 80),
    ("downloaded", "Downloaded", 104),
    ("remaining", "Remaining", 104),
    ("availability", "Availability", 98),
    ("active_time", "Time active", 104),
    ("added", "Added on", 155),
    ("completed", "Completed on", 155),
    ("last_active", "Last activity", 155),
    ("save_path", "Save path", 240),
    ("instance", "Instance", 120),
    ("backend", "Client", 116),
    ("client_state", "Client state", 130),
    ("tracker_status", "Tracker status", 180),
    ("dl_limit", "Down limit", 106),
    ("up_limit", "Up limit", 106),
    ("ratio_limit", "Ratio limit", 98),
    ("hash", "Info hash", 310),
    ("private", "Private", 78),
];
const DEFAULT: &[&str] = &[
    "name", "progress", "state", "down", "up", "ratio", "size", "seeds", "peers", "category",
    "tags",
];
const SEEDING: &[&str] = &[
    "name",
    "state",
    "ratio",
    "uploaded",
    "seed_time",
    "up",
    "peers",
    "seeds",
    "tracker",
    "size",
    "last_active",
    "category",
    "tags",
    "ratio_limit",
];
const DOWNLOADING: &[&str] = &[
    "name",
    "progress",
    "down",
    "eta",
    "remaining",
    "state",
    "seeds",
    "peers",
    "availability",
    "size",
    "downloaded",
    "position",
    "category",
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Column {
    id: &'static str,
    width: i32,
}

fn lookup(key: &str) -> Option<Column> {
    COLUMNS
        .iter()
        .find(|c| c.0 == key)
        .map(|&(id, _, width)| Column { id, width })
}

pub(super) fn label(key: &str) -> &'static str {
    COLUMNS
        .iter()
        .find(|c| c.0 == key)
        .map_or("Activity", |c| c.1)
}

fn preset(ids: &[&str]) -> Vec<Column> {
    ids.iter().filter_map(|id| lookup(id)).collect()
}

fn width(id: &str, px: i32) -> i32 {
    px.clamp(if id == "name" { 150 } else { 60 }, 800)
}

fn restore(data: &Value) -> Vec<Column> {
    let mut columns = Vec::new();
    for entry in arr_field(data, &["columns"]).iter().take(COLUMNS.len()) {
        let Some(mut col) = lookup(s_field(entry, &["id"])) else {
            continue;
        };
        if columns.iter().any(|c: &Column| c.id == col.id) {
            continue;
        }
        if let Some(px) = entry
            .get("width")
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
        {
            col.width = width(col.id, px);
        }
        columns.push(col);
    }
    // Name is the pinned row identifier. Don't accept a broken or empty layout.
    if columns.first().is_some_and(|c| c.id == "name") {
        columns
    } else {
        preset(DEFAULT)
    }
}

fn move_to(columns: &mut Vec<Column>, from: usize, to: usize) {
    if from > 0 && to > 0 && from < columns.len() && to < columns.len() && from != to {
        let col = columns.remove(from);
        columns.insert(to, col);
    }
}

#[derive(Clone, Copy)]
pub(super) struct Layout {
    columns: RwSignal<Vec<Column>>,
    pub(super) visible: Memo<Vec<&'static str>>,
    pub(super) sort: RwSignal<String>,
    pub(super) asc: RwSignal<bool>,
    pub(super) compact: RwSignal<bool>,
    pub(super) sidebar: RwSignal<bool>,
    pub(super) cards: RwSignal<bool>,
    mobile_filters: RwSignal<bool>,
    resize: RwSignal<Option<(i32, i32)>>,
    drag: RwSignal<Option<&'static str>>,
}

impl Layout {
    pub(super) fn new(cards: RwSignal<bool>, compact: bool) -> Self {
        let data = get_stored(STORAGE)
            .and_then(|raw| crate::json_lite::from_str(&raw).ok())
            .unwrap_or_default();
        let columns = RwSignal::new(restore(&data));
        let visible = Memo::new(move |_| columns.with(|cols| cols.iter().map(|c| c.id).collect()));
        let sort = lookup(s_field(&data, &["sort"])).map_or("activity", |c| c.id);
        let layout = Self {
            columns,
            visible,
            cards,
            sort: RwSignal::new(sort.to_owned()),
            asc: RwSignal::new(
                data.get("ascending")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
            ),
            sidebar: RwSignal::new(data.get("sidebar").and_then(Value::as_bool).unwrap_or(true)),
            compact: RwSignal::new(
                data.get("compact")
                    .and_then(Value::as_bool)
                    .unwrap_or(compact),
            ),
            mobile_filters: crate::components::dom::sig_bool(false),
            resize: RwSignal::new(None),
            drag: RwSignal::new(None),
        };
        k::effect(Box::new(move || {
            if layout.resize.get().is_some() {
                return;
            }
            let cols = columns.with(|cols| {
                cols.iter()
                    .map(|c| json!({"id":c.id,"width":c.width}))
                    .collect::<Vec<_>>()
            });
            let prefs = json!({"columns":cols, "sort":layout.sort.get(), "ascending":layout.asc.get(),
                "compact":layout.compact.get(), "sidebar":layout.sidebar.get()});
            if let Ok(raw) = crate::json_lite::to_string(&prefs) {
                set_stored(STORAGE, &raw, true);
            }
        }));
        layout
    }

    pub(super) fn filters(self) -> RwSignal<bool> {
        if self.cards.get() {
            self.mobile_filters
        } else {
            self.sidebar
        }
    }

    fn index(self, id: &str) -> Option<usize> {
        self.visible
            .with(|ids| ids.iter().position(|&key| key == id))
    }

    fn step(self, id: &'static str, delta: isize) {
        self.columns.update(|cols| {
            if let Some(i) = cols.iter().position(|c| c.id == id) {
                move_to(cols, i, i.saturating_add_signed(delta));
            }
        });
    }

    fn edit_row(self, id: &'static str) -> AnyView {
        let check = d::checkbox_aria(
            label(id).into(),
            Box::new(move || self.index(id).is_some()),
            Box::new(move |checked| {
                self.columns.update(|cols| {
                    cols.retain(|c| c.id != id);
                    if checked {
                        if let Some(col) = lookup(id) {
                            cols.push(col);
                        }
                    }
                });
            }),
        );
        let left = crate::api::sbuf!("Move ", label(id), " left");
        let right = crate::api::sbuf!("Move ", label(id), " right");
        view! {
            <div class="queue-option">
                <label>{check}{label(id)}</label>
                <button type="button" class="btn ghost xs" aria-label=left
                    disabled=move || self.index(id).is_none_or(|i| i <= 1)
                    on:click=move |_| self.step(id, -1)>{sk::icon(IconKind::ChevronLeft, 16)}</button>
                <button type="button" class="btn ghost xs" aria-label=right
                    disabled=move || self.index(id).is_none_or(|i| i+1 >= self.visible.with(Vec::len))
                    on:click=move |_| self.step(id, 1)>{sk::icon(IconKind::ChevronRight, 16)}</button>
            </div>
        }.into_any()
    }

    pub(super) fn chooser(self, scroll: RwSignal<f64>) -> AnyView {
        let apply = move |ids: &'static [&'static str]| {
            self.columns.set(preset(ids));
            self.sort.set("activity".into());
            self.asc.set(true);
            scroll.set(0.);
        };
        view! {
            <button class="btn" type="button" id="queue-columns-toggle" popovertarget="queue-columns">
                {sk::icon(IconKind::Sliders, 16)} "Columns"
            </button>
            <section id="queue-columns" popover="auto" aria-label="Transfer columns">
                <div class="queue-option">
                    <strong>"Columns"</strong>
                    <button type="button" class="btn sm" popovertarget="queue-columns"
                        popovertargetaction="hide">"Done"</button>
                </div>
                <div class="flex g-6 wrap">
                    <button type="button" class="btn sm" on:click=move |_| apply(DOWNLOADING)>"Downloads"</button>
                    <button type="button" class="btn sm" on:click=move |_| apply(SEEDING)>"Seeding"</button>
                    <button type="button" class="btn sm" on:click=move |_| apply(DEFAULT)>"Reset columns"</button>
                </div>
                <label class="check-row">
                    <input type="checkbox" prop:checked=move || self.compact.get()
                        on:change=move |ev| self.compact.set(event_target_checked(&ev))/>
                    "Compact rows"
                </label>
                <p class="field-hint">"Drag a header to move it or its edge to resize. Name stays first."</p>
                <div class="queue-options">
                    <For each=move || {
                        let mut ids = self.visible.get();
                        for &(id, _, _) in COLUMNS {
                            if !ids.contains(&id) { ids.push(id); }
                        }
                        ids.into_iter().skip(1)
                    } key=|id| *id children=move |id| self.edit_row(id)/>
                </div>
            </section>
        }.into_any()
    }

    pub(super) fn sort_controls(self, scroll: RwSignal<f64>) -> AnyView {
        let select = d::select_ex(
            "",
            "input-sm",
            "Sort transfers",
            Box::new(move || self.sort.get()),
            Box::new(move |value| {
                self.sort.set(value);
                self.asc.set(true);
                scroll.set(0.);
            }),
            Box::new(|| {
                std::iter::once(("activity".into(), "Activity".into()))
                    .chain(
                        COLUMNS
                            .iter()
                            .map(|&(id, text, _)| (id.to_owned(), text.to_owned())),
                    )
                    .collect()
            }),
        );
        view! {
            <div class="queue-sort">
                {select}
                <button type="button" class="btn" title="Reverse sort"
                    aria-label=move || if self.asc.get() { "Sort descending" } else { "Sort ascending" }
                    on:click=move |_| { self.asc.update(|v| *v = !*v); scroll.set(0.); }>
                    {move || if self.asc.get() { "↑" } else { "↓" }}
                </button>
            </div>
        }.into_any()
    }

    pub(super) fn name_width(self) -> String {
        crate::api::sbuf!("calc(", self.px("name"), " * var(--queue-unit))")
    }

    pub(super) fn table_width(self) -> String {
        let total = self
            .columns
            .with(|cols| cols.iter().map(|c| c.width).sum::<i32>());
        crate::api::sbuf!("calc(36px + ", total, " * var(--queue-unit))")
    }

    fn px(self, id: &str) -> i32 {
        self.columns
            .with(|cols| cols.iter().find(|c| c.id == id).map_or(0, |c| c.width))
    }

    fn resize_to(self, id: &str, px: i32) {
        self.columns.update(|cols| {
            if let Some(c) = cols.iter_mut().find(|c| c.id == id) {
                c.width = width(id, px);
            }
        });
    }

    pub(super) fn header(self, id: &'static str, scroll: RwSignal<f64>) -> AnyView {
        let hint = match id {
            "seeds" => "Seeds connected (total in swarm)",
            "peers" => "Peers connected (total in swarm)",
            _ => label(id),
        };
        view! {
            <th scope="col" data-col=id style:width=move || crate::api::sbuf!("calc(", self.px(id), " * var(--queue-unit))")
                aria-sort=move || if self.sort.get() != id { "none" }
                    else if self.asc.get() { "ascending" } else { "descending" }
                on:dragover=move |ev| {
                    if id != "name" && self.drag.get_untracked().is_some() { ev.prevent_default(); }
                }
                on:drop=move |ev| {
                    let Some(from) = self.drag.get_untracked() else { return };
                    ev.prevent_default();
                    self.drag.set(None);
                    self.columns.update(|cols| {
                        let pos = |key| cols.iter().position(|c| c.id == key);
                        if let (Some(i), Some(j)) = (pos(from), pos(id)) { move_to(cols, i, j); }
                    });
                }>
                <button type="button" class="queue-header" title=hint
                    draggable=if id == "name" { "false" } else { "true" }
                    on:dragstart=move |ev: web_sys::DragEvent| {
                        if id == "name" { ev.prevent_default(); return; }
                        self.drag.set(Some(id));
                        if let Some(data) = ev.data_transfer() { let _ = data.set_data("text/plain", id); }
                    }
                    on:dragend=move |_| self.drag.set(None)
                    on:click=move |_| toggle_sort(self.sort, self.asc, scroll, id)>
                    {label(id)}
                </button>
                <span class="queue-resize" role="separator" aria-orientation="vertical" tabindex="0"
                    aria-label=crate::api::sbuf!("Resize ", label(id))
                    aria-valuenow=move || self.px(id)
                    aria-valuemin=width(id, 0) aria-valuemax="800"
                    on:pointerdown=move |ev| {
                        if ev.button() != 0 { return; }
                        let Some(handle) = ev.current_target().and_then(|t| t.dyn_into::<web_sys::Element>().ok()) else { return };
                        if handle.set_pointer_capture(ev.pointer_id()).is_ok() {
                            ev.prevent_default();
                            self.resize.set(Some((ev.client_x(), self.px(id))));
                        }
                    }
                    on:pointermove=move |ev| {
                        if let Some((start, px)) = self.resize.get_untracked().filter(|_| ev.buttons() == 1) {
                            self.resize_to(id, px + ev.client_x() - start);
                        }
                    }
                    on:pointerup=move |_| self.resize.set(None)
                    on:pointercancel=move |_| self.resize.set(None)
                    on:dblclick=move |_| { if let Some(c) = lookup(id) { self.resize_to(id, c.width); } }
                    on:keydown=move |ev| {
                        let delta = match ev.key().as_str() { "ArrowLeft" => -10, "ArrowRight" => 10, _ => return };
                        ev.prevent_default();
                        self.resize_to(id, self.px(id) + delta);
                    }
                ></span>
            </th>
        }.into_any()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_cannot_inject_duplicate_or_unbounded_columns() {
        let data = json!({"columns":[{"id":"name","width":-1},{"id":"other"},
            {"id":"up","width":50000},{"id":"up"}]});
        let mut cols = restore(&data);
        assert_eq!(
            cols,
            [
                Column {
                    id: "name",
                    width: 150
                },
                Column {
                    id: "up",
                    width: 800
                }
            ]
        );
        move_to(&mut cols, 1, 0);
        assert_eq!(cols[0].id, "name");
        assert_eq!(restore(&json!({"columns":[{"id":"eta"}]})), preset(DEFAULT));
        for ids in [DEFAULT, DOWNLOADING, SEEDING] {
            let cols = preset(ids);
            assert_eq!(cols.len(), ids.len());
            assert_eq!(cols[0].id, "name");
        }
        let default_total_px: i32 = 36 + preset(DEFAULT).iter().map(|c| c.width).sum::<i32>();
        assert!(
            default_total_px <= 1046,
            "DEFAULT transfer table width {default_total_px}px must fit cleanly on 1440x900 desktop"
        );
    }
}
