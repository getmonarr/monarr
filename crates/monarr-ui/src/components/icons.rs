use leptos::prelude::*;

#[derive(Clone, Copy)]
pub enum IconKind {
    Brand,
    Overview,
    Library,
    Schedule,
    Requests,
    Pipeline,
    Globe,
    Ops,
    Settings,
    Search,
    Refresh,
    Theme,
    Eye,
    EyeOff,
    Shield,
    Plus,
    Trash,
    Check,
    Warn,
    Info,
    Alert,
    Menu,
    ChevronLeft,
    ChevronRight,
    Close,
    Play,
    Pause,
    Clock,
    Tv,
    Movie,
    Youtube,
    Lock,
    Help,
    Sliders,
}

#[component]
pub fn Icon(kind: IconKind, #[prop(default = 16)] size: u32) -> impl IntoView {
    let s = size.to_string();
    let path_view = match kind {
        IconKind::Brand => view! {
            <rect x="3" y="3" width="18" height="18" rx="4" />
            <path d="M7 16V8l5 5 5-5v8" />
        }.into_any(),
        IconKind::Overview => view! {
            <rect x="3" y="3" width="7" height="9" rx="1" />
            <rect x="14" y="3" width="7" height="5" rx="1" />
            <rect x="14" y="12" width="7" height="9" rx="1" />
            <rect x="3" y="16" width="7" height="5" rx="1" />
        }.into_any(),
        IconKind::Library => view! {
            <path d="M4 19.5v-15A2.5 2.5 0 0 1 6.5 2H20v20H6.5a2.5 2.5 0 0 1 0-5H20" />
        }.into_any(),
        IconKind::Schedule => view! {
            <rect x="3" y="4" width="18" height="18" rx="2" />
            <path d="M16 2v4M8 2v4M3 10h18" />
        }.into_any(),
        IconKind::Requests => view! {
            <path d="M12 3l1.9 5.8H20l-4.9 3.6 1.9 5.8L12 14.6 7 18.2l1.9-5.8L4 8.8h6.1z" />
        }.into_any(),
        IconKind::Pipeline => view! {
            <path d="M22 12h-4l-3 9L9 3l-3 9H2" />
        }.into_any(),
        IconKind::Globe => view! {
            <circle cx="12" cy="12" r="9" />
            <path d="M3.6 9h16.8M3.6 15h16.8M12 3a14 14 0 0 1 0 18M12 3a14 14 0 0 0 0 18" />
        }.into_any(),
        IconKind::Ops => view! {
            <path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z" />
        }.into_any(),
        IconKind::Settings => view! {
            <circle cx="12" cy="12" r="3" />
            <path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z" />
        }.into_any(),
        IconKind::Search => view! {
            <circle cx="11" cy="11" r="7" />
            <path d="M21 21l-4.35-4.35" />
        }.into_any(),
        IconKind::Refresh => view! {
            <path d="M23 4v6h-6M1 20v-6h6" />
            <path d="M3.51 9a9 9 0 0 1 14.85-3.36L23 10M1 14l4.64 4.36A9 9 0 0 0 20.49 15" />
        }.into_any(),
        IconKind::Theme => view! {
            <circle cx="12" cy="12" r="4" />
            <path d="M12 2v2M12 20v2M4.93 4.93l1.41 1.41M17.66 17.66l1.41 1.41M2 12h2M20 12h2M6.34 17.66l-1.41 1.41M19.07 4.93l-1.41 1.41" />
        }.into_any(),
        IconKind::Eye => view! {
            <path d="M1 12s4-8 11-8 11 8 11 8-4 8-11 8-11-8-11-8z" />
            <circle cx="12" cy="12" r="3" />
        }.into_any(),
        IconKind::EyeOff => view! {
            <path d="M17.94 17.94A10.07 10.07 0 0 1 12 20c-7 0-11-8-11-8a18.45 18.45 0 0 1 5.06-5.94M9.9 4.24A9.12 9.12 0 0 1 12 4c7 0 11 8 11 8a18.5 18.5 0 0 1-2.16 3.19m-6.72-1.07a3 3 0 1 1-4.24-4.24M1 1l22 22" />
        }.into_any(),
        IconKind::Shield => view! {
            <path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z" />
            <path d="M9 12l2 2 4-4" />
        }.into_any(),
        IconKind::Plus => view! {
            <path d="M12 5v14M5 12h14" />
        }.into_any(),
        IconKind::Trash => view! {
            <path d="M3 6h18M8 6V4h8v2M19 6l-1 14H6L5 6" />
        }.into_any(),
        IconKind::Check => view! {
            <path d="M20 6L9 17l-5-5" />
        }.into_any(),
        IconKind::Warn => view! {
            <path d="M10.29 3.86L1.82 18a2 2 0 0 0 1.71 3h16.94a2 2 0 0 0 1.71-3L13.71 3.86a2 2 0 0 0-3.42 0z" />
            <path d="M12 9v4M12 17h.01" />
        }.into_any(),
        IconKind::Info => view! {
            <circle cx="12" cy="12" r="9" />
            <path d="M12 16v-4M12 8h.01" />
        }.into_any(),
        IconKind::Alert => view! {
            <circle cx="12" cy="12" r="9" />
            <path d="M15 9l-6 6M9 9l6 6" />
        }.into_any(),
        IconKind::Menu => view! {
            <path d="M3 12h18M3 6h18M3 18h18" />
        }.into_any(),
        IconKind::ChevronLeft => view! {
            <path d="M15 18l-6-6 6-6" />
        }.into_any(),
        IconKind::ChevronRight => view! {
            <path d="M9 18l6-6-6-6" />
        }.into_any(),
        IconKind::Close => view! {
            <path d="M18 6L6 18M6 6l12 12" />
        }.into_any(),
        IconKind::Play => view! {
            <polygon points="5 3 19 12 5 21 5 3" />
        }.into_any(),
        IconKind::Pause => view! {
            <rect x="6" y="4" width="4" height="16" />
            <rect x="14" y="4" width="4" height="16" />
        }.into_any(),
        IconKind::Clock => view! {
            <circle cx="12" cy="12" r="9" />
            <path d="M12 7v5l3 2" />
        }.into_any(),
        IconKind::Tv => view! {
            <rect x="2" y="7" width="20" height="15" rx="2" />
            <path d="M17 2l-5 5-5-5" />
        }.into_any(),
        IconKind::Movie => view! {
            <rect x="2" y="3" width="20" height="18" rx="2" />
            <path d="M7 3v18M17 3v18M2 12h20" />
        }.into_any(),
        IconKind::Youtube => view! {
            <rect x="2" y="5" width="20" height="14" rx="4" />
            <polygon points="10 9 16 12 10 15 10 9" />
        }.into_any(),
        IconKind::Lock => view! {
            <rect x="3" y="11" width="18" height="11" rx="2" />
            <path d="M7 11V7a5 5 0 0 1 10 0v4" />
        }.into_any(),
        IconKind::Help => view! {
            <circle cx="12" cy="12" r="9" />
            <path d="M9.09 9a3 3 0 0 1 5.83 1c0 2-3 3-3 3M12 17h.01" />
        }.into_any(),
        IconKind::Sliders => view! {
            <path d="M4 21v-7M4 10V3M12 21v-9M12 8V3M20 21v-5M20 12V3M1 14h6M9 8h6M17 16h6" />
        }.into_any(),
    };

    view! {
        <svg
            width=s.clone()
            height=s
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            stroke-width="2"
            stroke-linecap="round"
            stroke-linejoin="round"
            aria-hidden="true"
            style="flex-shrink:0;"
        >
            {path_view}
        </svg>
    }
}
