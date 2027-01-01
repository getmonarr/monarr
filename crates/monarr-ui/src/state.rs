use crate::api::{get_stored, set_root_dataset, set_stored};
use crate::json_lite::Value;
use leptos::prelude::*;

pub const POSTPROCESS_CAPABLE_MODULES: &[&str] = &[
    "media-subtitles",
    "media-feeds",
    "collections",
    "media-server",
    "transcode",
    "integrity",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModuleStatus {
    Running,
    Degraded,
    Starting,
    Stopping,
    Disabled,
    Failed,
    NotCompiled,
}

impl ModuleStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "Running",
            Self::Degraded => "Degraded",
            Self::Starting => "Starting",
            Self::Stopping => "Stopping",
            Self::Disabled => "Disabled",
            Self::Failed => "Failed",
            Self::NotCompiled => "Not Compiled",
        }
    }

    pub fn badge_tone(self) -> &'static str {
        match self {
            Self::Running => "ok",
            Self::Degraded | Self::Starting | Self::Stopping => "warn",
            Self::Disabled => "info",
            Self::Failed => "danger",
            Self::NotCompiled => "",
        }
    }
}

pub fn canonical_mod_id(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("crossseed")
        || trimmed.eq_ignore_ascii_case("cross-seed")
        || trimmed.eq_ignore_ascii_case("cross_seed")
    {
        "cross-seed"
    } else if trimmed.eq_ignore_ascii_case("mediaserver")
        || trimmed.eq_ignore_ascii_case("media-server")
        || trimmed.eq_ignore_ascii_case("media_server")
    {
        "media-server"
    } else if trimmed.eq_ignore_ascii_case("live_tv")
        || trimmed.eq_ignore_ascii_case("livetv")
        || trimmed.eq_ignore_ascii_case("live-tv")
    {
        "live-tv"
    } else if trimmed.eq_ignore_ascii_case("bt_external")
        || trimmed.eq_ignore_ascii_case("bt-external")
    {
        "bt-external"
    } else if trimmed.eq_ignore_ascii_case("media_tv") {
        "media-tv"
    } else if trimmed.eq_ignore_ascii_case("media_movies") {
        "media-movies"
    } else if trimmed.eq_ignore_ascii_case("media_subtitles") {
        "media-subtitles"
    } else if trimmed.eq_ignore_ascii_case("media_feeds") {
        "media-feeds"
    } else if trimmed.eq_ignore_ascii_case("policy_sync") {
        "policy-sync"
    } else if trimmed.eq_ignore_ascii_case("music_catalog")
        || trimmed.eq_ignore_ascii_case("music-catalog")
        || trimmed.eq_ignore_ascii_case("media_music")
        || trimmed.eq_ignore_ascii_case("lidarr")
    {
        "media-music"
    } else if trimmed.eq_ignore_ascii_case("book_catalog")
        || trimmed.eq_ignore_ascii_case("book-catalog")
        || trimmed.eq_ignore_ascii_case("media_books")
    {
        "media-books"
    } else if trimmed.eq_ignore_ascii_case("illustrated_catalog")
        || trimmed.eq_ignore_ascii_case("illustrated-catalog")
        || trimmed.eq_ignore_ascii_case("media_illustrated")
    {
        "media-illustrated"
    } else if trimmed.eq_ignore_ascii_case("mycelium") {
        "swarm"
    } else {
        trimmed
    }
}

pub fn parse_module_status(m: &Value) -> ModuleStatus {
    if m.get("compiled").and_then(Value::as_bool) == Some(false) {
        return ModuleStatus::NotCompiled;
    }
    let state = crate::api::s_field(m, &["state"]);
    match state.to_ascii_lowercase().as_str() {
        "not_compiled" => ModuleStatus::NotCompiled,
        "running" => ModuleStatus::Running,
        "degraded" => ModuleStatus::Degraded,
        "starting" => ModuleStatus::Starting,
        "stopping" => ModuleStatus::Stopping,
        "failed" => ModuleStatus::Failed,
        "disabled" => ModuleStatus::Disabled,
        "" => {
            if crate::api::b_field(m, &["running", "enabled"]) {
                ModuleStatus::Running
            } else {
                ModuleStatus::Disabled
            }
        }
        _ => ModuleStatus::Disabled,
    }
}

/// Returns whether `id` is running or degraded with satisfied dependencies inside `modules`.
pub fn module_active_in(modules: &[Value], id: &str) -> bool {
    let target = canonical_mod_id(id);
    modules
        .iter()
        .find(|m| {
            let mid = crate::api::s_field(m, &["id", "name"]);
            canonical_mod_id(mid).eq_ignore_ascii_case(target)
        })
        .is_some_and(|m| {
            matches!(
                parse_module_status(m),
                ModuleStatus::Running | ModuleStatus::Degraded
            ) && m.get("dependency_satisfied").and_then(Value::as_bool) != Some(false)
        })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    Overview,
    Library(LibraryTab),
    Requests(RequestsTab),
    Pipeline(PipelineTab),
    Globe,
    Ops(OpsTab),
    Settings(SettingsTab),
}

