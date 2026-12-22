use super::layout::{Layout, Widget, WIDGETS};
use super::*;
use crate::state::RequestsTab;
use std::sync::Arc;

const STORAGE_KEY: &str = "monarr_home_widgets";
const POSTERS_KEY: &str = "monarr_home_posters";

fn read_layout() -> Layout {
    get_stored(STORAGE_KEY)
        .as_deref()
        .map(Layout::decode)
        .unwrap_or_default()
}

fn save_layout(app: AppState, layout: &Layout) -> bool {
    let raw = layout.encode();
    set_stored(STORAGE_KEY, &raw, true);
    if get_stored(STORAGE_KEY) != Some(raw) {
        app.toast(
            "warn",
            "Couldn’t save Home. Check browser storage permissions.",
        );
        return false;
    }
    true
}

// The Display menu is available even on workspaces without a page heading.
pub(crate) fn pin_action(app: AppState) -> AnyView {
    let widget = match app.route.get_untracked() {
        Route::Library(LibraryTab::Schedule) => Widget::Calendar,
        Route::Library(LibraryTab::All | LibraryTab::Tv | LibraryTab::Movies) => Widget::Library,
        Route::Pipeline(PipelineTab::Transfers) => Widget::Transfers,
        Route::Ops(OpsTab::Plex) => Widget::Playing,
        Route::Requests(RequestsTab::Discover) => Widget::Find,
        Route::Settings(SettingsTab::Setup | SettingsTab::Indexers)
        | Route::Ops(OpsTab::Guardian) => Widget::Services,
        Route::Settings(SettingsTab::System) => Widget::Events,
        _ => return empty(),
    };
    let pinned = read_layout().contains(widget);
    let action = if pinned {
        "Unpin from Home"
    } else {
        "Pin to Home"
    };
    el(
        "display-section",
        vec![
            span_t("field-label", widget.label().into()),
            btn("btn sm", action, move || {
                let mut layout = read_layout();
                if pinned {
                    layout.unpin(widget)
                } else {
                    layout.pin(widget)
                }
                if save_layout(app, &layout) {
                    app.display_popover_open.set(false);
                    let verb = if pinned { "removed from" } else { "pinned to" };
                    app.toast("ok", format!("{} {verb} Home", widget.label()));
                }
            }),
        ],
    )
}

#[derive(Clone, Copy)]
pub(super) struct Dashboard {
    saved: RwSignal<Layout>,
    posters: RwSignal<bool>,
    editing: RwSignal<bool>,
}

impl Dashboard {
    pub(super) fn new() -> Self {
        Self {
            saved: RwSignal::new(read_layout()),
            posters: sig_bool(get_stored(POSTERS_KEY).as_deref() == Some("true")),
            editing: sig_bool(false),
        }
    }

    /// Off unless the user chose it: Home then lists transfers in words only.
    pub(super) fn posters(self) -> bool {
        self.posters.get()
    }

    pub(super) fn customize(self) -> AnyView {
        view! {
            <button class="btn ghost" type="button" aria-controls="home-editor" aria-label="Customize Home"
                aria-expanded=move || self.editing.get().to_string()
                on:click=move |_| self.editing.update(|open| *open = !*open)>
                {icon(IconKind::Sliders, 16)} "Customize"
            </button>
        }
        .into_any()
    }

    pub(super) fn editor(self, app: AppState) -> AnyView {
        show_if(move || self.editing.get(), move || self.editor_content(app))
    }

    fn editor_content(self, app: AppState) -> AnyView {
        let draft = RwSignal::new(self.saved.get_untracked());
        let posters = sig_bool(self.posters.get_untracked());
        let dragging = RwSignal::new(None::<Widget>);
        let target = RwSignal::new(None::<Widget>);
        let close = move || self.editing.set(false);
        let save = move || {
            let layout = draft.get_untracked();
            if save_layout(app, &layout) {
                let on = posters.get_untracked();
                set_stored(POSTERS_KEY, if on { "true" } else { "false" }, true);
                self.posters.set(on);
                self.saved.set(layout);
                close();
            }
        };
        let head = card_head(
            "Home widgets",
            "Choose widths and drag or use the arrows to reorder. Saved in this browser.",
            vec![
                btn("btn sm ghost", "Reset layout", move || {
                    draft.set(Layout::default());
                    posters.set(false);
                }),
                btn("btn sm", "Cancel", close),
                btn("btn sm primary", "Save layout", save),
            ],
        );
        let previews = widget_list(
            draft,
            Arc::new(move |w| preview(w, draft, dragging, target)),
        );
        let available = dyn_v(move || {
            let layout = draft.get();
            let mut buttons = vec![strong_t("Pin to Home".into())];
            for &w in WIDGETS {
                if !layout.contains(w) {
                    buttons.push(btn_icon(
                        "btn sm",
                        IconKind::Plus,
                        14,
                        w.label(),
                        move || draft.update(|l| l.pin(w)),
                    ));
                }
            }
            if buttons.len() == 1 {
                return empty();
            }
            el("home-available flex wrap", buttons)
        });
        view! {
            <section class="card home-editor" id="home-editor" aria-label="Home widgets">
                {head}
                <div class="home-grid">{previews}</div>
                {available}
                {checkbox_row("check-row", "Show faults and arriving titles as posters", posters)}
            </section>
        }
        .into_any()
    }

