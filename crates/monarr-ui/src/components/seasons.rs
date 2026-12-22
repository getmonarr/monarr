use super::dom::{self, IconKind};
use leptos::prelude::*;

pub fn label(number: i64) -> String {
    if number == 0 {
        "Specials".into()
    } else {
        format!("Season {number}")
    }
}

pub struct Disclosure {
    pub expanded: Memo<bool>,
    pub toggle: Box<dyn Fn()>,
    pub episodes: Box<dyn Fn() -> AnyView + Send + Sync>,
}

// Keep actions outside the disclosure. Empty seasons still have useful actions,
// but no toggle. Only mount episode controls while their season is open.
pub fn section(
    label: String,
    counts: String,
    actions: Vec<AnyView>,
    disclosure: Option<Disclosure>,
) -> AnyView {
    let name = view! {
        <span class="season-name"><span>{label}</span><span>{counts}</span></span>
    };
    let (heading, body) = if let Some(Disclosure {
        expanded,
        toggle,
        episodes,
    }) = disclosure
    {
        let button = view! {
            <button type="button" class="season-toggle"
                aria-expanded=move || expanded.get().to_string() on:click=move |_| toggle()>
                {dom::icon(IconKind::ChevronRight, 16)}{name}
            </button>
        };
        (
            button.into_any(),
            dom::show_if_boxed(Box::new(move || expanded.get()), episodes),
        )
    } else {
        (name.into_any(), dom::empty())
    };
    let actions = (!actions.is_empty()).then(|| dom::el("flex wrap", actions));
    view! {
        <div class="season-heading"><h3>{heading}</h3>{actions}</div>
        {body}
    }
    .into_any()
}