/// One-shot intent from a contextual setup link. This survives lazy loading
/// of the settings workspace without changing the user's saved setup goal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetupTarget {
    Modules { filter: &'static str, origin: Route },
    Connections,
    Folders,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LibraryTab {
    Tv,
    Movies,
    Duplicates,
    Storage,
    Youtube,
    All,
    Collections,
    Schedule,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestsTab {
    Discover,
    Requests,
    Issues,
    Users,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipelineTab {
    Transfers,
    Wanted,
    CrossSeed,
    History,
    Swarm,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveTvSubTab {
    Dashboard,
    Studio,
    Guide,
    Dvr,
    Vod,
    Endpoints,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpsTab {
    Guardian,
    Automation,
    Plex,
    LiveTv(LiveTvSubTab),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsTab {
    Indexers,
    Profiles,
    Vault,
    Setup,
    Notifications,
    Transition,
    System,
}

impl Route {
    pub fn to_path(&self) -> String {
        match self {
            Route::Overview => "/overview".to_string(),
            Route::Library(t) => match t {
                LibraryTab::Tv => "/library/tv",
                LibraryTab::Movies => "/library/movies",
                LibraryTab::Duplicates => "/library/duplicates",
                LibraryTab::Storage => "/library/storage",
                LibraryTab::Youtube => "/library/youtube",
                LibraryTab::All => "/library/all",
                LibraryTab::Collections => "/library/collections",
                LibraryTab::Schedule => "/library/schedule",
            }
            .to_string(),
            Route::Requests(t) => match t {
                RequestsTab::Discover => "/requests",
                RequestsTab::Requests => "/requests/list",
                RequestsTab::Issues => "/requests/issues",
                RequestsTab::Users => "/requests/users",
            }
            .to_string(),
            Route::Pipeline(t) => match t {
                PipelineTab::Transfers => "/pipeline/transfers",
                PipelineTab::Wanted => "/pipeline/wanted",
                PipelineTab::CrossSeed => "/pipeline/crossseed",
                PipelineTab::History => "/pipeline/history",
                PipelineTab::Swarm => "/pipeline/swarm",
            }
            .to_string(),
            Route::Globe => "/globe".to_string(),
            Route::Ops(t) => match t {
                OpsTab::Guardian => "/ops/guardian",
                OpsTab::Automation => "/ops/automation",
                OpsTab::Plex => "/ops/plex",
                OpsTab::LiveTv(LiveTvSubTab::Dashboard) => "/ops/livetv",
                OpsTab::LiveTv(LiveTvSubTab::Studio) => "/ops/livetv/studio",
                OpsTab::LiveTv(LiveTvSubTab::Guide) => "/ops/livetv/guide",
                OpsTab::LiveTv(LiveTvSubTab::Dvr) => "/ops/livetv/dvr",
                OpsTab::LiveTv(LiveTvSubTab::Vod) => "/ops/livetv/vod",
                OpsTab::LiveTv(LiveTvSubTab::Endpoints) => "/ops/livetv/endpoints",
            }
            .to_string(),
            Route::Settings(t) => match t {
                SettingsTab::Indexers => "/settings/indexers",
                SettingsTab::Profiles => "/settings/profiles",
                SettingsTab::Vault => "/settings/vault",
                SettingsTab::Setup => "/settings/setup",
                SettingsTab::Notifications => "/settings/notifications",
                SettingsTab::Transition => "/settings/transition",
                SettingsTab::System => "/settings/system",
            }
            .to_string(),
        }
    }

    pub fn from_location(pathname: &str, hash: &str) -> Self {
        let p = pathname.trim_end_matches('/');
        // Legacy hash URL compatibility
        let h = hash.trim_start_matches('#').trim_start_matches('/');
        if (p.is_empty() || p == "/") && !h.is_empty() {
            return match h {
                "tv" => Route::Library(LibraryTab::Tv),
                "movies" => Route::Library(LibraryTab::Movies),
                "duplicates" => Route::Library(LibraryTab::Duplicates),
                "youtube" => Route::Library(LibraryTab::Youtube),
                "catalog" => Route::Library(LibraryTab::All),
                "collections" => Route::Library(LibraryTab::Collections),
                "calendar" => Route::Library(LibraryTab::Schedule),
                "requests" => Route::Requests(RequestsTab::Discover),
                "transfers" => Route::Pipeline(PipelineTab::Transfers),
                "wanted" | "wanted/missing" | "wanted/cutoff" | "wanted/unreleased"
                | "wanted/subtitles" | "wanted/queue" => Route::Pipeline(PipelineTab::Wanted),
                "wanted/history" | "wanted/blocklist" => Route::Pipeline(PipelineTab::History),
                "crossseed" => Route::Pipeline(PipelineTab::CrossSeed),
                "swarm" | "mycelium" => Route::Pipeline(PipelineTab::Swarm),
                "globe" => Route::Globe,
                "guardian" => Route::Ops(OpsTab::Guardian),
                "automation" => Route::Ops(OpsTab::Automation),
                "plex" => Route::Ops(OpsTab::Plex),
                "livetv" => Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Dashboard)),
                "indexers" => Route::Settings(SettingsTab::Indexers),
                "rules" => Route::Settings(SettingsTab::Profiles),
                "vault" => Route::Settings(SettingsTab::Vault),
                "modules" => Route::Settings(SettingsTab::Setup),
                "transition" => Route::Settings(SettingsTab::Transition),
                "config" => Route::Settings(SettingsTab::System),
                _ => Route::Overview,
            };
        }

        if p.is_empty() || p == "/" || p == "/overview" {
            Route::Overview
        } else if p == "/library" || p == "/library/tv" {
            Route::Library(LibraryTab::Tv)
        } else if p == "/library/movies" {
            Route::Library(LibraryTab::Movies)
        } else if p == "/library/duplicates" {
            Route::Library(LibraryTab::Duplicates)
        } else if p == "/library/storage" {
            Route::Library(LibraryTab::Storage)
        } else if p == "/library/youtube" {
            Route::Library(LibraryTab::Youtube)
        } else if p == "/library/all" {
            Route::Library(LibraryTab::All)
        } else if p == "/library/collections" {
            Route::Library(LibraryTab::Collections)
        } else if p == "/library/schedule" || p == "/calendar" || p.starts_with("/schedule") {
            Route::Library(LibraryTab::Schedule)
        } else if p == "/requests/list" {
            Route::Requests(RequestsTab::Requests)
        } else if p == "/requests/issues" {
            Route::Requests(RequestsTab::Issues)
        } else if p == "/requests/users" {
            Route::Requests(RequestsTab::Users)
        } else if matches!(p, "/requests/notifications" | "/settings/notifications") {
            Route::Settings(SettingsTab::Notifications)
        } else if p.starts_with("/requests") {
            Route::Requests(RequestsTab::Discover)
        } else if p == "/pipeline/wanted" {
            Route::Pipeline(PipelineTab::Wanted)
        } else if p == "/pipeline/crossseed" {
            Route::Pipeline(PipelineTab::CrossSeed)
        } else if p == "/pipeline/history" {
            Route::Pipeline(PipelineTab::History)
        } else if p == "/pipeline/swarm" || p == "/pipeline/mycelium" {
            Route::Pipeline(PipelineTab::Swarm)
        } else if p.starts_with("/pipeline") {
            Route::Pipeline(PipelineTab::Transfers)
        } else if p == "/globe" {
            Route::Globe
        } else if p == "/ops/automation" {
            Route::Ops(OpsTab::Automation)
        } else if p == "/ops/plex" {
            Route::Ops(OpsTab::Plex)
        } else if p == "/ops/livetv/studio" {
            Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Studio))
        } else if p == "/ops/livetv/guide" {
            Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Guide))
        } else if p == "/ops/livetv/dvr" {
            Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Dvr))
        } else if p == "/ops/livetv/vod" {
            Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Vod))
        } else if p == "/ops/livetv/endpoints" {
            Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Endpoints))
        } else if p == "/ops/livetv" || p.starts_with("/ops/livetv/") {
            Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Dashboard))
        } else if p.starts_with("/ops") {
            Route::Ops(OpsTab::Guardian)
        } else if p == "/settings/profiles" {
            Route::Settings(SettingsTab::Profiles)
        } else if p == "/settings/vault" {
            Route::Settings(SettingsTab::Vault)
        } else if p == "/settings/setup" {
            Route::Settings(SettingsTab::Setup)
        } else if p == "/settings/transition" {
            Route::Settings(SettingsTab::Transition)
        } else if p == "/settings/system" {
            Route::Settings(SettingsTab::System)
        } else if p.starts_with("/settings") {
            Route::Settings(SettingsTab::Indexers)
        } else {
            Route::Overview
        }
    }

    pub fn title(&self) -> &'static str {
        match self {
            Route::Overview => "Home",
            Route::Library(LibraryTab::Tv) => "Library · TV Series",
            Route::Library(LibraryTab::Movies) => "Library · Movies",
            Route::Library(LibraryTab::Duplicates) => "Library · Duplicates",
            Route::Library(LibraryTab::Storage) => "Library · Storage & seeding",
            Route::Library(LibraryTab::Youtube) => "Library · YouTube & Feeds",
            Route::Library(LibraryTab::All) => "Library · All Media",
            Route::Library(LibraryTab::Collections) => "Library · Collections & Overlays",
            Route::Library(LibraryTab::Schedule) => "Calendar",
            Route::Requests(RequestsTab::Discover) => "Discover",
            Route::Requests(RequestsTab::Requests) => "Activity · Requests",
            Route::Requests(RequestsTab::Issues) => "Activity · Issues",
            Route::Requests(RequestsTab::Users) => "Manage · Users & invites",
            Route::Pipeline(PipelineTab::Transfers) => "Activity · Transfers",
            Route::Pipeline(PipelineTab::Wanted) => "Activity · Wanted & Subtitles",
            Route::Pipeline(PipelineTab::CrossSeed) => "Activity · Cross-Seed",
            Route::Pipeline(PipelineTab::History) => "Activity · History & Blocklist",
            Route::Pipeline(PipelineTab::Swarm) => "Activity · Mycelium",
            Route::Globe => "Swarm Globe",
            Route::Ops(OpsTab::Guardian) => "Manage · Seeding protection",
            Route::Ops(OpsTab::Automation) => "Manage · Automation & IRC",
            Route::Ops(OpsTab::Plex) => "Manage · Plex Server",
            Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Dashboard)) => "Manage · Live TV Now Playing",
            Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Studio)) => "Manage · Live TV Channels",
            Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Guide)) => "Manage · Live TV Guide",
            Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Dvr)) => "Manage · Live TV DVR",
            Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Vod)) => "Manage · Live TV On Demand",
            Route::Ops(OpsTab::LiveTv(LiveTvSubTab::Endpoints)) => {
                "Manage · Live TV Sources & Clients"
            }
            Route::Settings(SettingsTab::Indexers) => "Manage · Search sources",
            Route::Settings(SettingsTab::Profiles) => "Manage · Media preferences",
            Route::Settings(SettingsTab::Vault) => "Manage · Secrets Vault",
            Route::Settings(SettingsTab::Notifications) => "Manage · Notifications",
            Route::Settings(SettingsTab::Setup) => "Manage · Setup & Modules",
            Route::Settings(SettingsTab::Transition) => "Manage · Migration",
            Route::Settings(SettingsTab::System) => "Manage · System & MCP",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AuthSession {
    pub checked: bool,
    pub unlocked: bool,
    pub auth_required: bool,
    pub is_admin: bool,
    pub allow_playback: bool,
    pub setup_required: bool,
    pub loopback_onboarding: bool,
    pub kind: String,
    pub role: String,
    pub username: String,
    pub user_id: String,
    pub portal_preview: bool,
    pub session_user: bool,
    pub requests_available: Option<bool>,
    pub requests_browse_only: bool,
    pub suggestions_available: bool,
    pub logout_pending: bool,
}

