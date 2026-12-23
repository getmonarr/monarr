// Stable storage IDs are independent of the display labels and default order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Widget {
    Resume,
    Library,
    Transfers,
    Playing,
    Calendar,
    Find,
    Services,
    Events,
}

use Widget::*;

pub(super) const WIDGETS: &[Widget] = &[
    Resume, Library, Transfers, Playing, Calendar, Find, Services, Events,
];

impl Widget {
    pub(super) fn id(self) -> &'static str {
        match self {
            Resume => "resume",
            Library => "library",
            Transfers => "transfers",
            Playing => "playing",
            Calendar => "calendar",
            Find => "find",
            Services => "services",
            Events => "events",
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Resume => "Continue watching",
            Library => "Library",
            Transfers => "Active transfers",
            Playing => "Now playing",
            Calendar => "This week",
            Find => "Find & Add",
            Services => "Service status",
            Events => "Live events",
        }
    }

    fn default_width(self) -> &'static str {
        match self {
            Library | Transfers => "third",
            Services | Find => "half",
            _ => "full",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Layout(Vec<(Widget, &'static str)>);

impl Default for Layout {
    fn default() -> Self {
        Self(
            [Calendar, Resume, Playing]
                .map(|w| (w, w.default_width()))
                .to_vec(),
        )
    }
}

impl Layout {
    // Skip retired and duplicate entries. Distinguish an explicitly empty Home
    // from corrupt storage, which should fall back to the starting layout.
    pub(super) fn decode(raw: &str) -> Self {
        let mut layout = Self(Vec::new());
        for token in raw.split(',') {
            let (id, width) = token.split_once('/').unwrap_or((token, ""));
            if let Some(&w) = WIDGETS.iter().find(|w| w.id() == id) {
                if !layout.contains(w) {
                    layout.pin(w);
                    layout.resize(w, width);
                }
            }
        }
        if layout.0.is_empty() && raw != "none" {
            return Self::default();
        }
        layout
    }

    pub(super) fn encode(&self) -> String {
        if self.0.is_empty() {
            return "none".into();
        }
        self.0
            .iter()
            .map(|(w, size)| format!("{}/{size}", w.id()))
            .collect::<Vec<_>>()
            .join(",")
    }

    pub(super) fn widgets(&self) -> Vec<Widget> {
        self.0.iter().map(|(w, _)| *w).collect()
    }

    /// The week has a fixed place beside what needs you. The rest are tiles.
    pub(super) fn tiles(&self) -> Vec<Widget> {
        let mut tiles = self.widgets();
        tiles.retain(|w| *w != Calendar);
        tiles
    }

    pub(super) fn contains(&self, widget: Widget) -> bool {
        self.0.iter().any(|(w, _)| *w == widget)
    }

    pub(super) fn width(&self, widget: Widget) -> &'static str {
        self.0
            .iter()
            .find(|(w, _)| *w == widget)
            .map_or(widget.default_width(), |(_, width)| *width)
    }

    pub(super) fn pin(&mut self, widget: Widget) {
        if !self.contains(widget) {
            let tile = (widget, widget.default_width());
            match widget {
                Calendar => self.0.insert(0, tile),
                _ => self.0.push(tile),
            }
        }
    }

    pub(super) fn unpin(&mut self, widget: Widget) {
        self.0.retain(|(w, _)| *w != widget);
    }

    pub(super) fn resize(&mut self, widget: Widget, value: &str) {
        if let Some((_, width)) = self.0.iter_mut().find(|(w, _)| *w == widget) {
            *width = match value {
                "third" => "third",
                "half" => "half",
                "full" => "full",
                _ => widget.default_width(),
            };
        }
    }

    pub(super) fn neighbor(&self, widget: Widget, delta: isize) -> Option<Widget> {
        let tiles = self.tiles();
        let i = tiles.iter().position(|w| *w == widget)?;
        tiles.get(i.checked_add_signed(delta)?).copied()
    }

    pub(super) fn move_to(&mut self, widget: Widget, target: Widget) {
        if widget == Calendar || target == Calendar {
            return;
        }
        let index = |widget| self.0.iter().position(|(w, _)| *w == widget);
        if let (Some(from), Some(to)) = (index(widget), index(target)) {
            let tile = self.0.remove(from);
            self.0.insert(to, tile);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_widgets_keep_order_and_width_across_visits() {
        let mut layout =
            Layout::decode("resume/full,library/third,transfers/third,playing/third,calendar/full");
        layout.unpin(Playing);
        layout.pin(Events);
        layout.pin(Events);
        layout.resize(Events, "half");
        layout.move_to(Events, Resume);
        assert_eq!(layout.neighbor(Events, -1), None);
        assert_eq!(layout.neighbor(Events, 1), Some(Resume));
        layout.move_to(Resume, Transfers);
        assert_eq!(layout.tiles(), [Events, Library, Transfers, Resume]);
        // The week keeps its place and is not a stop for the others.
        assert_eq!(layout.widgets()[0], Calendar);
        layout.move_to(Events, Calendar);
        assert_eq!(layout.neighbor(Calendar, 1), None);
        assert_eq!(layout.neighbor(Events, -1), None);
        assert_eq!(layout.neighbor(Resume, 1), None);
        assert_eq!(layout.width(Events), "half");
        assert_eq!(Layout::decode(&layout.encode()), layout);
    }

    #[test]
    fn invalid_storage_cannot_hide_everything_or_duplicate_a_widget() {
        assert_eq!(Layout::decode("old/half,broken"), Layout::default());
        let layout = Layout::decode("calendar/half,calendar/full,library/huge,old/half");
        assert_eq!(layout.widgets(), [Calendar, Library]);
        assert_eq!(layout.width(Calendar), "half");
        assert_eq!(layout.width(Library), "third");
        let mut empty = layout;
        empty.unpin(Calendar);
        empty.unpin(Library);
        assert_eq!(Layout::decode(&empty.encode()).widgets(), []);
    }
}
