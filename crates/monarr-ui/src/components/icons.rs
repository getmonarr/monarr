use leptos::prelude::*;

#[derive(Clone, Copy)]
pub enum IconKind {
    Brand,
    Overview,
    Library,
    Layers,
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
    Verified,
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

fn icon_path_d(kind: IconKind) -> &'static str {
    match kind {
        IconKind::Brand => "M7 3h10a4 4 0 0 1 4 4v10a4 4 0 0 1-4 4H7a4 4 0 0 1-4-4V7a4 4 0 0 1 4-4M7 16V8l5 5 5-5v8",
        IconKind::Overview => "M4 3h5a1 1 0 0 1 1 1v7a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1V4a1 1 0 0 1 1-1M15 3h5a1 1 0 0 1 1 1v3a1 1 0 0 1-1 1h-5a1 1 0 0 1-1-1V4a1 1 0 0 1 1-1M15 12h5a1 1 0 0 1 1 1v7a1 1 0 0 1-1 1h-5a1 1 0 0 1-1-1v-7a1 1 0 0 1 1-1M4 16h5a1 1 0 0 1 1 1v3a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1v-3a1 1 0 0 1 1-1",
        IconKind::Library => "M4 19.5v-15A2.5 2.5 0 0 1 6.5 2H20v20H6.5a2.5 2.5 0 0 1 0-5H20",
        IconKind::Layers => "M12 2L2 7l10 5 10-5-10-5zM2 17l10 5 10-5M2 12l10 5 10-5",
        IconKind::Schedule => "M5 4h14a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2M16 2v4M8 2v4M3 10h18",
        IconKind::Requests => "M12 3l1.9 5.8H20l-4.9 3.6 1.9 5.8L12 14.6 7 18.2l1.9-5.8L4 8.8h6.1z",
        IconKind::Pipeline => "M22 12h-4l-3 9L9 3l-3 9H2",
        IconKind::Globe => "M3 12a9 9 0 1 0 18 0a9 9 0 1 0-18 0M3.6 9h16.8M3.6 15h16.8M12 3a14 14 0 0 1 0 18M12 3a14 14 0 0 0 0 18",
        IconKind::Ops => "M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z",
        IconKind::Settings => "M9 12a3 3 0 1 0 6 0a3 3 0 1 0-6 0M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z",
        IconKind::Search => "M4 11a7 7 0 1 0 14 0a7 7 0 1 0-14 0M21 21l-4.35-4.35",
        IconKind::Refresh => "M23 4v6h-6M1 20v-6h6M3.51 9a9 9 0 0 1 14.85-3.36L23 10M1 14l4.64 4.36A9 9 0 0 0 20.49 15",
        IconKind::Theme => "M8 12a4 4 0 1 0 8 0a4 4 0 1 0-8 0M12 2v2M12 20v2M4.93 4.93l1.41 1.41M17.66 17.66l1.41 1.41M2 12h2M20 12h2M6.34 17.66l-1.41 1.41M19.07 4.93l-1.41 1.41",
        IconKind::Eye => "M1 12s4-8 11-8 11 8 11 8-4 8-11 8-11-8-11-8zM9 12a3 3 0 1 0 6 0a3 3 0 1 0-6 0",
        IconKind::EyeOff => "M17.94 17.94A10.07 10.07 0 0 1 12 20c-7 0-11-8-11-8a18.45 18.45 0 0 1 5.06-5.94M9.9 4.24A9.12 9.12 0 0 1 12 4c7 0 11 8 11 8a18.5 18.5 0 0 1-2.16 3.19m-6.72-1.07a3 3 0 1 1-4.24-4.24M1 1l22 22",
        IconKind::Verified => "M12 2 21 5v6c0 5-4 9-9 11-5-2-9-6-9-11V5zM7.8 11.9l2.9 2.9 5.7-6",
        IconKind::Shield => "M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10zM9 12l2 2 4-4",
        IconKind::Plus => "M12 5v14M5 12h14",
        IconKind::Trash => "M3 6h18M8 6V4h8v2M19 6l-1 14H6L5 6",
        IconKind::Check => "M20 6L9 17l-5-5",
        IconKind::Warn => "M10.29 3.86L1.82 18a2 2 0 0 0 1.71 3h16.94a2 2 0 0 0 1.71-3L13.71 3.86a2 2 0 0 0-3.42 0zM12 9v4M12 17h.01",
        IconKind::Info => "M3 12a9 9 0 1 0 18 0a9 9 0 1 0-18 0M12 16v-4M12 8h.01",
        IconKind::Alert => "M3 12a9 9 0 1 0 18 0a9 9 0 1 0-18 0M15 9l-6 6M9 9l6 6",
        IconKind::Menu => "M3 12h18M3 6h18M3 18h18",
        IconKind::ChevronLeft => "M15 18l-6-6 6-6",
        IconKind::ChevronRight => "M9 18l6-6-6-6",
        IconKind::Close => "M18 6L6 18M6 6l12 12",
        IconKind::Play => "M5 3L19 12 5 21z",
        IconKind::Pause => "M6 4h4v16H6zM14 4h4v16h-4z",
        IconKind::Clock => "M3 12a9 9 0 1 0 18 0a9 9 0 1 0-18 0M12 7v5l3 2",
        IconKind::Tv => "M4 7h16a2 2 0 0 1 2 2v11a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V9a2 2 0 0 1 2-2M17 2l-5 5-5-5",
        IconKind::Movie => "M4 3h16a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2M7 3v18M17 3v18M2 12h20",
        IconKind::Youtube => "M6 5h12a4 4 0 0 1 4 4v6a4 4 0 0 1-4 4H6a4 4 0 0 1-4-4V9a4 4 0 0 1 4-4M10 9l6 3-6 3z",
        IconKind::Lock => "M5 11h14a2 2 0 0 1 2 2v7a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-7a2 2 0 0 1 2-2M7 11V7a5 5 0 0 1 10 0v4",
        IconKind::Help => "M3 12a9 9 0 1 0 18 0a9 9 0 1 0-18 0M9.09 9a3 3 0 0 1 5.83 1c0 2-3 3-3 3M12 17h.01",
        IconKind::Sliders => "M4 21v-7M4 10V3M12 21v-9M12 8V3M20 21v-5M20 12V3M1 14h6M9 8h6M17 16h6",
    }
}

#[inline(never)]
pub fn icon(kind: IconKind, size: u32) -> AnyView {
    let s = size.to_string();
    view! {
        <svg
            class="ic"
            width=s.clone()
            height=s
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            stroke-width="2"
            stroke-linecap="round"
            stroke-linejoin="round"
            aria-hidden="true"
        >
            <path d=icon_path_d(kind) />
        </svg>
    }
    .into_any()
}