/// True when a verified user record carries an explicit playback grant.
pub fn user_allows_playback(user: Option<&Value>) -> bool {
    let Some(raw) = user else {
        return false;
    };
    if raw.get("enabled").and_then(Value::as_bool) == Some(false) {
        return false;
    }
    let perm_bits = raw.get("permissions").and_then(Value::as_u64).unwrap_or(0);
    let has_perm_bit = (perm_bits & ((1 << 8) | (1 << 7))) != 0;
    let has_explicit_flag = raw.get("allow_playback").and_then(Value::as_bool) == Some(true)
        || raw.get("media_playback").and_then(Value::as_bool) == Some(true)
        || raw
            .get("notify_prefs_json")
            .and_then(|p| p.get("media_playback"))
            .and_then(Value::as_bool)
            == Some(true)
        || raw
            .get("notify_prefs_json")
            .and_then(|p| p.get("invite_scope"))
            .and_then(|s| s.get("allow_playback"))
            .and_then(Value::as_bool)
            == Some(true);
    has_perm_bit || has_explicit_flag
}

/// Session data supplies access on a direct visit to My Requests.
/// Discover can also recheck it from the latest quota response.
pub fn requests_browse_only(quota: &Value) -> bool {
    quota.get("can_request").and_then(Value::as_bool) == Some(false)
        && quota.get("can_request_4k").and_then(Value::as_bool) != Some(true)
}

impl AuthSession {
    pub fn verified(me: &Value) -> Self {
        use crate::api::{b_field, s_field};
        let required = me
            .get("auth_required")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let kind: String = s_field(me, &["kind"]).into();
        let user_id = if kind == "session" {
            s_field(me, &["user_id"])
        } else {
            ""
        };
        let session_user = !user_id.is_empty();
        let is_admin = !required || b_field(me, &["is_admin"]);
        let allow_playback = is_admin
            || b_field(me, &["allow_playback"])
            || (kind == "session" && session_user && user_allows_playback(me.get("user")));
        Self {
            checked: true,
            unlocked: !required || b_field(me, &["authenticated"]),
            auth_required: required,
            is_admin,
            allow_playback,
            setup_required: b_field(me, &["setup_required"]),
            loopback_onboarding: b_field(me, &["loopback_onboarding"]),
            kind,
            role: s_field(me, &["role"]).into(),
            username: s_field(me, &["username"]).into(),
            user_id: user_id.into(),
            session_user,
            requests_available: me.get("requests_available").and_then(Value::as_bool),
            requests_browse_only: me.get("quota").is_some_and(requests_browse_only),
            suggestions_available: session_user
                && me
                    .get("quota")
                    .is_some_and(|q| b_field(q, &["suggestions_available"])),
            ..Self::default()
        }
    }

    pub fn can_lock_session(&self, has_token: bool) -> bool {
        self.auth_required && self.kind != "lan_bypass" && (self.kind != "admin_token" || has_token)
    }
}