    pub(super) fn grid(
        self,
        render: impl Fn(Widget) -> AnyView + Send + Sync + 'static,
    ) -> AnyView {
        let layout = self.saved;
        let widgets = widget_list(
            layout,
            Arc::new(move |w| {
                view! {
                    <div class="home-widget" data-widget=w.id()
                        data-width=move || layout.with(|l| l.width(w))>
                        {render(w)}
                    </div>
                }
                .into_any()
            }),
        );
        view! {
            <div class="home-grid home-widgets">
                {widgets}
                <div class="home-empty card">
                    <span>"No widgets to show right now."</span>
                    {btn("btn sm", "Choose widgets", move || self.editing.set(true))}
                </div>
            </div>
        }
        .into_any()
    }
}

// Key by feature, not position or size, so layout changes preserve local state
// such as calendar navigation, searches and paused event feeds.
#[inline(never)]
fn widget_list(
    layout: RwSignal<Layout>,
    render: Arc<dyn Fn(Widget) -> AnyView + Send + Sync>,
) -> AnyView {
    view! {
        <For each=move || layout.with(Layout::widgets) key=|w| *w children=move |w| render(w) />
    }
    .into_any()
}

fn preview(
    widget: Widget,
    draft: RwSignal<Layout>,
    dragging: RwSignal<Option<Widget>>,
    target: RwSignal<Option<Widget>>,
) -> AnyView {
    let label = widget.label();
    let hint = match widget {
        Widget::Resume => "When there’s something to resume",
        Widget::Transfers => "When a download client is active",
        Widget::Playing => "When Plex is active",
        _ => "",
    };
    let width = move || draft.with(|layout| layout.width(widget));
    let arrow = move |delta, kind, direction: &str| {
        let title = format!("Move {label} {direction}");
        view! {
            <button type="button" class="btn sm icon-btn" aria-label=title.clone() title=title
                disabled=move || draft.with(|l| l.neighbor(widget, delta).is_none())
                on:click=move |_| draft.update(|l| {
                    if let Some(other) = l.neighbor(widget, delta) {
                        l.move_to(widget, other);
                    }
                })>
                {icon(kind, 16)}
            </button>
        }
    };
    let clear_drag = move || {
        dragging.set(None);
        target.set(None);
    };
    view! {
        <div class="home-preview" class:drop-target=move || target.get() == Some(widget)
            data-width=width draggable="true"
            on:dragstart=move |ev: web_sys::DragEvent| {
                dragging.set(Some(widget));
                if let Some(data) = ev.data_transfer() {
                    let _ = data.set_data("text/plain", label);
                }
            }
            on:dragover=move |ev: web_sys::DragEvent| {
                if dragging.get_untracked().is_some_and(|w| w != widget) {
                    ev.prevent_default();
                    target.set(Some(widget));
                }
            }
            on:drop=move |ev: web_sys::DragEvent| {
                if let Some(from) = dragging.get_untracked() {
                    ev.prevent_default();
                    draft.update(|l| l.move_to(from, widget));
                    clear_drag();
                }
            }
            on:dragend=move |_| clear_drag()>
            <div>
                <strong>{icon(IconKind::Menu, 15)}{label}</strong>
                <span class="field-hint">{hint}</span>
            </div>
            <div class="flex g-4">
                <select aria-label=format!("{label} width") prop:value=width
                    on:change=move |ev| draft.update(|l| l.resize(widget, &event_target_value(&ev)))>
                    <option value="third">"Third"</option>
                    <option value="half">"Half"</option>
                    <option value="full">"Full"</option>
                </select>
                {arrow(-1, IconKind::ChevronLeft, "earlier")}
                {arrow(1, IconKind::ChevronRight, "later")}
                <button type="button" class="btn sm ghost icon-btn" aria-label=format!("Unpin {label}")
                    title="Unpin from Home" on:click=move |_| draft.update(|l| l.unpin(widget))>
                    {icon(IconKind::Close, 16)}
                </button>
            </div>
        </div>
    }.into_any()
}
