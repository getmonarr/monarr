//! The admin shell and Find use the same set of available, on-demand tools.
//! Workflows remain unloaded until a user chooses one.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Tool {
    pub id: &'static str,
    pub label: &'static str,
    pub detail: &'static str,
}

pub(crate) const TOOLS: [Tool; 6] = [
    Tool {
        id: "requests",
        label: "Watchlist and requests",
        detail: "Save titles for later, manage rules, block requests and review issues",
    },
    Tool {
        id: "usenet",
        label: "Usenet limits and schedules",
        detail: "Quotas, speed schedules, RSS and sorting previews",
    },
    Tool {
        id: "media",
        label: "Library file tools",
        detail: "Edit file details, parse a release name or save filters",
    },
    Tool {
        id: "music",
        label: "Albums and tags",
        detail: "Monitor music, preview tag changes and review activity",
    },
    Tool {
        id: "offline-import",
        label: "Book and comic backups",
        detail: "Preview offline imports from Readarr, Mylar3 and other backups",
    },
    Tool {
        id: "indexers",
        label: "Check search sources",
        detail: "Test connections to indexers",
    },
];

impl Tool {
    pub fn enabled(self, app: AppState) -> bool {
        match self.id {
            "media" => [
                "media-tv",
                "media-movies",
                "media-music",
                "media-books",
                "media-illustrated",
            ]
            .iter()
            .any(|key| app.module_active(key)),
            "music" => app.module_active("media-music"),
            "offline-import" => true,
            key => app.module_active(key),
        }
    }

    pub fn open(self, app: AppState) {
        if !app.auth.get_untracked().is_admin || !untrack(|| self.enabled(app)) {
            return;
        }
        let id = format!("monarr-tool-{}", self.id);
        if let Some(button) = crate::api::document()
            .get_element_by_id(&id)
            .and_then(|e| wasm_bindgen::JsCast::dyn_into::<web_sys::HtmlElement>(e).ok())
        {
            button.click();
        }
    }
}

pub(super) fn menu(app: AppState) -> AnyView {
    view! {
        <details id="monarr-workflows-bar">
            <summary>"More tools"</summary>
            <nav aria-label="More tools">
                {TOOLS.into_iter().map(|tool| dom::show_if(move || tool.enabled(app),move || {
                    view! {
                        <button type="button" id=format!("monarr-tool-{}",tool.id)
                           class="btn sm ghost" aria-haspopup="dialog"
                           data-workflow=tool.id>{tool.label}</button>
                    }.into_any()
                })).collect_view()}
            </nav>
        </details>
    }
    .into_any()
}

pub(crate) fn button(tool: &'static str, label: &'static str) -> AnyView {
    view!{
        <button type="button" class="btn sm" data-workflow=tool aria-haspopup="dialog">{label}</button>
    }.into_any()
}