impl Default for AuthSession {
    fn default() -> Self {
        Self {
            checked: false,
            unlocked: false,
            auth_required: false,
            is_admin: true,
            allow_playback: false,
            setup_required: false,
            loopback_onboarding: false,
            kind: String::new(),
            role: "admin".to_string(),
            username: "admin".to_string(),
            user_id: String::new(),
            portal_preview: false,
            session_user: false,
            requests_available: None,
            requests_browse_only: false,
            suggestions_available: false,
            logout_pending: false,
        }
    }
}

/// Returns an empty tooltip while Incognito mode is active so native browser
/// hover tooltips cannot leak sensitive titles, paths, trackers, or IPs.
pub fn incognito_title(app: AppState, tip: &str) -> String {
    if app.incognito.get() {
        String::new()
    } else {
        tip.to_string()
    }
}

/// Monotonic generation guard for async fetches so stale responses never
/// overwrite newer state.
#[derive(Clone, Copy)]
pub struct FetchSeq(RwSignal<u64>);

impl Default for FetchSeq {
    fn default() -> Self {
        Self::new()
    }
}

impl FetchSeq {
    pub fn new() -> Self {
        Self(RwSignal::new(0))
    }

    pub fn next(&self) -> u64 {
        let seq = self.0.get_untracked().wrapping_add(1);
        let _ = self.0.try_set(seq);
        seq
    }

    pub fn is_current(&self, seq: u64) -> bool {
        self.0.try_get_untracked() == Some(seq)
    }

    pub fn invalidate(&self) {
        let _ = self.0.try_update(|n| *n = n.wrapping_add(1));
    }
}

#[derive(Clone, Debug)]
pub struct ToastItem {
    pub id: u64,
    pub(crate) topic: Option<&'static str>,
    pub kind: String, // ok | warn | danger | info
    pub message: String,
}

#[derive(Clone, Debug)]
pub struct DetailTarget {
    pub item_id: String,
    pub initial_tab: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum YouTubeTarget {
    Episode,
    Series,
    Video,
}

impl YouTubeTarget {
    pub fn for_item(kind: &str, episode: bool) -> Self {
        match kind {
            "tv" | "series" | "show" | "shows" if episode => Self::Episode,
            "tv" | "series" | "show" | "shows" => Self::Series,
            _ => Self::Video,
        }
    }
}

#[derive(Clone, Debug)]
pub struct FindAddTarget {
    pub query: String,
    pub source: &'static str,
}

#[derive(Clone, Debug)]
pub struct ISearchTarget {
    pub prefer_youtube: bool,
    pub youtube_target: YouTubeTarget,
    pub special_episode: bool,
    pub item_id: String,
    pub title: String,
    pub query: String,
    pub node_id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct IncidentReview {
    pub report: Value,
}

const PRIVATE_REVIEW_HELP: &str = "Choose Show info, then try again to review what will change.";

#[derive(Clone, Debug)]
pub struct DangerConfirmReq {
    pub title: String,
    pub subtitle: String,
    pub blast_summary: String,
    pub confirm_label: String,
    pub ack_label: Option<String>,
    pub endpoint: String,
    pub method: String,
    pub payload: Value,
    pub on_done_msg: String,
}

#[derive(Clone, Debug)]
pub struct DeleteTarget {
    pub ids: Vec<String>,
    pub label: String,
}

#[derive(Clone, Debug)]
pub struct TransferRemoveTarget {
    pub hashes: Vec<String>,
    pub label: String,
    pub is_private: bool,
    pub tracker: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PeerRequest {
    Sending,
    Sent,
    Unconfirmed,
}

// In-memory navigation state only. Never persist a private search, selection
// or inspection target to local storage or carry it to a different account.
#[derive(Clone, Debug)]
pub(crate) struct TransferView {
    pub filters: [String; 7],
    pub top: f64,
}

#[derive(Clone, Debug)]
pub enum TransferFocus {
    Client { backend: String, instance: String },
    Inspect { hash: String, tab: &'static str },
    Attention,
}

pub fn normalize_ui_scale(raw: &str) -> &'static str {
    match raw.trim() {
        "90" => "90",
        "110" => "110",
        "125" => "125",
        _ => "100",
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WsConnState {
    Connecting,
    Live,
    Reconnecting { attempt: u32, retry_secs: u32 },
    AuthPaused,
    RateLimited { retry_after_secs: u32 },
    Offline,
    Stopped,
}

impl WsConnState {
    pub fn is_live(&self) -> bool {
        matches!(self, Self::Live)
    }

    pub fn dot_class(&self) -> &'static str {
        match self {
            Self::Live => "ws-dot live",
            Self::Connecting | Self::Reconnecting { .. } | Self::RateLimited { .. } => {
                "ws-dot warn"
            }
            Self::AuthPaused | Self::Offline | Self::Stopped => "ws-dot err",
        }
    }

    pub fn badge_tone(&self) -> &'static str {
        match self {
            Self::Live => "ok",
            Self::AuthPaused => "danger",
            Self::Connecting
            | Self::Reconnecting { .. }
            | Self::RateLimited { .. }
            | Self::Offline
            | Self::Stopped => "warn",
        }
    }

    pub fn icon_kind(&self) -> crate::components::icons::IconKind {
        use crate::components::icons::IconKind;
        match self {
            Self::Live => IconKind::Check,
            Self::Connecting | Self::Reconnecting { .. } => IconKind::Refresh,
            Self::AuthPaused => IconKind::Lock,
            Self::RateLimited { .. } => IconKind::Warn,
            Self::Offline | Self::Stopped => IconKind::Alert,
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::Connecting => "Connecting".to_string(),
            Self::Live => "Live".to_string(),
            Self::Reconnecting { retry_secs, .. } => crate::api::cat2(
                "Reconnecting in ",
                &crate::api::cat2(&retry_secs.to_string(), "s"),
            ),
            Self::AuthPaused => "Auth paused".to_string(),
            Self::RateLimited { retry_after_secs } => crate::api::cat2(
                "Rate limited (",
                &crate::api::cat2(&retry_after_secs.to_string(), "s)"),
            ),
            Self::Offline => "Offline".to_string(),
            Self::Stopped => "Paused".to_string(),
        }
    }
}

pub fn resolve_route_and_canonicalize() -> Route {
    let loc = crate::api::window().location();
    let pathname = loc.pathname().unwrap_or_else(|_| "/".to_string());
    let hash = loc.hash().unwrap_or_default();
    let route = Route::from_location(&pathname, &hash);
    let p = pathname.trim_end_matches('/');
    let h = hash.trim_start_matches('#').trim_start_matches('/');
    if p == "/calendar"
        || p.starts_with("/schedule")
        || ((p.is_empty() || p == "/") && h == "calendar")
    {
        if let Ok(hist) = crate::api::window().history() {
            let search = loc.search().unwrap_or_default();
            let canonical = crate::api::cat2(&route.to_path(), &search);
            let _ = hist.replace_state_with_url(&wasm_bindgen::JsValue::NULL, "", Some(&canonical));
        }
    }
    route
}

#[derive(Clone, Copy)]
pub struct AppState {
    pub route: RwSignal<Route>,
    pub prev_non_globe_route: RwSignal<Route>,
    pub auth: RwSignal<AuthSession>,
    pub theme: RwSignal<String>,
    pub density: RwSignal<String>,
    pub ui_scale: RwSignal<String>,
    pub incognito: RwSignal<bool>,
    /// The rest of the workspaces, on phones.
    pub more_open: RwSignal<bool>,
    pub ws_state: RwSignal<WsConnState>,
    pub ws_last_live_ms: RwSignal<Option<f64>>,
    pub status: RwSignal<Value>,
    pub modules: RwSignal<Vec<Value>>,
    pub module_change: RwSignal<Option<String>>,
    pub module_feedback: RwSignal<Option<(String, String)>>,
    pub module_epoch: RwSignal<u64>,
    pub events: RwSignal<Vec<Value>>,
    pub tv_alerts: RwSignal<Vec<Value>>,
    pub toasts: RwSignal<Vec<ToastItem>>,
    session_generation: RwSignal<u32>,
    view_generation: u32,
    pub next_toast_id: RwSignal<u64>,
    pub cmd_open: RwSignal<bool>,
    pub shortcuts_open: RwSignal<bool>,
    pub modules_popover_open: RwSignal<bool>,
    pub speed_popover_open: RwSignal<bool>,
    pub display_popover_open: RwSignal<bool>,
    pub detail_target: RwSignal<Option<DetailTarget>>,
    pub isearch_target: RwSignal<Option<ISearchTarget>>,
    pub find_add_open: RwSignal<Option<FindAddTarget>>,
    pub buckets: RwSignal<Vec<Value>>,
    pub active_bucket: RwSignal<String>,
    pub danger_confirm: RwSignal<Option<DangerConfirmReq>>,
    pub delete_target: RwSignal<Option<DeleteTarget>>,
    pub transfer_remove_target: RwSignal<Option<TransferRemoveTarget>>,
    pub transfer_focus: RwSignal<Option<TransferFocus>>,
    pub(crate) transfer_view: RwSignal<Option<TransferView>>,
    pub(crate) peer_requests: RwSignal<std::collections::BTreeMap<String, PeerRequest>>,
    pub(crate) home_top: RwSignal<f64>,
    pub request_filter: RwSignal<String>,
    pub transfer_add_open: RwSignal<bool>,
    pub torrent_create_open: RwSignal<bool>,
    pub qbit_drawer_open: RwSignal<bool>,
    pub qbit_cats_open: RwSignal<bool>,
    pub qbit_instances: RwSignal<Vec<Value>>,
    pub qbit_ip_audit: RwSignal<Value>,
    pub qbit_fleet_error: RwSignal<Option<String>>,
    pub qbit_ip_audit_error: RwSignal<Option<String>>,
    pub shell_sync_error: RwSignal<Option<String>>,
    pub qbit_alt_speed: RwSignal<bool>,
    pub qbit_session_paused: RwSignal<bool>,
    pub qbit_active_instance: RwSignal<String>,
    pub transfer_delta_tick: RwSignal<u64>,
    pub last_transfer_delta: RwSignal<Value>,
    pub escape_tick: RwSignal<u64>,
    pub help_ctx: RwSignal<Option<Route>>,
    pub incident_target: RwSignal<Option<IncidentReview>>,
    pub globe_hash_filter: RwSignal<Option<String>>,
    pub globe_backend_filter: RwSignal<Option<String>>,
    pub dl_rate_bps: RwSignal<u64>,
    pub ul_rate_bps: RwSignal<u64>,
    pub livetv_telemetry: RwSignal<Value>,
    pub livetv_event_tick: RwSignal<u64>,
    pub livetv_focus_channel: RwSignal<Option<String>>,
    pub vault_search: RwSignal<String>,
    pub setup_target: RwSignal<Option<SetupTarget>>,
    pub profile_target: RwSignal<Option<&'static str>>,
    pub library_kind_target: RwSignal<Option<String>>,
    pub duplicates_search: RwSignal<String>,
    pub refresh_tick: RwSignal<u64>,
    pub portal_poll_tick: RwSignal<u64>,
}

impl AppState {
    pub fn new(initial_route: Route) -> Self {
        let theme = if get_stored("monarr_theme").as_deref() == Some("light") {
            "light".to_string()
        } else {
            "dark".to_string()
        };
        let density = if get_stored("monarr_density").as_deref() == Some("compact") {
            "compact".to_string()
        } else {
            "comfortable".to_string()
        };
        let ui_scale =
            normalize_ui_scale(get_stored("monarr_ui_scale").as_deref().unwrap_or("100"))
                .to_string();
        let incognito = get_stored("monarr_incognito").as_deref() == Some("true");
        set_root_dataset("theme", &theme);
        set_root_dataset("density", &density);
        set_root_dataset("scale", &ui_scale);
        set_root_dataset("incognito", if incognito { "true" } else { "false" });

        Self {
            route: RwSignal::new(initial_route.clone()),
            prev_non_globe_route: RwSignal::new(if initial_route == Route::Globe {
                Route::Overview
            } else {
                initial_route
            }),
            auth: RwSignal::new(AuthSession::default()),
            theme: RwSignal::new(theme),
            density: RwSignal::new(density),
            ui_scale: RwSignal::new(ui_scale),
            incognito: RwSignal::new(incognito),
            more_open: RwSignal::new(false),
            ws_state: RwSignal::new(WsConnState::Stopped),
            ws_last_live_ms: RwSignal::new(None),
            status: RwSignal::new(Value::Null),
            modules: RwSignal::new(Vec::new()),
            module_change: RwSignal::new(None),
            module_feedback: RwSignal::new(None),
            module_epoch: RwSignal::new(0),
            events: RwSignal::new(Vec::new()),
            tv_alerts: RwSignal::new(Vec::new()),
            toasts: RwSignal::new(Vec::new()),
            session_generation: RwSignal::new(0),
            view_generation: 0,
            next_toast_id: RwSignal::new(1),
            cmd_open: RwSignal::new(false),
            shortcuts_open: RwSignal::new(false),
            modules_popover_open: RwSignal::new(false),
            speed_popover_open: RwSignal::new(false),
            display_popover_open: RwSignal::new(false),
            detail_target: RwSignal::new(None),
            isearch_target: RwSignal::new(None),
            find_add_open: RwSignal::new(None),
            buckets: RwSignal::new(Vec::new()),
            active_bucket: RwSignal::new(String::new()),
            danger_confirm: RwSignal::new(None),
            delete_target: RwSignal::new(None),
            transfer_remove_target: RwSignal::new(None),
            transfer_focus: RwSignal::new(None),
            transfer_view: RwSignal::new(None),
            peer_requests: RwSignal::new(Default::default()),
            home_top: RwSignal::new(0.0),
            request_filter: RwSignal::new(String::new()),
            transfer_add_open: RwSignal::new(false),
            torrent_create_open: RwSignal::new(false),
            qbit_drawer_open: RwSignal::new(false),
            qbit_cats_open: RwSignal::new(false),
            qbit_instances: RwSignal::new(Vec::new()),
            qbit_ip_audit: RwSignal::new(Value::Null),
            qbit_fleet_error: RwSignal::new(None),
            qbit_ip_audit_error: RwSignal::new(None),
            shell_sync_error: RwSignal::new(None),
            qbit_alt_speed: RwSignal::new(false),
            qbit_session_paused: RwSignal::new(false),
            qbit_active_instance: RwSignal::new(String::new()),
            transfer_delta_tick: RwSignal::new(0),
            last_transfer_delta: RwSignal::new(Value::Null),
            escape_tick: RwSignal::new(0),
            help_ctx: RwSignal::new(None),
            incident_target: RwSignal::new(None),
            globe_hash_filter: RwSignal::new(None),
            globe_backend_filter: RwSignal::new(None),
            dl_rate_bps: RwSignal::new(0),
            ul_rate_bps: RwSignal::new(0),
            livetv_telemetry: RwSignal::new(Value::Null),
            livetv_event_tick: RwSignal::new(0),
            livetv_focus_channel: RwSignal::new(None),
            vault_search: RwSignal::new(String::new()),
            setup_target: RwSignal::new(None),
            profile_target: RwSignal::new(None),
            library_kind_target: RwSignal::new(None),
            duplicates_search: RwSignal::new(String::new()),
            refresh_tick: RwSignal::new(0),
            portal_poll_tick: RwSignal::new(0),
        }
    }

    pub(crate) fn remember_home(&self) {
        if self.route.get_untracked() == Route::Overview {
            self.home_top
                .set(crate::api::window().scroll_y().unwrap_or_default().max(0.0));
        }
    }

    pub(crate) fn current_session(&self) -> bool {
        self.session_generation.try_get_untracked() == Some(self.view_generation)
    }

    pub fn open_setup(&self, section: SetupTarget) {
        self.setup_target.set(Some(section));
        self.navigate(Route::Settings(SettingsTab::Setup));
    }

    pub fn open_modules(&self, feature: &'static str) {
        self.open_setup(SetupTarget::Modules {
            filter: feature,
            origin: self.route.get_untracked(),
        });
    }

    pub fn open_profiles(&self, section: &'static str) {
        self.profile_target.set(Some(section));
        self.navigate(Route::Settings(SettingsTab::Profiles));
    }

    pub fn navigate(&self, target: Route) {
        if target != Route::Library(LibraryTab::All) {
            self.library_kind_target.set(None);
        }
        if target != Route::Settings(SettingsTab::Profiles) {
            self.profile_target.set(None);
        }
        if target != Route::Settings(SettingsTab::Setup) {
            self.setup_target.set(None);
        }
        let cur = self.route.get_untracked();
        if cur == target {
            self.more_open.set(false);
            self.modules_popover_open.set(false);
            self.speed_popover_open.set(false);
            self.display_popover_open.set(false);
            return;
        }
        self.remember_home();
        if cur != Route::Globe {
            self.prev_non_globe_route.set(cur);
        }
        let path = target.to_path();
        if let Ok(hist) = crate::api::window().history() {
            let _ = hist.push_state_with_url(&wasm_bindgen::JsValue::NULL, "", Some(&path));
        }
        self.route.set(target);
        self.more_open.set(false);
        self.modules_popover_open.set(false);
        self.speed_popover_open.set(false);
        self.display_popover_open.set(false);
    }

    pub fn for_session(mut self) -> Self {
        self.view_generation = self.session_generation.get_untracked();
        self
    }

    pub fn end_session_notifications(&self) {
        self.incident_target.set(None);
        self.danger_confirm.set(None);
        self.delete_target.set(None);
        self.transfer_remove_target.set(None);
        self.detail_target.set(None);
        self.isearch_target.set(None);
        self.find_add_open.set(None);
        self.setup_target.set(None);
        self.profile_target.set(None);
        self.request_filter.set(String::new());
        self.peer_requests.set(Default::default());
        self.transfer_view.set(None);
        self.transfer_focus.set(None);
        self.home_top.set(0.0);
        self.session_generation.update(|n| *n = n.wrapping_add(1));
        self.module_epoch.update(|n| *n += 1);
        self.module_change.set(None);
        self.module_feedback.set(None);
        self.toasts.set(Vec::new());
        clear_all_toast_timers();
    }

    pub fn toast(&self, kind: &str, msg: impl Into<String>) {
        self.toast_for(None, kind, msg.into());
    }

    /// A later result for one action supersedes its earlier notice, even when
    /// Private mode hides the text. Other notices still deduplicate by message.
    pub(crate) fn toast_for(&self, topic: Option<&'static str>, kind: &str, message: String) {
        // An old callback can complete after a different account has signed in.
        if self.session_generation.try_get_untracked() != Some(self.view_generation)
            || !self.auth.with_untracked(|auth| auth.unlocked)
        {
            return;
        }
        let id = self.next_toast_id.get_untracked();
        self.next_toast_id.set(id + 1);
        let message = if self.incognito.get_untracked() {
            match message.as_str() {
                "Copying is off in Private mode." | PRIVATE_REVIEW_HELP => message,
                _ => match kind {
                    "ok" => "Done. Details hidden in Private mode.",
                    "danger" => "Couldn’t finish. Turn off Private mode to check the details.",
                    "warn" => "Check this action. Details hidden in Private mode.",
                    _ => "Update received. Details hidden in Private mode.",
                }
                .to_string(),
            }
        } else {
            message
        };
        let item = ToastItem {
            id,
            topic,
            kind: kind.to_string(),
            message,
        };
        let mut kept_ids = Vec::with_capacity(5);
        self.toasts.update(|list| {
            list.retain(|old| {
                old.topic != topic
                    || (topic.is_none() && (old.kind != item.kind || old.message != item.message))
            });
            list.push(item);
            if list.len() > 5 {
                list.remove(0);
            }
            kept_ids.extend(list.iter().map(|t| t.id));
        });
        reap_toast_timers(&kept_ids);
        let toasts = self.toasts;
        let cb = wasm_bindgen::closure::Closure::<dyn FnMut()>::new(move || {
            let _ = toasts.try_update(|list| list.retain(|t| t.id != id));
            // Defer dropping the Closure until the next toast/session-end call
            // so we never free a Closure synchronously inside its own JS frame.
            mark_toast_timer_expired(id);
        });
        if let Ok(timer_id) = crate::api::window()
            .set_timeout_with_callback_and_timeout_and_arguments_0(
                wasm_bindgen::JsCast::unchecked_ref(cb.as_ref()),
                4500,
            )
        {
            store_toast_timer(id, timer_id, cb);
        }
    }

    pub fn set_theme(&self, t: &str) {
        let next = if t == "light" { "light" } else { "dark" };
        self.theme.set(next.to_string());
        set_root_dataset("theme", next);
        set_stored("monarr_theme", next, true);
    }

    pub fn toggle_theme(&self) {
        let next = if self.theme.get_untracked() == "light" {
            "dark"
        } else {
            "light"
        };
        self.set_theme(next);
    }

    pub fn set_density(&self, d: &str) {
        let next = if d == "compact" {
            "compact"
        } else {
            "comfortable"
        };
        self.density.set(next.to_string());
        set_root_dataset("density", next);
        set_stored("monarr_density", next, true);
    }

    pub fn toggle_density(&self) {
        let next = if self.density.get_untracked() == "compact" {
            "comfortable"
        } else {
            "compact"
        };
        self.set_density(next);
    }

    pub fn set_ui_scale(&self, s: &str) {
        let next = normalize_ui_scale(s);
        self.ui_scale.set(next.to_string());
        set_root_dataset("scale", next);
        set_stored("monarr_ui_scale", next, true);
    }

    /// Check at the point of action. A dialog opened before a privacy or
    /// session change is no longer permission to act on a hidden selection.
    pub(crate) fn can_review_change(&self) -> bool {
        if !self.current_session() {
            return false;
        }
        if self.incognito.get_untracked() {
            self.toast("info", PRIVATE_REVIEW_HELP);
            return false;
        }
        true
    }

    pub fn set_incognito(&self, on: bool) {
        if on {
            self.incident_target.set(None);
            self.danger_confirm.set(None);
        }
        self.toasts.set(Vec::new());
        self.incognito.set(on);
        set_root_dataset("incognito", if on { "true" } else { "false" });
        set_stored("monarr_incognito", if on { "true" } else { "false" }, true);
        sync_globe_privacy_mask(on);
    }

    pub fn toggle_incognito(&self) {
        let next = !self.incognito.get_untracked();
        self.set_incognito(next);
        if !next {
            self.toast("info", "Private mode off. Normal view restored.");
        }
    }

    pub fn trigger_refresh(&self) {
        self.refresh_tick.update(|n| *n += 1);
    }

    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pub fn trigger_portal_poll(&self) {
        self.portal_poll_tick.update(|n| *n = n.wrapping_add(1));
    }

    #[inline(never)]
    pub fn confirm_delete(
        &self,
        title: &'static str,
        subtitle: String,
        blast_summary: String,
        confirm_label: &'static str,
        endpoint: String,
        on_done_msg: &'static str,
    ) {
        self.danger_confirm.set(Some(DangerConfirmReq {
            title: title.to_string(),
            subtitle,
            blast_summary,
            confirm_label: confirm_label.to_string(),
            ack_label: None,
            endpoint,
            method: "DELETE".to_string(),
            payload: Value::Null,
            on_done_msg: on_done_msg.to_string(),
        }));
    }

    pub fn open_find_add(&self, initial_query: impl Into<String>) {
        self.find_add_open.set(Some(FindAddTarget {
            query: initial_query.into(),
            source: "all",
        }));
    }

    pub fn find_youtube_channels(&self, title: &str) {
        self.find_add_open.set(Some(FindAddTarget {
            query: title.to_owned(),
            source: "youtube",
        }));
    }

    pub fn refresh_buckets(&self) {
        let buckets = self.buckets;
        let active = self.active_bucket;
        let at_request = active.get_untracked();
        crate::api::spawn_req_res(
            "GET",
            "/api/v1/buckets".to_string(),
            None,
            Box::new(move |res| {
                if let Ok(v) = res {
                    let list = crate::api::arr_field(&v, &["buckets", "items"]).to_vec();
                    // A deleted group must not leave the library filtered to a
                    // choice that no longer appears on screen. Ignore a changed
                    // selection while the request was in flight.
                    if !at_request.is_empty()
                        && active.try_get_untracked().as_ref() == Some(&at_request)
                        && !list
                            .iter()
                            .any(|group| crate::api::s_field(group, &["id"]) == at_request)
                    {
                        let _ = active.try_set(String::new());
                    }
                    let _ = buckets.try_set(list);
                }
            }),
        );
    }

    pub fn module_status(&self, id: &str) -> ModuleStatus {
        let target = canonical_mod_id(id);
        self.modules
            .get()
            .iter()
            .find(|m| {
                let mid = crate::api::s_field(m, &["id", "name"]);
                canonical_mod_id(mid).eq_ignore_ascii_case(target)
            })
            .map(parse_module_status)
            .unwrap_or(ModuleStatus::NotCompiled)
    }

    pub fn is_module_running(&self, id: &str) -> bool {
        self.module_status(id) == ModuleStatus::Running
    }

    pub fn module_active(&self, id: &str) -> bool {
        self.modules.with(|mods| module_active_in(mods, id))
    }

    pub fn has_transfer_client(&self) -> bool {
        self.module_active("bt-external")
            || self.module_active("usenet")
            || self.module_active("swarm")
    }

    pub fn is_module_compiled(&self, id: &str) -> bool {
        self.module_status(id) != ModuleStatus::NotCompiled
    }

    pub fn module_counts(&self) -> (usize, usize, usize, usize) {
        let mods = self.modules.get();
        if mods.is_empty() {
            let st = self.status.get();
            let running = crate::api::i_field(&st, &["running_modules"]).max(0) as usize;
            let compiled = crate::api::i_field(&st, &["compiled_modules"]).max(0) as usize;
            return (running, compiled, 0, 0);
        }
        let mut running = 0usize;
        let mut compiled = 0usize;
        let mut unhealthy = 0usize;
        let mut not_compiled = 0usize;
        for m in &mods {
            match parse_module_status(m) {
                ModuleStatus::NotCompiled => not_compiled += 1,
                ModuleStatus::Running => {
                    compiled += 1;
                    running += 1;
                }
                ModuleStatus::Degraded | ModuleStatus::Failed => {
                    compiled += 1;
                    unhealthy += 1;
                }
                ModuleStatus::Starting | ModuleStatus::Stopping | ModuleStatus::Disabled => {
                    compiled += 1;
                }
            }
        }
        (running, compiled, unhealthy, not_compiled)
    }

    pub fn has_postprocess_worker(&self) -> bool {
        if let Some(avail) = self
            .status
            .get()
            .get("postprocess_available")
            .and_then(Value::as_bool)
        {
            return avail;
        }
        POSTPROCESS_CAPABLE_MODULES
            .iter()
            .any(|id| self.is_module_running(id))
    }
}

pub fn sync_globe_privacy_mask(enabled: bool) {
    let w = crate::api::window();
    if let Ok(globe) = js_sys::Reflect::get(&w, &wasm_bindgen::JsValue::from_str("MonarrGlobe")) {
        if !globe.is_undefined() && !globe.is_null() {
            if let Ok(set_fn) =
                js_sys::Reflect::get(&globe, &wasm_bindgen::JsValue::from_str("setPrivacyMask"))
            {
                if let Some(f) = wasm_bindgen::JsCast::dyn_ref::<js_sys::Function>(&set_fn) {
                    let _ = f.call1(&globe, &wasm_bindgen::JsValue::from_bool(enabled));
                }
            }
        }
    }
}

type ToastTimerEntry = (i32, wasm_bindgen::closure::Closure<dyn FnMut()>);
type ToastTimerMap = std::collections::HashMap<u64, ToastTimerEntry>;

thread_local! {
    static TOAST_TIMERS: std::cell::RefCell<ToastTimerMap> =
        std::cell::RefCell::new(std::collections::HashMap::new());
    static TOAST_EXPIRED: std::cell::RefCell<Vec<u64>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn mark_toast_timer_expired(id: u64) {
    TOAST_EXPIRED.with(|q| q.borrow_mut().push(id));
}

fn store_toast_timer(id: u64, timer_id: i32, cb: wasm_bindgen::closure::Closure<dyn FnMut()>) {
    TOAST_TIMERS.with(|map| {
        if let Some((old_timer, _)) = map.borrow_mut().insert(id, (timer_id, cb)) {
            crate::api::window().clear_timeout_with_handle(old_timer);
        }
    });
}

fn reap_toast_timers(kept_ids: &[u64]) {
    let expired: Vec<u64> = TOAST_EXPIRED.with(|q| std::mem::take(&mut *q.borrow_mut()));
    TOAST_TIMERS.with(|map| {
        let mut map = map.borrow_mut();
        for id in expired {
            map.remove(&id);
        }
        let stale: Vec<u64> = map
            .keys()
            .copied()
            .filter(|id| !kept_ids.contains(id))
            .collect();
        for id in stale {
            if let Some((timer_id, _)) = map.remove(&id) {
                crate::api::window().clear_timeout_with_handle(timer_id);
            }
        }
    });
}

fn clear_all_toast_timers() {
    let expired: Vec<u64> = TOAST_EXPIRED.with(|q| std::mem::take(&mut *q.borrow_mut()));
    let expired_set: std::collections::HashSet<u64> = expired.into_iter().collect();
    TOAST_TIMERS.with(|map| {
        for (id, (timer_id, _)) in map.borrow_mut().drain() {
            if !expired_set.contains(&id) {
                crate::api::window().clear_timeout_with_handle(timer_id);
            }
        }
    });
}

#[cfg(test)]
mod route_tests {
    use super::{LibraryTab, Route};

    #[test]
    fn schedule_routes_fold_under_library() {
        assert_eq!(
            Route::from_location("/calendar", "").to_path(),
            "/library/schedule"
        );
        assert_eq!(
            Route::from_location("/schedule", ""),
            Route::Library(LibraryTab::Schedule)
        );
        assert_eq!(
            Route::from_location("/schedule/horizon", ""),
            Route::Library(LibraryTab::Schedule)
        );
        assert_eq!(
            Route::from_location("/library/schedule", ""),
            Route::Library(LibraryTab::Schedule)
        );
        assert_eq!(
            Route::from_location("/", "#calendar"),
            Route::Library(LibraryTab::Schedule)
        );
        assert_eq!(
            Route::Library(LibraryTab::Schedule).to_path(),
            "/library/schedule"
        );
    }

    #[test]
    fn can_lock_session_blocks_lan_bypass_and_open_auth() {
        use super::AuthSession;
        use crate::json_lite::json;

        let lan = AuthSession::verified(&json!({
            "authenticated": true,
            "auth_required": true,
            "kind": "lan_bypass",
            "is_admin": true,
        }));
        assert!(!lan.can_lock_session(false));
        assert!(!lan.can_lock_session(true));

        let open = AuthSession::verified(&json!({
            "authenticated": true,
            "auth_required": true,
            "kind": "admin_token",
            "is_admin": true,
        }));
        assert!(!open.can_lock_session(false));
        assert!(open.can_lock_session(true));

        let no_req = AuthSession::verified(&json!({
            "authenticated": true,
            "auth_required": false,
            "kind": "session",
        }));
        assert!(!no_req.can_lock_session(true));

        let sess = AuthSession::verified(&json!({
            "authenticated": true,
            "auth_required": true,
            "kind": "session",
            "user_id": "u1",
        }));
        assert!(sess.can_lock_session(false));
        assert_eq!(sess.user_id, "u1");
        assert!(open.user_id.is_empty());
    }

    #[test]
    fn auth_session_tracks_playback_grant_and_day0_loopback_flags() {
        use super::{user_allows_playback, AuthSession};
        use crate::json_lite::json;

        let plain_req = AuthSession::verified(&json!({
            "authenticated": true,
            "auth_required": true,
            "kind": "session",
            "role": "requester",
            "user_id": "u-req",
            "user": { "id": "u-req", "enabled": true, "permissions": 0 }
        }));
        assert!(!plain_req.allow_playback);
        assert!(!plain_req.setup_required);

        let invite_playback = AuthSession::verified(&json!({
            "authenticated": true,
            "auth_required": true,
            "kind": "session",
            "role": "requester",
            "user_id": "u-play",
            "user": {
                "id": "u-play",
                "enabled": true,
                "notify_prefs_json": { "invite_scope": { "allow_playback": true } }
            }
        }));
        assert!(invite_playback.allow_playback);

        let bit_playback = AuthSession::verified(&json!({
            "authenticated": true,
            "auth_required": true,
            "kind": "session",
            "role": "requester",
            "user_id": "u-bit",
            "user": { "id": "u-bit", "enabled": true, "permissions": 256 }
        }));
        assert!(bit_playback.allow_playback);
        assert!(!user_allows_playback(Some(&json!({
            "id": "u-dis",
            "enabled": false,
            "permissions": 256,
            "allow_playback": true
        }))));

        let day0_loopback = AuthSession::verified(&json!({
            "authenticated": false,
            "auth_required": true,
            "setup_required": true,
            "loopback_onboarding": true,
        }));
        assert!(!day0_loopback.unlocked);
        assert!(day0_loopback.setup_required);
        assert!(day0_loopback.loopback_onboarding);
    }
}
