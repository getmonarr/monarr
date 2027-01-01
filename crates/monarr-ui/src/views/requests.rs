use crate::api::{
    arr_field, b_field, copy_to_clipboard, f_field, fmt_fixed1, i_field, s_field, spawn_req_res,
    url_encode,
};
use crate::components::dom as d;
use crate::json_lite::{json, Value};
use crate::state::requests_browse_only as browse_only;
use crate::state::{
    module_active_in, AppState, AuthSession, DetailTarget, FindAddTarget, ModuleStatus,
    RequestsTab, Route,
};
use leptos::prelude::*;

mod channels;
mod plex_friends;
mod suggestions;

// ---------------------------------------------------------------------------
// Local Non-Generic AnyView & Async Helpers (Zero Generic Monomorphization)
// ---------------------------------------------------------------------------

#[inline(never)]
fn num_input_id(
    id: &'static str,
    cls: &'static str,
    min: &'static str,
    max: &'static str,
    sig: RwSignal<String>,
) -> AnyView {
    view! {
        <input
            id=id
            type="number"
            class=cls
            min=min
            max=max
            prop:value=move || sig.get()
            on:input=move |ev| sig.set(event_target_value(&ev))
        />
    }
    .into_any()
}

fn detail_modal_shell(on_backdrop: Box<dyn Fn()>, kids: Vec<AnyView>) -> AnyView {
    view! {
        <div class="backdrop" on:click=move |_| on_backdrop()>
            <div
                class="modal-card req-detail-modal"
                role="dialog"
                aria-label="Request details"
                aria-modal="true"
                on:click=move |ev| ev.stop_propagation()
            >{kids}</div>
        </div>
    }
    .into_any()
}

fn fetch_json(
    url: String,
    on_ok: Box<dyn FnOnce(Value)>,
    on_err: Option<Box<dyn FnOnce(String)>>,
    on_finally: Option<Box<dyn FnOnce()>>,
) {
    run_api(
        "GET",
        url,
        Value::Null,
        on_ok,
        on_err.unwrap_or_else(|| Box::new(|_| {})),
        on_finally,
    );
}

// Keep a pending request distinct from an empty response or a failed fetch.
#[derive(Clone, Copy)]
struct PortalRead {
    data: RwSignal<Value>,
    error: RwSignal<Option<String>>,
    loading: RwSignal<bool>,
    requests_offline: RwSignal<bool>,
}

impl PortalRead {
    #[inline(never)]
    fn new() -> Self {
        Self {
            data: d::sig_null(),
            error: d::sig_opt_str(),
            loading: d::sig_bool(true),
            requests_offline: d::sig_bool(false),
        }
    }

    #[inline(never)]
    fn reset(self) {
        self.loading.set(true);
        self.requests_offline.set(false);
        self.error.set(None);
        self.data.set(Value::Null);
    }
}

#[inline(never)]
fn read_portal(url: String, result: PortalRead, epoch: RwSignal<u64>) {
    if result.data.with_untracked(Value::is_null) {
        result.loading.set(true);
    }
    result.error.set(None);
    let id = epoch.get_untracked();
    spawn_req_res(
        "GET",
        url,
        None,
        Box::new(move |response| {
            if epoch.try_get_untracked() == Some(id) {
                // Member sessions cannot read the admin module list. Keep the notice
                // visible through retries until the server answers again.
                result
                    .requests_offline
                    .set(response.as_ref().is_err_and(|e| {
                        e.status == 503 && e.message.starts_with("module 'requests' is ")
                    }));
                match response {
                    Ok(value) => result.data.set(value),
                    Err(err) => result.error.set(Some(err.to_string())),
                }
                result.loading.set(false);
            }
        }),
    );
}

#[inline(never)]
fn portal_response(
    app: AppState,
    read: PortalRead,
    pending: &'static str,
) -> Result<Value, AnyView> {
    if read.loading.get() {
        Err(d::el_role(
            "request-note",
            "status",
            String::new(),
            false,
            vec![d::text(pending)],
        ))
    } else if let Some(e) = read.error.get() {
        Err(d::el_role(
            "request-note",
            "alert",
            String::new(),
            false,
            vec![
                d::strong_t("Couldn’t load this data".into()),
                d::p_t("workspace-description", e),
                d::btn("btn", "Retry", move || app.trigger_refresh()),
            ],
        ))
    } else {
        Ok(read.data.get())
    }
}

fn run_api(
    method: &'static str,
    ep: String,
    body: Value,
    on_ok: Box<dyn FnOnce(Value)>,
    on_err: Box<dyn FnOnce(String)>,
    on_finally: Option<Box<dyn FnOnce()>>,
) {
    let payload = (!matches!(method, "GET" | "DELETE")).then_some(body);
    spawn_req_res(
        method,
        ep,
        payload,
        Box::new(move |res| {
            match res {
                Ok(v) => on_ok(v),
                Err(e) => on_err(e.to_string()),
            }
            if let Some(fin) = on_finally {
                fin();
            }
        }),
    );
}

fn run_toast_api(
    app: AppState,
    method: &'static str,
    ep: String,
    body: Value,
    ok_msg: &'static str,
    on_finally: Option<Box<dyn FnOnce()>>,
) {
    run_api(
        method,
        ep,
        body,
        Box::new(move |_| {
            app.toast("ok", ok_msg);
            app.trigger_refresh();
        }),
        Box::new(move |e| app.toast("danger", e)),
        on_finally,
    );
}

fn run_bool_toast_api(
    app: AppState,
    busy_sig: RwSignal<bool>,
    method: &'static str,
    ep: String,
    body: Value,
    ok_msg: &'static str,
) {
    if app.incognito.get_untracked() {
        return;
    }
    busy_sig.set(true);
    run_toast_api(
        app,
        method,
        ep,
        body,
        ok_msg,
        Some(Box::new(move || {
            let _ = busy_sig.try_set(false);
        })),
    );
}

fn run_id_toast_api(
    app: AppState,
    busy_sig: RwSignal<Option<String>>,
    id: String,
    method: &'static str,
    ep: String,
    body: Value,
    ok_msg: &'static str,
) {
    if app.incognito.get_untracked() {
        return;
    }
    busy_sig.set(Some(id));
    run_toast_api(
        app,
        method,
        ep,
        body,
        ok_msg,
        Some(Box::new(move || {
            let _ = busy_sig.try_set(None);
        })),
    );
}

fn id_busy_btn(
    cls: &'static str,
    idle: &'static str,
    busy_lbl: &'static str,
    busy_sig: RwSignal<Option<String>>,
    id_sv: StoredValue<String>,
    on_click: Box<dyn Fn()>,
) -> AnyView {
    let is_busy = move || busy_sig.get().is_some_and(|b| b == id_sv.get_value());
    if idle == busy_lbl {
        d::btn_dis_fn(cls, idle, Box::new(is_busy), "", on_click)
    } else {
        d::btn_busy_lbl(cls, idle, busy_lbl, Box::new(is_busy), on_click)
    }
}

fn is_admin(app: AppState) -> bool {
    app.auth.get().is_admin
}

fn can_play_portal(app: AppState) -> bool {
    let auth = app.auth.get();
    if !auth.unlocked {
        return false;
    }
    if auth.is_admin {
        app.modules.with(Vec::is_empty) || app.module_active("media-server")
    } else {
        auth.allow_playback
    }
}

fn is_readable_portal_kind(row: &Value) -> bool {
    let raw = s_field(row, &["kind", "media_type", "media_kind"]);
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "comic" | "comics" | "manga" | "book" | "books" | "illustrated"
    ) || matches!(
        crate::components::media_kind::canonical_item_kind(row).as_str(),
        "comic" | "manga" | "book"
    )
}

fn row_is_playable_ready(row: &Value) -> bool {
    if !s_field(row, &["media_file_id"]).trim().is_empty() || b_field(row, &["in_library"]) {
        return true;
    }
    for key in [
        "stage",
        "media_status",
        "monarr_status",
        "availability_status",
        "availability",
        "status",
    ] {
        if matches!(
            s_field(row, &[key]).trim().to_ascii_lowercase().as_str(),
            "available" | "partially available" | "partially_available" | "partial"
        ) {
            return true;
        }
    }
    false
}

fn portal_media_action(
    allow_playback: bool,
    row: &Value,
    fallback_catalog_id: &str,
) -> Option<(&'static str, &'static str, String, String)> {
    if !allow_playback || !row_is_playable_ready(row) {
        return None;
    }
    let cid = {
        let direct = s_field(row, &["catalog_item_id"]).trim();
        if !direct.is_empty() {
            direct
        } else {
            fallback_catalog_id.trim()
        }
    };
    let fid = s_field(row, &["media_file_id"]).trim();
    if cid.is_empty() && fid.is_empty() {
        return None;
    }
    if is_readable_portal_kind(row) {
        Some(("read", "Read", cid.to_string(), fid.to_string()))
    } else {
        Some(("play", "Watch Now", cid.to_string(), fid.to_string()))
    }
}

fn render_portal_media_btn(
    cls: &'static str,
    action: (&'static str, &'static str, String, String),
) -> AnyView {
    let (kind, label, cid, fid) = action;
    if kind == "read" {
        view! {
            <button type="button" class=cls data-read=cid data-file=fid>{label}</button>
        }
        .into_any()
    } else {
        view! {
            <button type="button" class=cls data-play=cid data-file=fid>{label}</button>
        }
        .into_any()
    }
}

fn can_manage_session(auth: &AuthSession) -> bool {
    auth.is_admin || auth.role.eq_ignore_ascii_case("manager")
}

fn can_manage(app: AppState) -> bool {
    can_manage_session(&app.auth.get())
}

fn requests_list_endpoint(auth: &AuthSession) -> &'static str {
    if can_manage_session(auth) {
        "/api/v1/request"
    } else {
        "/api/v1/requests/mine"
    }
}

// Managers see everyone's requests. Only the owner's choices can train their suggestions.
fn owns_request(auth: &AuthSession, row: &Value) -> bool {
    if !auth.session_user || auth.user_id.is_empty() {
        return false;
    }
    let mut found = false;
    for key in ["user_id", "requested_by_user_id"] {
        if let Some(value) = row.get(key).filter(|v| !v.is_null()) {
            if value.as_str() != Some(auth.user_id.as_str()) {
                return false;
            }
            found = true;
        }
    }
    found
}

fn is_requests_portal_available(
    auth: &AuthSession,
    modules_loaded: bool,
    requests_module_active: bool,
) -> bool {
    if !auth.checked || !auth.unlocked {
        return false;
    }
    if modules_loaded {
        requests_module_active
    } else {
        !auth.is_admin
            && auth.requests_available != Some(false)
            && suggestions::can_use_suggestions_session(auth)
    }
}

fn requests_portal_available(app: AppState) -> bool {
    let auth = app.auth.get();
    let mods_loaded = !app.modules.with(Vec::is_empty);
    let active = mods_loaded && app.module_active("requests");
    is_requests_portal_available(&auth, mods_loaded, active)
}

fn norm_kind(v: &Value) -> &'static str {
    let k = s_field(v, &["media_type", "kind"]);
    if k.eq_ignore_ascii_case("tv") || k.eq_ignore_ascii_case("series") {
        "tv"
    } else {
        "movie"
    }
}

fn tmdb_id_of(v: &Value) -> i64 {
    i_field(v, &["tmdb_id", "tmdbId", "id"])
}

// Movie and series IDs overlap. TVMaze can also supply series without a TMDB ID.
#[derive(Clone, Copy, PartialEq)]
enum RequestKey {
    Tmdb(&'static str, i64),
    Tvdb(i64),
    Tvmaze(i64),
}

fn request_key(it: &Value) -> Option<RequestKey> {
    let kind = norm_kind(it);
    let id = tmdb_id_of(it);
    if id > 0 {
        return Some(RequestKey::Tmdb(kind, id));
    }
    if kind == "tv" {
        let tvdb = i_field(it, &["tvdb_id", "tvdbId"]);
        if tvdb > 0 {
            return Some(RequestKey::Tvdb(tvdb));
        }
        let maze = i_field(it, &["tvmaze_id"]);
        if maze > 0 {
            return Some(RequestKey::Tvmaze(maze));
        }
    }
    None
}

#[derive(Clone, Copy, PartialEq)]
enum QuickRequest {
    Submitting,
    Submitted,
}

fn insert_nonempty_str(body: &mut Value, key: &str, val: &str) {
    let trimmed = val.trim();
    if !trimmed.is_empty() {
        if let Some(o) = body.as_object_mut() {
            o.insert(key.into(), json!(trimmed));
        }
    }
}

fn join_str_arr(v: &Value, keys: &[&str]) -> String {
    arr_field(v, keys)
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

fn extract_discover_arr(v: Value) -> Vec<Value> {
    if let Some(a) = v.as_array() {
        a.clone()
    } else {
        arr_field(&v, &["results", "items", "candidates"]).to_vec()
    }
}

#[derive(Clone, Copy)]
struct ReqState {
    detail_epoch: RwSignal<u64>,
    issue_cursors: RwSignal<Vec<String>>,
    quota: PortalRead,
    quota_refresh: RwSignal<()>,
    quick_requests: RwSignal<Vec<(RequestKey, QuickRequest)>>,
    discover_q: RwSignal<String>,
    discover_kind: RwSignal<String>,
    submitted_q: RwSignal<String>,
    submitted_kind: RwSignal<String>,
    search_epoch: RwSignal<u64>,
    movie_page: RwSignal<i64>,
    discover_items: PortalRead,
    series_items: PortalRead,
    receipt: RwSignal<Option<String>>,
    req_items: PortalRead,
    tracking: PortalRead,
    issues: PortalRead,
    users: PortalRead,
    invites: PortalRead,
    selected_item: RwSignal<Value>,
    detail_loading: RwSignal<bool>,
    detail_err: RwSignal<String>,
    req_is_4k: RwSignal<bool>,
    req_seasons: RwSignal<String>,
    req_submitting: RwSignal<bool>,
    sync_busy: RwSignal<bool>,
    req_busy_id: RwSignal<Option<String>>,
    issue_title: RwSignal<String>,
    issue_msg: RwSignal<String>,
    issue_submitting: RwSignal<bool>,
    issue_busy_id: RwSignal<Option<String>>,
    inv_role: RwSignal<String>,
    inv_max_uses: RwSignal<String>,
    inv_allow_playback: RwSignal<bool>,
    inv_creating: RwSignal<bool>,
}

impl ReqState {
    fn new() -> Self {
        Self {
            detail_epoch: RwSignal::new(0),
            issue_cursors: RwSignal::new(Vec::new()),
            quota: PortalRead::new(),
            quota_refresh: RwSignal::new(()),
            quick_requests: RwSignal::new(Vec::new()),
            discover_q: d::sig_str(""),
            discover_kind: d::sig_str("all"),
            submitted_q: d::sig_str(""),
            submitted_kind: d::sig_str("all"),
            search_epoch: RwSignal::new(0),
            movie_page: RwSignal::new(1),
            discover_items: PortalRead::new(),
            series_items: PortalRead::new(),
            receipt: d::sig_opt_str(),
            req_items: PortalRead::new(),
            tracking: PortalRead::new(),
            issues: PortalRead::new(),
            users: PortalRead::new(),
            invites: PortalRead::new(),
            selected_item: d::sig_null(),
            detail_loading: d::sig_bool(false),
            detail_err: d::sig_str(""),
            req_is_4k: d::sig_bool(false),
            req_seasons: d::sig_str(""),
            req_submitting: d::sig_bool(false),
            sync_busy: d::sig_bool(false),
            req_busy_id: d::sig_opt_str(),
            issue_title: d::sig_str(""),
            issue_msg: d::sig_str(""),
            issue_submitting: d::sig_bool(false),
            issue_busy_id: d::sig_opt_str(),
            inv_role: d::sig_str("requester"),
            inv_max_uses: d::sig_str("1"),
            inv_allow_playback: d::sig_bool(false),
            inv_creating: d::sig_bool(false),
        }
    }

    fn invite_created(self, response: &Value, requested_role: &str, requested_uses: u32) -> String {
        let issued_role = match s_field(response, &["assigned_role", "role"]) {
            "" => requested_role,
            role => role,
        };
        let role = match issued_role {
            "manager" => "Manager",
            "admin" => "Admin",
            "viewer" => "Viewer",
            _ => "Requester",
        };
        let uses = response["max_uses"]
            .as_u64()
            .unwrap_or(u64::from(requested_uses));
        let receipt = crate::api::sbuf!(
            role,
            " invite created for ",
            uses,
            if uses == 1 { " account." } else { " accounts." },
            " Copy the link to share it privately."
        );
        // A privileged or reusable link is a choice for this invitation only.
        let _ = self.inv_role.try_set("requester".into());
        let _ = self.inv_max_uses.try_set("1".into());
        let _ = self.inv_allow_playback.try_set(false);
        receipt
    }

    fn run_discover(&self, app: AppState) {
        if app.incognito.get_untracked() {
            return;
        }
        self.movie_page.set(1);
        self.discover_items.reset();
        self.series_items.reset();
        self.submitted_kind.set(self.discover_kind.get_untracked());
        self.submitted_q
            .set(self.discover_q.get_untracked().trim().to_string());
    }

    fn read_movie_page(self, page: i64) {
        self.movie_page.set(page);
        let query = self.submitted_q.with_untracked(|q| url_encode(q));
        let mut url = crate::api::sbuf!("/api/v1/discover/search?q=", query, "&kind=movie");
        if page > 1 {
            url.push_str(&crate::api::fmt_pre("&page=", &page));
        }
        read_portal(url, self.discover_items, self.search_epoch);
    }

    fn quick_status(self, key: RequestKey) -> Option<QuickRequest> {
        self.quick_requests.with(|requests| {
            requests
                .iter()
                .find(|(id, _)| *id == key)
                .map(|(_, status)| *status)
        })
    }

    fn reset_quick_requests(self) {
        // A new search gets fresh availability, but an in-flight POST can
        // still finish after the same title appears in a different result set.
        self.quick_requests.update(|requests| {
            requests.retain(|(_, status)| *status == QuickRequest::Submitting);
        });
    }

    fn close_detail(self) {
        self.detail_epoch.update(|n| *n = n.wrapping_add(1));
        self.selected_item.set(Value::Null);
    }

    fn open_discover_detail(&self, it: Value) {
        self.detail_epoch.update(|n| *n = n.wrapping_add(1));
        let epoch = self.detail_epoch;
        let id = epoch.get_untracked();
        let tid = tmdb_id_of(&it);
        let kind = norm_kind(&it);
        self.receipt.set(None);
        self.selected_item.set(it);
        self.req_is_4k.set(false);
        self.req_seasons.set(String::new());
        self.req_submitting.set(false);
        self.detail_err.set(String::new());
        if tid > 0 {
            self.detail_loading.set(true);
            let sel = self.selected_item;
            let err_sig = self.detail_err;
            let load_sig = self.detail_loading;
            spawn_req_res(
                "GET",
                crate::api::sbuf!("/api/v1/discover/", kind, "/", tid),
                None,
                Box::new(move |response| {
                    if epoch.try_get_untracked() != Some(id) {
                        return;
                    }
                    let cur = sel.get_untracked();
                    if tmdb_id_of(&cur) != tid || norm_kind(&cur) != kind {
                        return;
                    }
                    match response {
                        Ok(v) => {
                            let detail = v.get("candidates").and_then(|c| c.get(0)).unwrap_or(&v);
                            let merged = merge_detail_json(&cur, detail);
                            if tmdb_id_of(&merged) == tid && norm_kind(&merged) == kind {
                                sel.set(merged);
                            } else {
                                err_sig.set("Details do not match this title.".into());
                            }
                        }
                        Err(e) => err_sig.set(e.to_string()),
                    }
                    load_sig.set(false);
                }),
            );
        } else {
            self.detail_loading.set(false);
        }
    }
}

pub fn requests_view(tab: Signal<RequestsTab>) -> AnyView {
    let app = expect_context::<AppState>();
    let st = ReqState::new();
    let sug = suggestions::SuggestionsState::new();
    suggestions::bind_suggestions_effects(app, sug);

    Effect::new(move |_| {
        let _ = app.escape_tick.get();
        if !st.req_submitting.get_untracked() {
            st.close_detail();
        }
    });

    let list_epoch = RwSignal::new(0u64);
    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let cur_tab = tab.get();
        if cur_tab == RequestsTab::Requests {
            let _poll = app.portal_poll_tick.get();
        }
        let auth = app.auth.get();
        list_epoch.update(|e| *e = e.wrapping_add(1));
        // The native auth endpoints remain available when title requests are off.
        let accounts = cur_tab == RequestsTab::Users
            && auth.checked
            && auth.unlocked
            && auth.is_admin
            && app.is_module_compiled("requests");
        if !accounts && !requests_portal_available(app) {
            st.req_items.reset();
            st.tracking.reset();
            st.issues.reset();
            st.quota.reset();
            st.users.reset();
            st.invites.reset();
            return;
        }
        match cur_tab {
            RequestsTab::Discover => {
                st.quota_refresh.get();
                read_portal("/api/v1/requests/quota".into(), st.quota, list_epoch);
            }
            RequestsTab::Requests => {
                read_portal(
                    requests_list_endpoint(&auth).into(),
                    st.req_items,
                    list_epoch,
                );
                read_portal("/api/v1/requests/tracking".into(), st.tracking, list_epoch);
            }
            RequestsTab::Issues => {
                let url = st.issue_cursors.with(|pages| match pages.last() {
                    None => "/api/v1/issues".into(),
                    Some(c) => crate::api::fmt_pre("/api/v1/issues?cursor=", &url_encode(c)),
                });
                read_portal(url, st.issues, list_epoch);
            }
            RequestsTab::Users if accounts => {
                read_portal("/api/v1/auth/users".into(), st.users, list_epoch);
                read_portal("/api/v1/auth/invites".into(), st.invites, list_epoch);
            }
            _ => {}
        }
    });

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        st.search_epoch.update(|e| *e = e.wrapping_add(1));
        st.reset_quick_requests();
        if tab.get() != RequestsTab::Discover || !requests_portal_available(app) {
            st.discover_items.reset();
            return;
        }
        // Refresh the submitted search, not the draft currently being typed.
        let q = st.submitted_q.get();
        let kind = st.submitted_kind.get_untracked();
        if q.is_empty() {
            let url = if kind == "tv" {
                "/api/v1/discover/tv"
            } else {
                "/api/v1/discover/trending"
            };
            read_portal(url.into(), st.discover_items, st.search_epoch);
        } else {
            if kind != "tv" {
                st.read_movie_page(st.movie_page.get_untracked());
            }
            if kind != "movie" {
                let url =
                    crate::api::sbuf!("/api/v1/discover/search?q=", url_encode(&q), "&kind=tv");
                read_portal(url, st.series_items, st.search_epoch);
            }
        }
    });

    Effect::new(move |_| {
        let poll = app.portal_poll_tick.get();
        if poll == 0
            || tab.get_untracked() != RequestsTab::Discover
            || app.incognito.get_untracked()
            || !requests_portal_available(app)
        {
            return;
        }
        let cur = st.selected_item.get_untracked();
        if cur.is_null() || discover_status(&cur) == "available" {
            return;
        }
        let tid = tmdb_id_of(&cur);
        if tid <= 0 {
            return;
        }
        let kind = norm_kind(&cur);
        let id = st.detail_epoch.get_untracked();
        let epoch = st.detail_epoch;
        let sel = st.selected_item;
        spawn_req_res(
            "GET",
            crate::api::sbuf!("/api/v1/discover/", kind, "/", tid),
            None,
            Box::new(move |response| {
                if epoch.try_get_untracked() != Some(id) {
                    return;
                }
                let latest = sel.get_untracked();
                if tmdb_id_of(&latest) != tid || norm_kind(&latest) != kind {
                    return;
                }
                if let Ok(v) = response {
                    let detail = v.get("candidates").and_then(|c| c.get(0)).unwrap_or(&v);
                    let merged = merge_detail_json(&latest, detail);
                    if tmdb_id_of(&merged) == tid && norm_kind(&merged) == kind {
                        sel.set(merged);
                    }
                }
            }),
        );
    });

    // Keep the same secondary navigation on every page in a workspace.
    let subnav = if app.auth.get_untracked().is_admin {
        d::dyn_v(move || match tab.get() {
            RequestsTab::Users => super::ops::manage_nav(app),
            RequestsTab::Requests | RequestsTab::Issues => super::pipeline::activity_nav(app),
            RequestsTab::Discover => d::empty(),
        })
    } else {
        d::empty()
    };

    let page = Memo::new(move |_| {
        let current = tab.get();
        let available = match current {
            RequestsTab::Users => is_admin(app) && app.is_module_compiled("requests"),
            RequestsTab::Discover => {
                requests_portal_available(app) && !st.quota.requests_offline.get()
            }
            RequestsTab::Requests => {
                requests_portal_available(app) && !st.req_items.requests_offline.get()
            }
            RequestsTab::Issues => {
                requests_portal_available(app) && !st.issues.requests_offline.get()
            }
        };
        (current, available)
    });
    Effect::new(move |_| {
        if page.get() != (RequestsTab::Discover, true) {
            st.close_detail();
        }
    });
    let page_wrap = d::el1(
        "page-wrap",
        d::dyn_v(move || {
            let (current, available) = page.get();
            if !available {
                let mut body = Vec::new();
                if current == RequestsTab::Requests {
                    body.push(d::div_s("card-title", "Media Requests"));
                }
                body.push(unavailable(app, current));
                return d::el("card", body);
            }
            match current {
                RequestsTab::Discover => d::el1(
                    "stack discovery-workspace",
                    discover_workspace(app, st, sug),
                ),
                RequestsTab::Requests => render_requests_tab(app, st, sug),
                RequestsTab::Issues => render_issues_tab(app, st),
                RequestsTab::Users => render_users_invites_tab(app, st),
            }
        }),
    );

    // Keep filters and unfinished forms mounted. An action next to a masked name
    // is still actionable, so replace the entire working area with a safe summary.
    // The global Private mode notice and navigation stay outside this boundary.
    let masked = move || app.incognito.get() && page.get().1;
    d::el(
        "",
        vec![
            subnav,
            d::show_if(masked, move || private_overview(tab.get(), st)),
            d::hide_when(Box::new(masked), page_wrap),
            render_discover_detail_modal(app, st),
        ],
    )
}

fn private_overview(tab: RequestsTab, st: ReqState) -> AnyView {
    // Use only the current response, never a cached total or a provider error
    // which might contain a username, search term or title.
    let count = |read: PortalRead, keys: &[&str], label: &str| {
        if read.loading.get() {
            return "Loading…".to_string();
        }
        if read.error.with(Option::is_some) {
            return "Count unavailable".to_string();
        }
        read.data.with(|v| {
            if v.as_array().is_none() && !keys.iter().any(|k| v[*k].as_array().is_some()) {
                return "Count unavailable".to_string();
            }
            crate::api::sbuf!(label, arr_field(v, keys).len())
        })
    };
    let (heading, detail) = match tab {
        RequestsTab::Discover => (
            "Discover",
            "Search results and personal suggestions are hidden.".into(),
        ),
        RequestsTab::Requests => (
            "Media Requests",
            count(
                st.req_items,
                &["requests", "results", "items"],
                "Requests loaded · ",
            ),
        ),
        RequestsTab::Issues => (
            "Reported issues",
            count(st.issues, &["issues", "items"], "Reports on this page · "),
        ),
        RequestsTab::Users => (
            "Users & invites",
            count(st.users, &["users", "items"], "Accounts loaded · "),
        ),
    };
    d::el2(
        "card stack",
        d::h2_cls("workspace-title headline", vec![d::text(heading)]),
        d::div_t("field-hint", detail),
    )
}

fn direct_add_source(modules: &[Value]) -> Option<&'static str> {
    if ["media-tv", "media-movies", "media-feeds"]
        .iter()
        .any(|id| module_active_in(modules, id))
    {
        return Some("all");
    }
    [
        ("media-music", "music"),
        ("media-books", "book"),
        ("media-illustrated", "comic"),
    ]
    .into_iter()
    .find_map(|(id, kind)| module_active_in(modules, id).then_some(kind))
}

fn unavailable(app: AppState, tab: RequestsTab) -> AnyView {
    if !is_admin(app) {
        if app.auth.with(|auth| auth.requests_available == Some(false)) {
            return d::empty_state_actions(
                "Requests are off",
                "You’re signed in. Ask the server owner to turn on Requests so you can find titles and report issues.",
                vec![d::btn("btn", "Check again", || {
                    // Recheck the session, including server availability, without
                    // asking for the admin-only module list.
                    let _ = crate::api::window().location().reload();
                })],
            );
        }
        let mut body = vec![
            d::h3_t("", "Requests are unavailable".into()),
            d::p_s(
                "workspace-description",
                "Ask your server administrator to check Requests.",
            ),
        ];
        if app.modules.with(Vec::is_empty) {
            body.push(d::btn("btn", "Retry", move || app.trigger_refresh()));
        }
        return d::el("request-note", body);
    }

    let status = app.module_status("requests");
    if app.modules.with(Vec::is_empty)
        || matches!(status, ModuleStatus::Starting | ModuleStatus::Stopping)
    {
        let title = match status {
            ModuleStatus::Starting => "Starting Requests…",
            ModuleStatus::Stopping => "Stopping Requests…",
            _ => "Checking Requests status…",
        };
        return d::el2(
            "request-note",
            d::text(title),
            d::btn("btn", "Refresh", move || {
                super::settings_setup::refresh_modules(app)
            }),
        );
    }
    let blocked = app.modules.with(|modules| {
        modules.iter().any(|m| {
            s_field(m, &["id", "name"]).eq_ignore_ascii_case("requests")
                && m.get("dependency_satisfied").and_then(Value::as_bool) == Some(false)
        })
    });
    let (title, detail) = match status {
        ModuleStatus::NotCompiled => (
            "This build doesn’t include Requests",
            if tab == RequestsTab::Users {
                "Install a Monarr build with Requests to manage accounts and invitations."
            } else {
                "Install a Monarr build with Requests to request titles and report issues."
            },
        ),
        _ if blocked => (
            "Requests setup is blocked",
            "Open setup to see which modules to enable first.",
        ),
        ModuleStatus::Disabled => (
            "Requests module is disabled",
            "Enable Requests to let people find and request titles and report issues.",
        ),
        ModuleStatus::Failed => (
            "Requests couldn’t start",
            "Check the error in setup before trying again.",
        ),
        _ => (
            "Requests are unavailable",
            "Check the module status in setup.",
        ),
    };
    let mut body = vec![
        d::h3_t("", title.into()),
        d::p_s("workspace-description", detail),
    ];
    let mut actions = Vec::new();
    if status != ModuleStatus::NotCompiled {
        actions.push(d::btn("btn primary", "Open Requests setup", move || {
            app.open_modules("requests")
        }));
    }
    if tab == RequestsTab::Discover && !app.status.with(super::settings_setup::runtime_locked) {
        if let Some(source) = app.modules.with(|modules| direct_add_source(modules)) {
            let label = if source == "all" {
                "Find & Add"
            } else {
                "Add to library manually"
            };
            actions.push(d::btn("btn", label, move || {
                app.find_add_open.set(Some(FindAddTarget {
                    query: String::new(),
                    source,
                }));
            }));
        }
    }
    if !actions.is_empty() {
        body.push(d::el("flex wrap g-6", actions));
    }
    d::el("request-note", body)
}

fn standard_requests_disabled(q: &Value) -> bool {
    // The admin-token quota can omit permission flags entirely.
    q.get("can_request").and_then(Value::as_bool) == Some(false)
}

fn quota_text(q: &Value) -> String {
    if browse_only(q) {
        return "Browse only. Ask the server owner for permission to request titles.".into();
    }
    let remaining = |keys: &[&str], limit: &str, used: &str| {
        if let Some(n) = keys
            .iter()
            .find_map(|key| q.get(*key).and_then(Value::as_u64))
        {
            return crate::api::fmt_suf(&n, " left");
        }
        match q.get(limit) {
            Some(Value::Null) => "unlimited".to_string(),
            Some(cap) => match (cap.as_u64(), q.get(used).and_then(Value::as_u64)) {
                (Some(cap), Some(n)) => crate::api::fmt_suf(&cap.saturating_sub(n), " left"),
                _ => "unknown".to_string(),
            },
            None => "unknown".to_string(),
        }
    };
    let movies = remaining(
        &["movie_remaining", "movies_remaining"],
        "movie_limit",
        "movie_used",
    );
    let series = remaining(&["tv_remaining"], "tv_limit", "tv_used");
    let unlimited = b_field(q, &["unlimited"]) || (movies == "unlimited" && series == "unlimited");
    match (standard_requests_disabled(q), unlimited) {
        (true, true) => "4K requests only · No limit".into(),
        (false, true) => "Unlimited requests".into(),
        (_, false) => crate::api::sbuf!("Movies ", movies, " · TV series ", series),
    }
}

fn discover_workspace(app: AppState, st: ReqState, sug: suggestions::SuggestionsState) -> AnyView {
    let mut heading_items = vec![d::el(
        "",
        vec![
            d::h2_cls(
                "workspace-title headline",
                vec![d::text("Discover movies and series")],
            ),
            d::dyn_v(move || {
                let description = st.quota.data.with(|q| {
                    let admin = is_admin(app);
                    match (
                        admin || b_field(q, &["can_request"]),
                        admin || b_field(q, &["can_request_4k"]),
                    ) {
                        (true, true) => "Open a title to choose seasons or 4K. Approved requests may download automatically.",
                        (true, false) => "Open a series to choose seasons. Approved requests may download automatically.",
                        (false, true) => "Open a title and select 4K to request it. Approved requests may download automatically.",
                        (false, false) => "Open a title to see its details and availability.",
                    }
                });
                d::p_s("workspace-description", description)
            }),
        ],
    )];
    if is_admin(app) {
        heading_items.push(d::el2(
            "flex wrap g-6",
            crate::shell::tools::button("requests", "Watchlist and requests"),
            d::btn("btn", "Add directly to library", move || {
                app.open_find_add(st.discover_q.get_untracked().trim());
            }),
        ));
    }
    let heading = d::el("workspace-heading", heading_items);
    let search = d::el_role(
        "portal-search-bar",
        "search",
        "Find a title".into(),
        false,
        vec![
            d::input_aria(
                "search",
                "portal-search-input",
                "Search by title or movie studio",
                "Search by title or movie studio",
                st.discover_q,
                Some(Box::new(move || st.run_discover(app))),
            ),
            d::select_static(
                "",
                "Media type",
                st.discover_kind,
                &[
                    ("all", "All titles"),
                    ("movie", "Movies"),
                    ("tv", "TV series"),
                ],
            ),
            d::btn("btn primary", "Search", move || st.run_discover(app)),
        ],
    );
    let quota = d::dyn_v(move || {
        d::p_t(
            "request-quota",
            if st.quota.loading.get() {
                "Checking request limits…".into()
            } else if st.quota.error.get().is_some() {
                "Request limits unavailable".into()
            } else {
                st.quota.data.with(quota_text)
            },
        )
    });
    let panel = suggestions::render_suggestions_panel(
        app,
        sug,
        std::sync::Arc::new(move |it| st.open_discover_detail(it)),
    );
    let grid = d::dyn_v(move || {
        let q = st.submitted_q.get();
        let kind = st.submitted_kind.get_untracked();
        let mut sections = Vec::new();
        if q.is_empty() {
            let tv = kind == "tv";
            sections.push(discover_results(
                app,
                st,
                st.discover_items,
                if tv { "tv" } else { "movie" },
                &q,
            ));
        } else {
            sections.push(d::el(
                "workspace-heading request-results",
                vec![
                    d::h3_t(
                        "sensitive-text",
                        crate::api::fmt_wrap("Results for “", &q, "”"),
                    ),
                    d::btn("btn", "Clear search", move || {
                        st.discover_q.set(String::new());
                        st.run_discover(app);
                    }),
                ],
            ));
            for (source, read) in [("movie", st.discover_items), ("tv", st.series_items)] {
                if kind == "all" || source == kind {
                    sections.push(discover_results(app, st, read, source, &q));
                }
            }
        }
        d::el("stack", sections)
    });
    d::el(
        "request-discovery",
        vec![
            d::el("card request-search", vec![heading, search, quota]),
            grid,
            panel,
        ],
    )
}

// The API searches one type at a time. Keep successful results usable when
// the other source is unavailable, and never treat a failure as an empty list.
fn discover_results(
    app: AppState,
    st: ReqState,
    read: PortalRead,
    kind: &'static str,
    q: &str,
) -> AnyView {
    let trending = q.is_empty();
    let label = match (kind, trending) {
        ("tv", true) => "Explore TV series",
        ("tv", false) => "TV series",
        (_, true) => "Trending movies",
        _ => "Movies",
    };
    let results = d::dyn_v(move || {
        let value = match portal_response(
            app,
            read,
            if trending {
                "Loading titles…"
            } else {
                "Searching…"
            },
        ) {
            Ok(value) => value,
            Err(view) => return view,
        };
        let missing_movie_search =
            kind == "movie" && value.get("tmdb_configured").and_then(Value::as_bool) == Some(false);
        let studio = s_field(&value, &["studio"]).to_string();
        let page = i_field(&value, &["page"]).max(1);
        let pages = i_field(&value, &["total_pages"]);
        let mut list = extract_discover_arr(value);
        if trending {
            // The server checks the shared queue. Older feeds can still contain
            // tracked rows, especially during upgrades. Keep direct search intact.
            list.retain(|row| {
                let row_kind = s_field(row, &["media_type", "kind"]);
                let status = s_field(
                    row,
                    &["monarr_status", "availability_status", "availability"],
                );
                (row_kind.is_empty() || norm_kind(row) == kind)
                    && matches!(status, "" | "not_requested")
                    && ![
                        "queued_hd",
                        "queued_4k",
                        "has_request",
                        "in_library",
                        "available_on_plex",
                    ]
                    .iter()
                    .any(|key| b_field(row, &[*key]))
            });
        }
        if list.is_empty() && studio.is_empty() {
            if missing_movie_search {
                if is_admin(app) {
                    return d::el2(
                        "request-note",
                        d::p_t(
                            "workspace-description",
                            "Movie search needs a TMDB API key.".into(),
                        ),
                        d::btn("btn", "Set up movie search", move || {
                            super::settings::open_vault(app, "media.tmdb_api_key")
                        }),
                    );
                }
                return d::p_t(
                    "workspace-description",
                    "Movie search is unavailable. Ask your server administrator to set it up."
                        .into(),
                );
            }
            return d::p_t(
                "workspace-description",
                if trending {
                    "No new titles right now. Search above to check availability."
                } else {
                    "No matches. Try another title or check the spelling."
                }
                .into(),
            );
        }
        let grid = |rows: Vec<Value>| {
            let cards = rows
                .into_iter()
                .map(|it| discover_card(app, st, it, kind))
                .collect();
            d::el("poster-grid", cards)
        };
        if studio.is_empty() {
            return grid(list);
        }
        let mut header = vec![d::h3_t("", crate::api::fmt_suf(&studio, " movies"))];
        if pages > 1 {
            header.push(d::el(
                "flex wrap",
                vec![
                    d::btn_dis("btn", "Previous".into(), page <= 1, move || {
                        st.read_movie_page(page - 1)
                    }),
                    d::span_t(
                        "field-hint",
                        crate::api::sbuf!("Page ", page, " of ", pages),
                    ),
                    d::btn_dis("btn", "Next".into(), page >= pages, move || {
                        st.read_movie_page(page + 1)
                    }),
                ],
            ));
        }
        let (films, titles): (Vec<_>, Vec<_>) = list
            .into_iter()
            .partition(|it| b_field(it, &["studio_match"]));
        let mut groups = vec![d::el("workspace-heading", header), grid(films)];
        if !titles.is_empty() {
            groups.push(d::h3_t("", "Movie title matches".into()));
            groups.push(grid(titles));
        }
        d::el("stack", groups)
    });
    let heading = d::dyn_v(move || {
        if read.data.with(|v| s_field(v, &["studio"]).is_empty()) {
            d::h3_t("", label.into())
        } else {
            d::empty()
        }
    });
    d::el("stack request-results", vec![heading, results])
}

fn discover_status(it: &Value) -> String {
    let status = s_field(
        it,
        &[
            "monarr_status",
            "availability_status",
            "availability",
            "request_status",
        ],
    )
    .trim()
    .to_ascii_lowercase();
    if !matches!(
        status.as_str(),
        "" | "not_requested" | "declined" | "failed"
    ) {
        return status;
    }
    // Legacy responses can have flags without a matching status string.
    if b_field(it, &["in_library"]) || b_field(it, &["available_on_plex"]) {
        "available".into()
    } else if ["queued_hd", "queued_4k", "has_request"]
        .iter()
        .any(|key| b_field(it, &[*key]))
    {
        "processing".into()
    } else if status.is_empty() {
        "not_requested".into()
    } else {
        status
    }
}

fn can_quick_request(status: &str) -> bool {
    matches!(status, "not_requested" | "declined" | "failed")
}

fn discover_card(app: AppState, st: ReqState, mut it: Value, source: &'static str) -> AnyView {
    if s_field(&it, &["media_type", "kind"]).is_empty() {
        insert_nonempty_str(&mut it, "kind", source);
    }
    let title = s_field(&it, &["title", "name"]).to_string();
    let kind = norm_kind(&it);
    let media = if kind == "tv" { "TV series" } else { "Movie" };
    let year = extract_year(&it);
    let language = d::original_language(&it);
    // The section heading already gives the type. Keep the date and language
    // together on narrow cards and include the type in the accessible name.
    let (context, name) = if language.is_empty() {
        let context = if year > 0 {
            crate::api::sbuf!(media, " · ", year)
        } else {
            media.to_owned()
        };
        let name = crate::api::sbuf!(title, ", ", context);
        (context, name)
    } else {
        let date = if year > 0 {
            crate::api::fmt_suf(&year, " · ")
        } else {
            String::new()
        };
        let name = crate::api::sbuf!(
            title,
            ", ",
            media,
            ", ",
            date,
            "original language ",
            language
        );
        (crate::api::fmt_pre(&date, &language), name)
    };
    let poster = tmdb_img(s_field(&it, &["poster_url", "poster_path"]), "w342");
    let art = if poster.is_empty() {
        d::div_t("poster-fallback", "No artwork".into())
    } else {
        d::img("", poster, String::new(), true)
    };
    let status = discover_status(&it);
    let label = if status == "not_requested" {
        ""
    } else {
        modal_status_label(&status)
    };
    let key = request_key(&it).filter(|_| !title.trim().is_empty() && can_quick_request(&status));
    let incog = app.incognito.get();
    let row = StoredValue::new(it);
    let (title, context, art) = if incog {
        ("Hidden title".into(), String::new(), d::empty())
    } else {
        (title, context, art)
    };
    let mut meta = vec![
        d::div_t("poster-title", title),
        d::div_t("poster-sub", context),
    ];
    if !label.is_empty() {
        meta.push(d::div_t(
            "discover-status",
            crate::api::fmt_pre("● ", label),
        ));
    }
    let details = d::btn_kids(
        "poster-details",
        String::new(),
        if incog {
            if label.is_empty() {
                "Open title details".to_string()
            } else {
                crate::api::fmt_pre("Open title details · ", label)
            }
        } else {
            crate::api::sbuf!(name, " ", label)
        },
        Box::new(move || {
            if incog {
                app.toast(
                    "info",
                    "Turn off Private mode to review or request this title.",
                )
            } else {
                st.open_discover_detail(row.get_value())
            }
        }),
        vec![d::el("poster-art", vec![art]), d::el("poster-meta", meta)],
    );
    let mut children = vec![details];
    if let Some(key) = key.filter(|_| !incog) {
        let idle = if kind == "tv" {
            "Request all seasons"
        } else {
            "Request"
        };
        // The quota above the grid explains unavailable actions once for all posters.
        let action = Memo::new(move |_| match st.quick_status(key) {
            Some(QuickRequest::Submitting) => Some(("Requesting…", true)),
            Some(QuickRequest::Submitted) => Some(("Requested", true)),
            None if request_limit(app, st, kind, false).is_none() => Some((idle, false)),
            None => None,
        });
        children.push(d::dyn_v(move || {
            let Some((text, disabled)) = action.get() else {
                return d::empty();
            };
            let incog = app.incognito.get();
            d::btn_aria(
                "btn poster-request",
                text.into(),
                if incog {
                    text.to_string()
                } else {
                    crate::api::sbuf!(text, " · ", name)
                },
                String::new(),
                disabled,
                move || {
                    if matches!(action.get_untracked(), Some((_, false)))
                        && st.selected_item.with_untracked(Value::is_null)
                    {
                        row.with_value(|it| submit_quick_request(app, st, key, it));
                    }
                },
            )
        }));
    }
    d::el("poster-card", children)
}

fn submit_quick_request(app: AppState, st: ReqState, key: RequestKey, it: &Value) {
    if app.incognito.get_untracked() {
        return;
    }
    let body = match build_request_payload(it, false, "") {
        Ok(body) => body,
        Err(msg) => return app.toast("danger", msg),
    };
    let title = s_field(it, &["title", "name"]).to_string();
    st.quick_requests.update(|requests| {
        requests.push((key, QuickRequest::Submitting));
    });
    spawn_req_res(
        "POST",
        "/api/v1/request".into(),
        Some(body),
        Box::new(move |result| {
            let _ = st.quick_requests.try_update(|requests| {
                requests.retain(|(id, _)| *id != key);
                if result.is_ok() {
                    requests.push((key, QuickRequest::Submitted));
                }
            });
            match result {
                Ok(response) => {
                    app.toast(
                        "ok",
                        crate::api::sbuf!(title, " · ", request_outcome(&response)),
                    );
                    // Refresh quota without replacing the grid or losing loaded pages.
                    let _ = st.quota_refresh.try_set(());
                }
                Err(err) => app.toast("danger", crate::api::sbuf!(title, " · ", err)),
            }
        }),
    );
}

#[derive(Clone, Copy)]
struct RequestPages {
    query: RwSignal<String>,
    page: RwSignal<usize>,
}

impl RequestPages {
    fn new(query: RwSignal<String>) -> Self {
        let page = RwSignal::new(0);
        Effect::new(move |_| {
            let _ = query.get();
            page.set(0);
        });
        Self { query, page }
    }

    fn input(self, label: &'static str) -> AnyView {
        d::input_aria("search", "input-sm", label, label, self.query, None)
    }

    fn filter(self, mut rows: Vec<Value>) -> (Vec<Value>, AnyView) {
        let query = self.query.get().trim().to_lowercase();
        if !query.is_empty() {
            rows.retain(|r| {
                [
                    "title",
                    "kind",
                    "source",
                    "stage",
                    "status",
                    "media_status",
                    "requested_by",
                ]
                .iter()
                .any(|key| s_field(r, &[*key]).to_lowercase().contains(&query))
            });
        }
        let count = rows.len();
        let page = self.page.get().min(count.saturating_sub(1) / 20);
        if count == 0 {
            return (
                Vec::new(),
                d::el_role(
                    "field-hint",
                    "status",
                    String::new(),
                    false,
                    vec![d::text("No matches. Change or clear the filter.")],
                ),
            );
        }
        if count <= 20 {
            return (rows, d::empty());
        }
        let start = page * 20;
        let end = count.min(start + 20);
        let label = crate::api::sbuf!(start + 1, "–", end, " of ", count);
        let controls = d::el(
            "flex wrap",
            vec![
                d::btn_boxed(
                    "btn xs",
                    "Previous".into(),
                    page == 0,
                    Box::new(move || self.page.set(page.saturating_sub(1))),
                ),
                d::span_t("field-hint", label),
                d::btn_boxed(
                    "btn xs",
                    "Next".into(),
                    end >= count,
                    Box::new(move || self.page.set(page + 1)),
                ),
            ],
        );
        (rows.drain(start..end).collect(), controls)
    }
}

fn tracking_next(row: &Value, admin: bool) -> &str {
    let next = s_field(row, &["next"]);
    match s_field(row, &["stage"]) {
        "Action needed" if !admin => "The server administrator needs to review this download.",
        "Action needed" => "Review the held or stalled transfer in Activity.",
        "Available" if b_field(row, &["available_on_plex"]) => "Open Plex to watch this title.",
        "Available" if !admin => "Look for this title in your media player.",
        _ => next,
    }
}

fn tracking_next_for(row: &Value, admin: bool, allow_playback: bool) -> &'static str {
    match s_field(row, &["stage"]) {
        "Available" | "Partially available"
            if !admin
                && allow_playback
                && !s_field(row, &["catalog_item_id", "media_file_id"])
                    .trim()
                    .is_empty() =>
        {
            if is_readable_portal_kind(row) {
                "Ready to read right here in Monarr."
            } else {
                "Ready to watch right here in Monarr."
            }
        }
        _ => "",
    }
}

fn tracking_panel(app: AppState, st: ReqState, query: RwSignal<String>) -> AnyView {
    let pages = RequestPages::new(query);
    let item = d::sig_null();
    let open = d::sig_bool(false);
    Effect::new(move |_| {
        if app.incognito.get() {
            open.set(false);
            item.set(Value::Null);
        }
    });
    d::el(
        "card stack",
        vec![
            d::div_t("card-title", "Shared tracking".into()),
            d::p_t(
                "field-hint",
                "See what’s being added to the library, including titles added without a request."
                    .into(),
            ),
            d::dyn_v(move || {
                if !requests_portal_available(app) {
                    return d::empty();
                }
                let response = match portal_response(app, st.tracking, "Checking shared tracking…")
                {
                    Ok(value) => value,
                    Err(view) => return view,
                };
                let (rows, controls) = pages.filter(arr_field(&response, &["items"]).to_vec());
                if rows.is_empty() {
                    return controls;
                }
                let table = rows
                    .into_iter()
                    .map(|r| {
                        let year = i_field(&r, &["year"]);
                        let mut title = s_field(&r, &["title"]).to_string();
                        if year > 0 {
                            title.push_str(&crate::api::fmt_wrap(" (", &year, ")"));
                        }
                        let mut source = s_field(&r, &["source"]).to_string();
                        if b_field(&r, &["has_request"]) && source != "Request" {
                            source.push_str(" + request");
                        }
                        let stage = s_field(&r, &["stage"]).to_string();
                        let allow_play = can_play_portal(app);
                        let play_act = portal_media_action(allow_play, &r, "");
                        let next_hint = tracking_next_for(&r, is_admin(app), allow_play);
                        let next = if next_hint.is_empty() {
                            tracking_next(&r, is_admin(app)).to_string()
                        } else {
                            next_hint.to_string()
                        };
                        let kind = norm_kind(&r);
                        let mut cell_btns = Vec::new();
                        if let Some(act) = play_act {
                            cell_btns.push(render_portal_media_btn("btn xs primary", act));
                        }
                        cell_btns.push(d::btn("btn xs", "Details", move || {
                            item.set(r.clone());
                            open.set(true);
                        }));
                        d::tr_cells(vec![
                            d::td_t("sensitive-text", title),
                            d::td_t("", kind.into()),
                            d::td_t("", source),
                            d::td_t("", stage),
                            d::td_t("", next),
                            d::td_v("", d::el("flex wrap g-6", cell_btns)),
                        ])
                    })
                    .collect();
                d::el(
                    "stack",
                    vec![
                        controls,
                        d::table_wrap(
                            &["Title", "Type", "Source", "Stage", "Next step", "Details"],
                            "tracking-table",
                            table,
                        ),
                    ],
                )
            }),
            d::modal_narrow(open, "Tracking details", move || {
                let r = item.get_untracked();
                let mut lines = Vec::new();
                for (field, label) in [
                    ("title", "Title"),
                    ("source", "Source"),
                    ("stage", "Stage"),
                    ("date", "Release reference"),
                ] {
                    let text = s_field(&r, &[field]);
                    if !text.is_empty() {
                        lines.push(d::div_t(
                            "sensitive-text",
                            crate::api::sbuf!(label, " · ", text),
                        ));
                    }
                }
                let allow_play = can_play_portal(app);
                let next_hint = tracking_next_for(&r, is_admin(app), allow_play);
                lines.push(d::p_t(
                    "",
                    if next_hint.is_empty() {
                        tracking_next(&r, is_admin(app)).into()
                    } else {
                        next_hint.into()
                    },
                ));
                if let Some(act) = portal_media_action(allow_play, &r, "") {
                    lines.push(d::el1("flex", render_portal_media_btn("btn primary", act)));
                }
                if is_admin(app) && s_field(&r, &["stage"]) == "Action needed" {
                    lines.push(d::btn("btn primary", "Open transfers", move || {
                        open.set(false);
                        app.navigate(Route::Pipeline(crate::state::PipelineTab::Transfers));
                    }));
                }
                lines.push(d::div_t("field-hint", if b_field(&r,&["has_request"]) {
                "Includes a formal request. Removing a request does not stop catalog monitoring.".into()
            } else {
                "Tracked outside the request flow. There is no request to remove.".into()
            }));
                d::el("stack", lines)
            }),
        ],
    )
}

fn render_requests_tab(app: AppState, st: ReqState, sug: suggestions::SuggestionsState) -> AnyView {
    let has_requests = move || {
        st.req_items
            .data
            .with(|v| !arr_field(v, &["requests", "results", "items"]).is_empty())
    };
    let has_tracking = move || {
        st.tracking
            .data
            .with(|v| !arr_field(v, &["items"]).is_empty())
    };
    let sync_btn = d::show_if_boxed(
        Box::new(move || is_admin(app) && requests_portal_available(app) && has_requests()),
        Box::new(move || {
            d::btn_busy_lbl(
                "btn sm",
                "Refresh availability",
                "Syncing...",
                Box::new(move || st.sync_busy.get()),
                Box::new(move || {
                    run_bool_toast_api(
                        app,
                        st.sync_busy,
                        "POST",
                        "/api/v1/requests/sync-availability".to_string(),
                        json!({}),
                        "Synced availability",
                    );
                }),
            )
        }),
    );
    let escrow_btn = d::show_if_boxed(
        Box::new(move || is_admin(app) && app.module_active("swarm")),
        Box::new(move || {
            d::btn("btn sm", "Open Mycelium bounties", move || {
                app.navigate(Route::Pipeline(crate::state::PipelineTab::Swarm));
                let _ = crate::api::window().location().set_hash("bounties");
            })
        }),
    );

    // Consume the handoff once. Titles never go into history or persistent storage.
    let query = RwSignal::new(app.request_filter.get_untracked());
    app.request_filter.set(String::new());
    let pages = RequestPages::new(query);
    let filter = d::el(
        "request-filter",
        vec![
            pages.input("Filter requests and shared tracking"),
            d::show_if(
                move || !query.get().is_empty(),
                move || d::btn("btn", "Clear filter", move || query.set(String::new())),
            ),
        ],
    );
    let remove_open = d::sig_bool(false);
    let remove_target = RwSignal::new((String::new(), String::new()));
    let decline_open = d::sig_bool(false);
    let decline_target = RwSignal::new((String::new(), String::new()));
    let decline_reason = d::sig_str("");
    // Retire confirmations on a privacy change. A hidden dialog must not
    // capture the keyboard or resume with an old target after Show info.
    Effect::new(move |_| {
        if app.incognito.get() {
            remove_open.set(false);
            decline_open.set(false);
            remove_target.set(Default::default());
            decline_target.set(Default::default());
            decline_reason.set(String::new());
        }
    });
    let requests = d::el(
        "card stack",
        vec![
            d::el(
                "card-head",
                vec![
                    d::div_t("card-title", "Media Requests".to_string()),
                    d::el("flex wrap", vec![escrow_btn, sync_btn]),
                ],
            ),
            d::show_if(has_requests, || {
                d::div_s("field-hint","Approved titles may still be downloading. Look for Available to start watching.")
            }),
            d::dyn_v_boxed(Box::new(move || {
                let response = match portal_response(app, st.req_items, "Loading requests…") {
                    Ok(value) => value,
                    Err(view) => return view,
                };
                let list = arr_field(&response, &["requests", "results", "items"]).to_vec();
                if list.is_empty() {
                    let viewer = st.quota.data.with(|quota| {
                        if quota.is_null() {
                            app.auth.with(|auth| auth.requests_browse_only)
                        } else {
                            browse_only(quota)
                        }
                    });
                    let (hint, action) = if viewer {
                        ("You can browse titles. Ask the server owner for permission to request them.", "Browse titles")
                    } else {
                        (
                            "Search for a movie or series. Its request status will appear here.",
                            "Find a title",
                        )
                    };
                    return d::el(
                        "request-note",
                        vec![
                            d::strong_t("No requests yet".into()),
                            d::div_s("field-hint", hint),
                            d::btn("btn primary", action, move || {
                                app.navigate(Route::Requests(RequestsTab::Discover))
                            }),
                        ],
                    );
                }
                let (list, controls) = pages.filter(list);
                if list.is_empty() {
                    return controls;
                }
                let rows = list
                    .into_iter()
                    .map(|r| {
                        let id = s_field(&r, &["id"]).to_string();
                        let title = s_field(&r, &["title"]).to_string();
                        let mut kind = match s_field(&r, &["kind", "media_type"]) {
                            "tv" => "Series",
                            "movie" => "Movie",
                            other => other,
                        }
                        .to_string();
                        if b_field(&r, &["is_4k"]) {
                            kind.push_str(" · 4K");
                        }
                        let user = s_field(&r, &["requested_by", "username"]).to_string();
                        let status = s_field(&r, &["status"]).to_string();
                        let reason = s_field(&r, &["declined_reason"]).to_string();
                        let owned = app.auth.with(|auth| owns_request(auth, &r));
                        let updated_at = s_field(&r, &["updated_at"]).to_string();
                        let st_lc = status.to_ascii_lowercase();
                        let (decision, availability) =
                            request_progress(&status, s_field(&r, &["media_status"]));
                        let mut progress =
                            vec![d::status_badge(request_status_tone(&status), decision)];
                        if let Some(label) = availability {
                            progress.push(d::div_t("field-hint", label));
                        }
                        let id_sv = StoredValue::new(id);
                        let title_sv = StoredValue::new(title.clone());
                        let updated_at_sv = StoredValue::new(updated_at);
                        let row_sv = StoredValue::new(r.clone());

                        let mut title_cell = vec![d::span_t("sensitive-text", title)];
                        if !reason.is_empty() {
                            title_cell.push(d::div_t("field-hint sensitive-text", reason));
                        }

                        let actions = d::dyn_v_boxed(Box::new(move || {
                            let mut btns = Vec::new();
                            let allow_play = can_play_portal(app);
                            if allow_play {
                                let play_act = row_sv.with_value(|row| {
                                    let fallback_cid = if s_field(row, &["catalog_item_id"])
                                        .trim()
                                        .is_empty()
                                    {
                                        let rk = norm_kind(row);
                                        let rtitle =
                                            s_field(row, &["title"]).trim().to_ascii_lowercase();
                                        let rtmdb = tmdb_id_of(row);
                                        st.tracking.data.with(|tr| {
                                            arr_field(tr, &["items"])
                                                .iter()
                                                .find(|ti| {
                                                    norm_kind(ti) == rk
                                                        && ((rtmdb > 0 && tmdb_id_of(ti) == rtmdb)
                                                            || (!rtitle.is_empty()
                                                                && s_field(ti, &["title"])
                                                                    .trim()
                                                                    .to_ascii_lowercase()
                                                                    == rtitle))
                                                })
                                                .map(|ti| {
                                                    s_field(ti, &["catalog_item_id"]).to_string()
                                                })
                                                .unwrap_or_default()
                                        })
                                    } else {
                                        String::new()
                                    };
                                    portal_media_action(allow_play, row, &fallback_cid)
                                });
                                if let Some(act) = play_act {
                                    btns.push(render_portal_media_btn("btn xs primary", act));
                                }
                            }
                            // The service only allows moderation while a request is pending.
                            if can_manage(app) && st_lc == "pending" {
                                btns.push(id_busy_btn(
                                    "btn xs primary",
                                    "Approve",
                                    "...",
                                    st.req_busy_id,
                                    id_sv,
                                    Box::new(move || {
                                        let i = id_sv.get_value();
                                        let rev = updated_at_sv.get_value();
                                        let body = if rev.is_empty() {
                                            json!({})
                                        } else {
                                            json!({ "expected_revision": rev })
                                        };
                                        run_id_toast_api(
                                            app,
                                            st.req_busy_id,
                                            i.clone(),
                                            "POST",
                                            crate::api::fmt_wrap(
                                                "/api/v1/request/",
                                                &(url_encode(&i)),
                                                "/approve",
                                            ),
                                            body,
                                            "Request approved",
                                        );
                                    }),
                                ));
                                btns.push(id_busy_btn(
                                    "btn xs warning",
                                    "Decline",
                                    "Decline",
                                    st.req_busy_id,
                                    id_sv,
                                    Box::new(move || {
                                        decline_target
                                            .set((id_sv.get_value(), title_sv.get_value()));
                                        decline_reason.set(String::new());
                                        decline_open.set(true);
                                    }),
                                ));
                            }
                            if owned {
                                btns.push(suggestions::render_watched_action(
                                    app,
                                    sug,
                                    id_sv,
                                    title_sv,
                                    st_lc.clone(),
                                ));
                            }
                            if can_manage(app) || st_lc == "pending" {
                                btns.push(id_busy_btn(
                                    "btn xs",
                                    "Remove request",
                                    "Remove",
                                    st.req_busy_id,
                                    id_sv,
                                    Box::new(move || {
                                        remove_target
                                            .set((id_sv.get_value(), title_sv.get_value()));
                                        remove_open.set(true);
                                    }),
                                ));
                            }
                            d::el("flex wrap", btns)
                        }));

                        d::tr_cells(vec![
                            d::td_ex("", String::new(), title_cell),
                            d::td_v("", d::span_t("badge", kind)),
                            d::td_t("sensitive-text", user),
                            d::td_ex("request-progress", String::new(), progress),
                            d::td_v("", actions),
                        ])
                    })
                    .collect();
                d::el(
                    "stack",
                    vec![
                        controls,
                        d::table_wrap(
                            &["Title", "Kind", "Requester", "Progress", "Actions"],
                            "formal-table",
                            rows,
                        ),
                    ],
                )
            })),
        ],
    );
    let confirm = d::modal_narrow(remove_open, "Remove this request?", move || {
        let (id, title) = remove_target.get_untracked();
        d::el("stack", vec![
            d::h3_t("sensitive-text", title),
            d::p_t("field-hint", "The request will disappear from this list. Existing files and library monitoring will stay in place.".into()),
            d::el("flex wrap", vec![
                d::btn("btn", "Cancel", move || remove_open.set(false)),
                d::btn("btn danger", "Remove request", move || {
                    if !remove_open.get_untracked() || id.is_empty() { return; }
                    remove_open.set(false);
                    run_id_toast_api(
                        app, st.req_busy_id, id.clone(), "DELETE",
                        crate::api::fmt_pre("/api/v1/request/", &url_encode(&id)),
                        Value::Null, "Request removed",
                    );
                }),
            ]),
        ])
    });
    let decline_modal = d::modal_narrow(decline_open, "Decline this request?", move || {
        let (id, title) = decline_target.get_untracked();
        d::el(
            "stack",
            vec![
                d::h3_t("sensitive-text", title),
                d::p_t(
                    "field-hint",
                    "The reason may appear in notifications. Leave out private details.".into(),
                ),
                d::field_input_ty(
                    "Reason (optional)",
                    "text",
                    "e.g. Unavailable or duplicate request",
                    decline_reason,
                ),
                d::el(
                    "flex wrap",
                    vec![
                        d::btn("btn", "Cancel", move || decline_open.set(false)),
                        d::btn("btn warning", "Decline request", move || {
                            if !decline_open.get_untracked() || id.is_empty() {
                                return;
                            }
                            let reason = decline_reason.get_untracked().trim().to_string();
                            let body = if reason.is_empty() {
                                json!({})
                            } else {
                                json!({ "reason": reason })
                            };
                            decline_open.set(false);
                            decline_reason.set(String::new());
                            run_id_toast_api(
                                app,
                                st.req_busy_id,
                                id.clone(),
                                "POST",
                                crate::api::fmt_wrap(
                                    "/api/v1/request/",
                                    &url_encode(&id),
                                    "/decline",
                                ),
                                body,
                                "Request declined",
                            );
                        }),
                    ],
                ),
            ],
        )
    });
    d::el(
        "stack request-tracker",
        vec![
            view!{<div hidden=move || !has_requests() && !has_tracking() && query.with(String::is_empty)>{filter}</div>}.into_any(),
            requests,
            d::show_if(move||has_tracking() || st.tracking.error.with(Option::is_some), move ||tracking_panel(app,st,query)),
            confirm,
            decline_modal,
        ],
    )
}

fn render_issues_tab(app: AppState, st: ReqState) -> AnyView {
    let validate = d::sig_bool(false);
    let report_card = d::el(
        "card",
        vec![
            d::div_s("card-title","Report a playback or subtitle issue"),
            d::div_s("field-hint","Tell the server team which movie or episode is affected and where the problem starts."),
            d::labelled_control("Movie or episode",d::input_aria(
                "text","sensitive-text","Title, season and episode","Movie or episode",st.issue_title,None,
            )),
            d::labelled_control("What went wrong?",view! {
                <textarea rows="3" class="sensitive-text" placeholder="For example, the sound cuts out at 12:30."
                    prop:value=move || st.issue_msg.get()
                    on:input=move |ev| st.issue_msg.set(event_target_value(&ev))
                ></textarea>
            }.into_any()),
            d::show_if(
                move || {
                    validate.get()
                        && (st.issue_title.get().trim().is_empty()
                            || st.issue_msg.get().trim().is_empty())
                },
                || {
                    d::el_role(
                        "field-hint",
                        "alert",
                        String::new(),
                        false,
                        vec![d::text("Enter the title and describe what went wrong.")],
                    )
                },
            ),
            d::btn_busy_dis(
                "btn primary",
                "Send report",
                "Submitting...",
                Box::new(move || st.issue_submitting.get()),
                Box::new(move || !requests_portal_available(app) || st.issue_submitting.get()),
                Box::new(move || {
                    if app.incognito.get_untracked() || st.issue_submitting.get_untracked() {
                        return;
                    }
                    let t = st.issue_title.get_untracked();
                    let m = st.issue_msg.get_untracked();
                    if t.trim().is_empty() || m.trim().is_empty() {
                        validate.set(true);
                        return;
                    }
                    validate.set(false);
                    st.issue_submitting.set(true);
                    run_api(
                        "POST",
                        "/api/v1/issues".to_string(),
                        json!({ "title": t.trim(), "message": m.trim() }),
                        Box::new(move |_| {
                            // Preserve edits made while the previous report was in flight.
                            if st.issue_title.try_get_untracked()==Some(t) && st.issue_msg.try_get_untracked()==Some(m) {
                                let _ = st.issue_title.try_set(String::new());
                                let _ = st.issue_msg.try_set(String::new());
                            }
                            let _ = st.issue_cursors.try_set(Vec::new());
                            app.toast("ok", "Report sent. Follow its status in Reported issues.");
                            app.trigger_refresh();
                        }),
                        Box::new(move |e| app.toast("danger", e)),
                        Some(Box::new(move || {
                            let _ = st.issue_submitting.try_set(false);
                        })),
                    );
                }),
            ),
        ],
    );

    let list_card = d::el(
        "card",
        vec![
            d::div_t("card-title", "Reported issues".to_string()),
            d::dyn_v_boxed(Box::new(move || {
                let response = match portal_response(app, st.issues, "Loading issues…") {
                    Ok(value) => value,
                    Err(view) => return view,
                };
                let list = arr_field(&response, &["issues", "items"]).to_vec();
                let mut rows = Vec::new();
                if !st.issue_cursors.get().is_empty() {
                    rows.push(d::btn("btn", "Previous issues", move || {
                        st.issue_cursors.update(|p| {
                            p.pop();
                        });
                    }));
                }
                if list.is_empty() {
                    rows.push(d::div_s(
                        "field-hint",
                        "No reports yet. New reports and their status will appear here.",
                    ));
                }
                rows.extend(list.into_iter().map(|is| {
                    let id = s_field(&is, &["id"]).to_string();
                    let t = s_field(&is, &["title"]).to_string();
                    let status = s_field(&is, &["status"]).to_string();
                    let msg = s_field(&is, &["message"]).to_string();
                    let is_resolved = status.eq_ignore_ascii_case("resolved");
                    let id_sv = StoredValue::new(id);

                    let mut left = vec![d::el(
                        "flex wrap",
                        vec![
                            d::strong_cls("sensitive-text", t),
                            d::status_badge(if is_resolved { "ok" } else { "warn" }, status),
                        ],
                    )];
                    if !msg.is_empty() {
                        left.push(d::div_t("field-hint sensitive-text", msg));
                    }
                    let resolve_btn = d::show_if_boxed(
                        Box::new(move || is_admin(app) && !is_resolved),
                        Box::new(move || {
                            id_busy_btn(
                                "btn xs primary",
                                "Resolve",
                                "Resolving...",
                                st.issue_busy_id,
                                id_sv,
                                Box::new(move || {
                                    let i = id_sv.get_value();
                                    run_id_toast_api(
                                        app,
                                        st.issue_busy_id,
                                        i.clone(),
                                        "POST",
                                        crate::api::fmt_wrap(
                                            "/api/v1/issues/",
                                            &(url_encode(&i)),
                                            "/resolve",
                                        ),
                                        json!({}),
                                        "Issue resolved",
                                    );
                                }),
                            )
                        }),
                    );
                    d::el("subbox row", vec![d::el("mw-0", left), resolve_btn])
                }));
                let next = s_field(&response, &["next_cursor"]).to_string();
                if !next.is_empty() {
                    rows.push(d::btn("btn", "Next issues", move || {
                        st.issue_cursors.update(|p| p.push(next.clone()));
                    }));
                }
                d::el("stack", rows)
            })),
        ],
    );

    d::el("two-col", vec![report_card, list_card])
}

fn admin_read(app: AppState, read: PortalRead, keys: &[&str]) -> Result<Vec<Value>, AnyView> {
    match portal_response(app, read, "Loading…") {
        Ok(v) => Ok(arr_field(&v, keys).to_vec()),
        Err(view) => {
            let stale = read.data.with(|v| {
                arr_field(v, keys)
                    .iter()
                    .map(|item| {
                        d::div_t(
                            "field-hint sensitive-text",
                            s_field(item, &["username", "code"]).into(),
                        )
                    })
                    .collect::<Vec<_>>()
            });
            if stale.is_empty() {
                Err(view)
            } else {
                Err(d::el(
                    "stack",
                    vec![
                        view,
                        d::strong_t("Previous results (out of date)".into()),
                        d::el("stack", stale),
                    ],
                ))
            }
        }
    }
}

fn quota_label(u: &Value, effective: &str, raw: &str, days: &str) -> String {
    match u.get(effective) {
        Some(Value::Null) => "unlimited".into(),
        Some(v) if v.as_u64().is_some() => crate::api::sbuf!(
            v.as_u64().unwrap_or_default(),
            " / ",
            i_field(u, &[days]).max(1),
            "d",
            if u.get(raw).and_then(Value::as_u64).is_none() {
                " (default)"
            } else {
                ""
            }
        ),
        _ => "unavailable".into(),
    }
}

fn quota_row_label(
    u: &Value,
    used_key: &str,
    eff_key: &str,
    raw_key: &str,
    days_key: &str,
) -> String {
    let base = quota_label(u, eff_key, raw_key, days_key);
    match u.get(used_key).and_then(Value::as_u64) {
        Some(used) => crate::api::sbuf!(used, " used · ", base),
        None => base,
    }
}

// These invites require a verified account on redemption. The local sign-up
// page accepts only a code, username and password, even with a prefilled URL.
fn linked_invite_help(invite: &Value) -> Option<&'static str> {
    let scope = invite.get("scope")?;
    match s_field(scope, &["provider"]) {
        "plex" => Some("Requires a linked Plex account. Share the code with the account holder."),
        "jellyfin" => Some("Requires a linked Jellyfin account. Share the code with the account holder."),
        "" if s_field(scope, &["server_instance"]).is_empty() => None,
        _ => Some("Requires a verified account on the linked media server. Share the code with the account holder."),
    }
}

fn invite_uses(raw: &str) -> Option<u32> {
    raw.trim()
        .parse::<u32>()
        .ok()
        .filter(|n| (1..=100).contains(n))
}

fn parse_quota_num(raw: &str, min: u32, max: u32) -> Option<u32> {
    raw.trim()
        .parse::<u32>()
        .ok()
        .filter(|n| *n >= min && *n <= max)
}

// Reflect the effective account grants returned by Seerr. Never write a complete
// permissions mask from this editor: it also contains unrelated access rights.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct RequestGrants {
    admin: bool,
    movies: bool,
    tv: bool,
    four_k: bool,
    auto_four_k: bool,
}

impl RequestGrants {
    fn role_defaults(role: &str) -> Self {
        let granted = matches!(role, "manager" | "admin");
        Self {
            admin: role == "admin",
            movies: granted,
            tv: granted,
            four_k: granted,
            auto_four_k: granted,
        }
    }

    fn from_user(user: &Value) -> Self {
        // See seerr::auth::Permission::bit. The account flags and mask are additive.
        let bits = user["permissions"].as_u64().unwrap_or_default();
        if s_field(user, &["role"]).eq_ignore_ascii_case("admin") || bits & (1 << 7) != 0 {
            return Self::role_defaults("admin");
        }
        let auto = bits & (1 << 2) != 0;
        Self {
            admin: false,
            movies: auto || b_field(user, &["auto_approve_movies"]),
            tv: auto || b_field(user, &["auto_approve_tv"]),
            four_k: bits & (1 << 1) != 0 || b_field(user, &["allow_4k_requests"]),
            auto_four_k: bits & (1 << 3) != 0 || b_field(user, &["auto_approve_4k"]),
        }
    }

    fn write_changes(self, original: Self, body: &mut Value) {
        if original.admin {
            return;
        }
        // A standalone automatic-approval grant can exist without 4K request access.
        // Leave that hidden grant alone unless the user actually turns off 4K.
        let auto_four_k = if self.four_k {
            self.auto_four_k
        } else {
            !original.four_k && original.auto_four_k
        };
        for (key, old, new) in [
            ("auto_approve_movies", original.movies, self.movies),
            ("auto_approve_tv", original.tv, self.tv),
            ("allow_4k_requests", original.four_k, self.four_k),
            ("auto_approve_4k", original.auto_four_k, auto_four_k),
        ] {
            if new != old {
                body[key] = json!(new);
            }
        }
    }
}

// The server protects the last enabled account with the admin role, even if
// other accounts have a separate admin permission.
fn enabled_admin_role(user: &Value) -> bool {
    s_field(user, &["role"]).eq_ignore_ascii_case("admin")
        && user["enabled"].as_bool().unwrap_or(true)
}

fn new_account_login_error(
    role: &str,
    enabled: bool,
    username: &str,
    email: &str,
    password: &str,
) -> Option<&'static str> {
    if password.is_empty() {
        return (role == "admin" && enabled)
            .then_some("Set a password so this admin can sign in, or leave the account disabled.");
    }
    if username.starts_with("__") && (email.is_empty() || email.starts_with("__")) {
        return Some("Choose a username without the reserved __ prefix or add a sign-in email.");
    }
    None
}

#[derive(Clone, Copy)]
struct UserAdminUi {
    modal_open: RwSignal<bool>,
    editing_id: RwSignal<Option<String>>,
    editing_self: RwSignal<bool>,
    last_admin: RwSignal<bool>,
    original: RwSignal<(String, RequestGrants)>,
    saving: RwSignal<bool>,
    err: RwSignal<String>,
    usage_hint: RwSignal<String>,
    username: RwSignal<String>,
    display_name: RwSignal<String>,
    email: RwSignal<String>,
    role: RwSignal<String>,
    enabled: RwSignal<bool>,
    password: RwSignal<String>,
    mv_mode: RwSignal<String>,
    mv_limit: RwSignal<String>,
    mv_days: RwSignal<String>,
    tv_mode: RwSignal<String>,
    tv_limit: RwSignal<String>,
    tv_days: RwSignal<String>,
    aa_mv: RwSignal<bool>,
    aa_tv: RwSignal<bool>,
    allow_4k: RwSignal<bool>,
    aa_4k: RwSignal<bool>,
    def_loaded: RwSignal<bool>,
    def_editing: RwSignal<bool>,
    def_saving: RwSignal<bool>,
    def_movie: RwSignal<String>,
    def_tv: RwSignal<String>,
}

impl UserAdminUi {
    #[inline(never)]
    fn new() -> Self {
        Self {
            modal_open: d::sig_bool(false),
            editing_id: d::sig_opt_str(),
            editing_self: d::sig_bool(false),
            last_admin: d::sig_bool(false),
            original: RwSignal::new(Default::default()),
            saving: d::sig_bool(false),
            err: d::sig_str(""),
            usage_hint: d::sig_str(""),
            username: d::sig_str(""),
            display_name: d::sig_str(""),
            email: d::sig_str(""),
            role: d::sig_str("requester"),
            enabled: d::sig_bool(true),
            password: d::sig_str(""),
            mv_mode: d::sig_str("default"),
            mv_limit: d::sig_str("5"),
            mv_days: d::sig_str("7"),
            tv_mode: d::sig_str("default"),
            tv_limit: d::sig_str("5"),
            tv_days: d::sig_str("7"),
            aa_mv: d::sig_bool(false),
            aa_tv: d::sig_bool(false),
            allow_4k: d::sig_bool(false),
            aa_4k: d::sig_bool(false),
            def_loaded: d::sig_bool(false),
            def_editing: d::sig_bool(false),
            def_saving: d::sig_bool(false),
            def_movie: d::sig_str("5"),
            def_tv: d::sig_str("5"),
        }
    }

    fn baseline(self, role: &str) -> RequestGrants {
        self.original.with_untracked(|(saved_role, saved)| {
            if saved_role == role {
                *saved
            } else {
                RequestGrants::role_defaults(role)
            }
        })
    }

    fn choose_role(self, role: String) {
        let grants = self.baseline(&role);
        self.role.set(role);
        self.aa_mv.set(grants.movies);
        self.aa_tv.set(grants.tv);
        self.allow_4k.set(grants.four_k);
        self.aa_4k.set(grants.auto_four_k);
    }

    #[inline(never)]
    fn open_create(self) {
        self.last_admin.set(false);
        self.original.set(Default::default());
        self.editing_id.set(None);
        self.editing_self.set(false);
        self.err.set(String::new());
        self.usage_hint.set(String::new());
        self.username.set(String::new());
        self.display_name.set(String::new());
        self.email.set(String::new());
        self.choose_role("requester".into());
        self.enabled.set(true);
        self.password.set(String::new());
        self.mv_mode.set("default".into());
        self.mv_limit.set(self.def_movie.get_untracked());
        self.mv_days.set("7".into());
        self.tv_mode.set("default".into());
        self.tv_limit.set(self.def_tv.get_untracked());
        self.tv_days.set("7".into());
        self.modal_open.set(true);
    }

    #[inline(never)]
    fn load_quota_pair(
        u: &Value,
        lim_key: &str,
        days_key: &str,
        mode: RwSignal<String>,
        limit: RwSignal<String>,
        days: RwSignal<String>,
        def_limit: RwSignal<String>,
    ) {
        match u.get(lim_key).and_then(Value::as_u64) {
            Some(lim) => {
                mode.set("custom".into());
                limit.set(lim.to_string());
            }
            None => {
                mode.set("default".into());
                limit.set(def_limit.get_untracked());
            }
        }
        days.set(i_field(u, &[days_key]).max(1).to_string());
    }

    #[inline(never)]
    fn parse_quota_pair(
        label: &str,
        mode: RwSignal<String>,
        limit: RwSignal<String>,
        days: RwSignal<String>,
        err: RwSignal<String>,
    ) -> Option<(Option<u32>, u32)> {
        let lim = if mode.get_untracked() == "custom" {
            let Some(n) = parse_quota_num(&limit.get_untracked(), 0, 10_000) else {
                err.set(crate::api::fmt_suf(
                    label,
                    " quota limit must be a whole number (0–10000).",
                ));
                return None;
            };
            Some(n)
        } else {
            None
        };
        let Some(d) = parse_quota_num(&days.get_untracked(), 1, 365) else {
            err.set(crate::api::fmt_suf(
                label,
                " quota window must be 1–365 days.",
            ));
            return None;
        };
        Some((lim, d))
    }

    #[inline(never)]
    fn open_edit(self, u: &Value, is_self: bool, last_admin: bool) {
        self.last_admin.set(last_admin);
        let id = s_field(u, &["id"]).to_string();
        self.editing_id.set(Some(id.clone()));
        self.editing_self.set(is_self);
        self.err.set(String::new());
        self.usage_hint.set(String::new());
        self.username.set(s_field(u, &["username"]).to_string());
        self.display_name
            .set(s_field(u, &["display_name"]).to_string());
        self.email.set(s_field(u, &["email"]).to_string());
        let r = s_field(u, &["role"]).to_ascii_lowercase();
        let role = if r.is_empty() { "requester".into() } else { r };
        self.original
            .set((role.clone(), RequestGrants::from_user(u)));
        self.choose_role(role);
        self.enabled
            .set(u.get("enabled").and_then(Value::as_bool).unwrap_or(true));
        self.password.set(String::new());
        Self::load_quota_pair(
            u,
            "movie_quota_limit",
            "movie_quota_days",
            self.mv_mode,
            self.mv_limit,
            self.mv_days,
            self.def_movie,
        );
        Self::load_quota_pair(
            u,
            "tv_quota_limit",
            "tv_quota_days",
            self.tv_mode,
            self.tv_limit,
            self.tv_days,
            self.def_tv,
        );
        self.modal_open.set(true);
        let hint_sig = self.usage_hint;
        let edit_sig = self.editing_id;
        let id_cmp = id.clone();
        fetch_json(
            crate::api::sbuf!("/api/v1/users/", url_encode(&id), "/quota"),
            Box::new(move |v| {
                if edit_sig.try_get_untracked().flatten().as_deref() == Some(id_cmp.as_str()) {
                    let mu = i_field(&v, &["movie_used"]);
                    let tu = i_field(&v, &["tv_used"]);
                    let _ = hint_sig.try_set(crate::api::sbuf!(
                        "Current usage — Movies: ",
                        mu,
                        " · TV: ",
                        tu
                    ));
                }
            }),
            None,
            None,
        );
    }

    #[inline(never)]
    fn submit(self, app: AppState) {
        if app.incognito.get_untracked() || self.saving.get_untracked() {
            return;
        }
        let is_edit = self.editing_id.get_untracked().is_some();
        let is_self = self.editing_self.get_untracked();
        let uname = self.username.get_untracked().trim().to_string();
        if !is_edit && uname.is_empty() {
            self.err.set("Username is required.".into());
            return;
        }
        let pw = self.password.get_untracked();
        if !pw.is_empty() {
            if let Some(error) = crate::components::auth_gate::new_password_error(&pw) {
                self.err.set(error.into());
                return;
            }
        }
        let role = self.role.get_untracked();
        let dn = self.display_name.get_untracked().trim().to_string();
        let em = self.email.get_untracked().trim().to_string();
        if !is_edit {
            if let Some(error) =
                new_account_login_error(&role, self.enabled.get_untracked(), &uname, &em, &pw)
            {
                self.err.set(error.into());
                return;
            }
        }
        let mut body = json!({
            "display_name": if dn.is_empty() { Value::Null } else { json!(dn) },
            "email": if em.is_empty() { Value::Null } else { json!(em) },
        });
        let baseline = self.baseline(&role);
        if !baseline.admin && matches!(role.as_str(), "manager" | "requester") {
            let Some((mv_lim, mv_days)) = Self::parse_quota_pair(
                "Movie",
                self.mv_mode,
                self.mv_limit,
                self.mv_days,
                self.err,
            ) else {
                return;
            };
            let Some((tv_lim, tv_days)) =
                Self::parse_quota_pair("TV", self.tv_mode, self.tv_limit, self.tv_days, self.err)
            else {
                return;
            };
            body["movie_quota_limit"] = mv_lim.map_or(Value::Null, |n| json!(n));
            body["movie_quota_days"] = json!(mv_days);
            body["tv_quota_limit"] = tv_lim.map_or(Value::Null, |n| json!(n));
            body["tv_quota_days"] = json!(tv_days);
            let grants = RequestGrants {
                admin: baseline.admin,
                movies: self.aa_mv.get_untracked(),
                tv: self.aa_tv.get_untracked(),
                four_k: self.allow_4k.get_untracked(),
                auto_four_k: self.aa_4k.get_untracked(),
            };
            grants.write_changes(baseline, &mut body);
        }
        if let Some(o) = body.as_object_mut() {
            if !is_edit {
                o.insert("username".into(), json!(uname));
            }
            if !is_self {
                if !self.last_admin.get_untracked() {
                    if self.original.with_untracked(|(saved, _)| saved != &role) {
                        o.insert("role".into(), json!(role));
                    }
                    o.insert("enabled".into(), json!(self.enabled.get_untracked()));
                }
                if !pw.is_empty() {
                    o.insert("password".into(), json!(pw));
                }
            }
        }
        self.err.set(String::new());
        self.saving.set(true);
        let (method, ep, ok_msg) = match self.editing_id.get_untracked() {
            Some(id) => (
                "PATCH",
                crate::api::fmt_pre("/api/v1/auth/users/", &url_encode(&id)),
                "User updated",
            ),
            None => ("POST", "/api/v1/auth/users".to_string(), "User created"),
        };
        run_api(
            method,
            ep,
            body,
            Box::new(move |_| {
                let _ = self.modal_open.try_set(false);
                let _ = self.password.try_set(String::new());
                app.toast("ok", ok_msg);
                app.trigger_refresh();
            }),
            Box::new(move |e| {
                if self.modal_open.try_get_untracked() == Some(true) {
                    self.err.set(e);
                } else {
                    app.toast("danger", e);
                }
            }),
            Some(Box::new(move || {
                let _ = self.saving.try_set(false);
            })),
        );
    }
}

#[inline(never)]
fn quota_editor_block(
    title: &'static str,
    mode: RwSignal<String>,
    limit: RwSignal<String>,
    days: RwSignal<String>,
) -> AnyView {
    d::el(
        "subbox stack",
        vec![
            d::div_t("field-label", title.to_string()),
            d::field_select(
                "Request limit",
                mode,
                &[
                    ("default", "Use the server amount"),
                    ("custom", "Custom limit (0 = paused)"),
                ],
            ),
            d::show_if_boxed(
                Box::new(move || mode.get() == "custom"),
                Box::new(move || d::field_input_ty("Limit", "number", "0–10000", limit)),
            ),
            d::field_input_ty("Period in days", "number", "1–365", days),
        ],
    )
}

#[inline(never)]
fn role_guide(app: AppState, role: RwSignal<String>) -> AnyView {
    d::dyn_v(move || {
        match role.get().as_str() {
        "admin" => d::div_s(
            "banner warn",
            "Admins can change server settings and manage all accounts.",
        ),
        "manager" if !requests_portal_available(app) => d::div_s(
            "banner warn",
            "New managers get playback, 4K and automatic approvals. When Requests is on, managers can review everyone’s requests and issues.",
        ),
        "manager" => d::div_s(
            "banner warn",
            "Managers can review everyone’s requests and issues. New managers also get playback, 4K and automatic approvals.",
        ),
        "viewer" => d::div_s("field-hint", "Viewers can’t request titles."),
        _ if !requests_portal_available(app) => d::div_s(
            "field-hint",
            "Requesters can sign in. They can ask for titles and report issues once Requests is on.",
        ),
        _ => d::div_s(
            "field-hint",
            "Requesters can ask for titles, track their own requests and report issues.",
        ),
    }
    })
}

fn render_user_modal(app: AppState, ui: UserAdminUi) -> AnyView {
    let body = std::sync::Arc::new(move || {
        let is_edit = ui.editing_id.get().is_some();
        let is_self = ui.editing_self.get();
        let admin_access = move || ui.role.with(|role| ui.baseline(role).admin);
        let role_sel = view! {
            <div class="field">
                <label for="user-role" class="field-label">"Role"</label>
                <select id="user-role"
                    aria-label="Role"
                    disabled=move || ui.editing_self.get() || ui.last_admin.get()
                    prop:value=move || ui.role.get()
                    on:change=move |ev| ui.choose_role(event_target_value(&ev))
                >
                    {ui.original.with_untracked(|(role, _)| (role == "viewer").then(|| view! { <option value="viewer">"Viewer"</option> }))}
                    <option value="requester">"Requester"</option>
                    <option value="manager">"Manager"</option>
                    <option value="admin">"Admin"</option>
                </select>
            </div>
        }
        .into_any();
        let enabled_chk = d::check_ex(
            "Account enabled",
            Box::new(move || ui.enabled.get()),
            Box::new(move || ui.editing_self.get() || ui.last_admin.get()),
            Box::new(move |v| ui.enabled.set(v)),
        );
        let uname_view = if is_edit {
            d::el(
                "field",
                vec![
                    d::div_s("field-label", "Username"),
                    d::div_t("badge sensitive-text", ui.username.get_untracked()),
                ],
            )
        } else {
            d::field_input("Username", "e.g. alex", ui.username)
        };
        let pw_view = if is_self {
            d::div_t(
                "field-hint",
                "You can’t reset your own password from this screen.".into(),
            )
        } else {
            d::el(
                "stack",
                vec![
                    d::field_input_ty(
                        if is_edit {
                            "Reset Password (optional)"
                        } else {
                            "Password for local sign-in"
                        },
                        "password",
                        if is_edit {
                            "Leave blank to keep the current password"
                        } else {
                            "At least 8 characters"
                        },
                        ui.password,
                    ),
                    d::dyn_v(move || {
                        let admin = ui.role.with(|r| r == "admin");
                        let hint = match (is_edit, admin) {
                            (false, true) if !ui.enabled.get() => "Set a password before enabling this admin.",
                            (false, true) => "A password is required for a new admin. Choose Password on the sign-in screen to use this account.",
                            (true, true) => "This admin needs a password or linked Plex sign-in. Resetting the password signs them out on all devices.",
                            (true, false) => "Changing the password signs this user out on all devices.",
                            (false, false) => "Without a password, this person can’t sign in locally. Use an invite link if they should choose their own password.",
                        };
                        d::div_s("field-hint", hint)
                    }),
                ],
            )
        };
        let kids = vec![
            d::show_if_boxed(
                Box::new(move || !ui.err.get().is_empty()),
                Box::new(move || d::div_t("banner danger", ui.err.get())),
            ),
            d::show_if_boxed(
                Box::new(move || ui.editing_self.get() || ui.last_admin.get()),
                Box::new(move || {
                    d::div_s(
                        "field-hint",
                        if ui.editing_self.get() {
                            "You can’t change your own role or disable your account."
                        } else {
                            "Enable another admin before changing this account’s role or disabling it."
                        },
                    )
                }),
            ),
            d::el(
                "two-col",
                vec![
                    uname_view,
                    d::field_input("Display name (optional)", "Alex", ui.display_name),
                ],
            ),
            d::el(
                "two-col",
                vec![
                    d::field_input_ty("Email (optional)", "email", "user@example.com", ui.email),
                    role_sel,
                ],
            ),
            d::dyn_v(move || {
                if admin_access() && ui.role.get() != "admin" {
                    d::div_s("banner warn", "A separate admin permission gives this account full server access despite its assigned role.")
                } else {
                    role_guide(app, ui.role)
                }
            }),
            d::show_if(
                move || is_edit && ui.role.with(|r| ui.original.with(|(old, _)| r != old)),
                || {
                    d::div_s("banner warn", "Changing roles replaces the previous role’s permissions with the new role’s defaults.")
                },
            ),
            enabled_chk,
            d::show_if(
                move || is_edit && !ui.enabled.get(),
                || {
                    d::div_s(
                        "field-hint",
                        "Disabling this account signs the user out on all devices.",
                    )
                },
            ),
            pw_view,
            d::show_if_boxed(
                Box::new(move || !ui.usage_hint.get().is_empty()),
                Box::new(move || d::div_t("field-hint", ui.usage_hint.get())),
            ),
            d::show_if_boxed(
                Box::new(admin_access),
                Box::new(|| {
                    d::div_t(
                        "field-hint",
                        "Admin access includes unlimited requests and automatic approvals, including 4K.".into(),
                    )
                }),
            ),
            d::show_if_boxed(
                Box::new(move || {
                    !admin_access()
                        && ui
                            .role
                            .with(|r| matches!(r.as_str(), "manager" | "requester"))
                }),
                Box::new(move || {
                    d::details_box(
                        "work-disclosure",
                        "",
                        d::text("Request limits for this account"),
                        vec![
                            quota_editor_block("Movie Quota", ui.mv_mode, ui.mv_limit, ui.mv_days),
                            quota_editor_block("TV Quota", ui.tv_mode, ui.tv_limit, ui.tv_days),
                        ],
                    )
                }),
            ),
            d::show_if(
                move || {
                    !admin_access()
                        && ui
                            .role
                            .with(|r| r == "requester" || (is_edit && r == "manager"))
                },
                move || {
                    d::el(
                "subbox stack",
                vec![
                    d::div_s("field-label", "Account permissions"),
                    d::div_s(
                        "field-hint",
                        "Auto-approved requests may download without review. Server-wide approvals still apply.",
                    ),
                    d::el(
                        "two-col",
                        vec![
                            d::checkbox_row("check-row", "Auto-approve Movies", ui.aa_mv),
                            d::checkbox_row("check-row", "Auto-approve TV", ui.aa_tv),
                            d::checkbox_row("check-row", "Allow 4K Requests", ui.allow_4k),
                            d::show_if(
                                move || ui.allow_4k.get(),
                                move || d::checkbox_row("check-row", "Include 4K in automatic approvals", ui.aa_4k),
                            ),
                        ],
                    ),
                ],
            )
                },
            ),
            d::el(
                "flex wrap",
                vec![
                    d::btn_busy_lbl(
                        "btn sm primary",
                        if is_edit {
                            "Save Changes"
                        } else {
                            "Create User"
                        },
                        "Saving...",
                        Box::new(move || ui.saving.get()),
                        Box::new(move || ui.submit(app)),
                    ),
                    d::btn("btn sm", "Cancel", move || ui.modal_open.set(false)),
                ],
            ),
        ];
        d::el("stack", kids)
    });
    d::show_if_boxed(
        Box::new(move || !app.incognito.get() && ui.modal_open.get()),
        Box::new(move || {
            let title = if ui.editing_id.get_untracked().is_some() {
                "Edit User"
            } else {
                "Add User"
            };
            d::modal_narrow_boxed(ui.modal_open, title, body.clone())
        }),
    )
}

fn render_users_invites_tab(app: AppState, st: ReqState) -> AnyView {
    let ui = UserAdminUi::new();
    let defaults_failed = d::sig_bool(false);
    let defaults_fetch = crate::state::FetchSeq::new();
    let newest_invite = d::sig_opt_str();
    Effect::new(move |_| {
        let _t = app.refresh_tick.get();
        if ui.def_editing.get_untracked() || ui.def_saving.get_untracked() {
            return;
        }
        defaults_failed.set(false);
        let seq = defaults_fetch.next();
        fetch_json(
            "/api/v1/config".into(),
            Box::new(move |v| {
                if !defaults_fetch.is_current(seq) {
                    return;
                }
                if let Some(req) = v.get("arr").and_then(|a| a.get("requests")) {
                    let (Some(dm), Some(dt)) = (
                        req.get("default_movie_weekly_quota")
                            .and_then(Value::as_u64),
                        req.get("default_tv_weekly_quota").and_then(Value::as_u64),
                    ) else {
                        let _ = defaults_failed.try_set(true);
                        return;
                    };
                    let _ = ui.def_movie.try_set(dm.to_string());
                    let _ = ui.def_tv.try_set(dt.to_string());
                    let _ = ui.def_loaded.try_set(true);
                } else {
                    let _ = defaults_failed.try_set(true);
                }
            }),
            Some(Box::new(move |_| {
                if defaults_fetch.is_current(seq) {
                    defaults_failed.set(true);
                }
            })),
            None,
        );
    });

    let defaults_strip = d::dyn_v_boxed(Box::new(move || {
        if !ui.def_editing.get() {
            if defaults_failed.get() {
                return d::el2(
                    "user-defaults-strip",
                    d::div_s("field-hint", "Could not load default request limits."),
                    d::btn("btn sm", "Retry", move || app.trigger_refresh()),
                );
            }
            let summary = if ui.def_loaded.get() {
                crate::api::sbuf!(
                    "Default limits per week · Movies ",
                    ui.def_movie.get(),
                    " · Series ",
                    ui.def_tv.get()
                )
            } else {
                "Loading default limits…".into()
            };
            d::el(
                "user-defaults-strip",
                vec![
                    d::span_t("field-hint", summary),
                    d::show_if(
                        move || ui.def_loaded.get(),
                        move || {
                            d::btn("btn xs", "Edit limits", move || {
                                defaults_fetch.invalidate();
                                ui.def_editing.set(true);
                            })
                        },
                    ),
                ],
            )
        } else {
            // Keep the committed values intact for Cancel and the Add User form.
            let movie_draft = d::sig_str(&ui.def_movie.get_untracked());
            let tv_draft = d::sig_str(&ui.def_tv.get_untracked());
            d::el(
                "user-defaults-strip",
                vec![
                    d::el(
                        "invite-uses-field",
                        vec![
                            d::label_for("def-mv-quota", "Movies / 7d".into()),
                            num_input_id(
                                "def-mv-quota",
                                "input-sm w-74",
                                "0",
                                "10000",
                                movie_draft,
                            ),
                        ],
                    ),
                    d::el(
                        "invite-uses-field",
                        vec![
                            d::label_for("def-tv-quota", "TV / 7d".into()),
                            num_input_id("def-tv-quota", "input-sm w-74", "0", "10000", tv_draft),
                        ],
                    ),
                    d::div_s("field-hint", "Applies to accounts using server limits. Zero pauses requests for that type."),
                    d::btn_busy_lbl(
                        "btn xs primary",
                        "Save Defaults",
                        "Saving...",
                        Box::new(move || ui.def_saving.get()),
                        Box::new(move || {
                            if app.incognito.get_untracked() {
                                return;
                            }
                            let Some(m) = parse_quota_num(&movie_draft.get_untracked(), 0, 10_000)
                            else {
                                app.toast("danger", "Movie default quota must be 0–10000");
                                return;
                            };
                            let Some(t) = parse_quota_num(&tv_draft.get_untracked(), 0, 10_000)
                            else {
                                app.toast("danger", "TV default quota must be 0–10000");
                                return;
                            };
                            ui.def_saving.set(true);
                            run_api(
                                "PATCH",
                                "/api/v1/config".into(),
                                json!({
                                    "arr": {
                                        "requests": {
                                            "default_movie_weekly_quota": m,
                                            "default_tv_weekly_quota": t
                                        }
                                    }
                                }),
                                Box::new(move |_| {
                                    let _ = ui.def_movie.try_set(m.to_string());
                                    let _ = ui.def_tv.try_set(t.to_string());
                                    let _ = ui.def_editing.try_set(false);
                                    app.toast("ok", "Default quotas saved");
                                    app.trigger_refresh();
                                }),
                                Box::new(move |e| app.toast("danger", e)),
                                Some(Box::new(move || {
                                    let _ = ui.def_saving.try_set(false);
                                })),
                            );
                        }),
                    ),
                    d::btn_dis_fn("btn xs", "Cancel", Box::new(move || ui.def_saving.get()), "", Box::new(move || ui.def_editing.set(false))),
                ],
            )
        }
    }));

    let users_card = d::el(
        "card",
        vec![
            d::el(
                "card-head",
                vec![
                    d::div_s("card-title", "Users and request limits"),
                    d::el(
                        "flex wrap",
                        vec![
                            d::btn_dis_fn(
                                "btn sm primary",
                                "+ Add User",
                                Box::new(move || ui.saving.get()),
                                "",
                                Box::new(move || ui.open_create()),
                            ),
                            plex_friends::render(app),
                        ],
                    ),
                ],
            ),
            defaults_strip,
            d::dyn_v_boxed(Box::new(move || {
                let list = match admin_read(app, st.users, &["users", "items"]) {
                    Ok(rows) => rows,
                    Err(view) => return view,
                };
                if list.is_empty() {
                    return d::div_s("field-hint","No users yet. Add an account here or create a link so someone can set their own password.");
                }
                let auth = app.auth.get();
                let enabled_admin_count = list.iter().filter(|u| enabled_admin_role(u)).count();
                let rows = list
                    .into_iter()
                    .map(|u| {
                        let id = s_field(&u, &["id"]).to_string();
                        let uname = s_field(&u, &["username", "email"]).to_string();
                        let dname = s_field(&u, &["display_name"]).to_string();
                        let display = if !dname.is_empty() && dname != uname {
                            crate::api::sbuf!(dname, " (", uname, ")")
                        } else {
                            uname.clone()
                        };
                        let role = s_field(&u, &["role"]).to_string();
                        let is_u_enabled =
                            u.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                        let is_self = auth.session_user
                            && !auth.username.is_empty()
                            && auth.username.eq_ignore_ascii_case(s_field(&u, &["username"]));
                        let is_last_admin = enabled_admin_role(&u) && enabled_admin_count <= 1;
                        let grants = RequestGrants::from_user(&u);
                        let (aa_mv, aa_tv) = (grants.movies, grants.tv);
                        let (aa_tone, aa_lbl) = if grants.admin {
                            ("ok", "Admin access")
                        } else if role == "viewer" {
                            ("info", "No requests")
                        } else if aa_mv && aa_tv {
                            ("ok", "Auto-approve movies and TV")
                        } else if aa_mv {
                            ("info", "Auto-approve movies")
                        } else if aa_tv {
                            ("info", "Auto-approve TV")
                        } else {
                            ("info", "Server approval rules")
                        };
                        let q_summary = if grants.admin {
                            "Unlimited requests · Automatic approvals including 4K".to_owned()
                        } else { crate::api::sbuf!(
                            "Movies ",
                            quota_row_label(
                                &u,
                                "movie_used",
                                "effective_movie_limit",
                                "movie_quota_limit",
                                "movie_quota_days"
                            ),
                            " · TV ",
                            quota_row_label(
                                &u,
                                "tv_used",
                                "effective_tv_limit",
                                "tv_quota_limit",
                                "tv_quota_days"
                            )
                        ) };
                        let u_sv = StoredValue::new(u);
                        let del_sv = StoredValue::new((id, uname));
                        let del_disabled = is_self || is_last_admin;
                        let del_title = if is_self {
                            "Cannot delete your own account"
                        } else if is_last_admin {
                            "Cannot delete the last enabled admin"
                        } else {
                            "Delete user"
                        };

                        d::el(
                            "subbox row",
                            vec![
                                d::el(
                                    "mw-0 f-1",
                                    vec![
                                        d::el(
                                            "flex wrap",
                                            vec![
                                                d::strong_cls("sensitive-text", display),
                                                d::span_t("badge", role),
                                                d::status_badge(
                                                    if is_u_enabled { "ok" } else { "danger" },
                                                    if is_u_enabled {
                                                        "Enabled"
                                                    } else {
                                                        "Disabled"
                                                    }
                                                    .to_string(),
                                                ),
                                                d::status_badge(aa_tone, aa_lbl.to_string()),
                                            ],
                                        ),
                                        d::div_t("field-hint", q_summary),
                                    ],
                                ),
                                d::el(
                                    "flex shrink-0",
                                    vec![
                                        d::btn_dis_fn("btn xs", "Edit", Box::new(move || ui.saving.get()), "", Box::new(move || {
                                            u_sv.with_value(|row| ui.open_edit(row, is_self, is_last_admin));
                                        })),
                                        d::btn_dis_fn(
                                            "btn xs danger",
                                            "Delete",
                                            Box::new(move || del_disabled),
                                            del_title,
                                            Box::new(move || {
                                                if app.incognito.get_untracked() {
                                                    return;
                                                }
                                                let (uid, name) = del_sv.get_value();
                                                app.confirm_delete(
                                                    "Delete User?",
                                                    name,
                                                    "Permanently deletes this account and revokes all active sessions. This cannot be undone.".to_string(),
                                                    "Delete User",
                                                    crate::api::fmt_pre(
                                                        "/api/v1/auth/users/",
                                                        &url_encode(&uid),
                                                    ),
                                                    "User deleted",
                                                );
                                            }),
                                        ),
                                    ],
                                ),
                            ],
                        )
                    })
                    .collect();
                d::el("stack", rows)
            })),
        ],
    );

    let invites_card = d::el(
        "card",
        vec![
            d::el(
                "card-head",
                vec![
                    d::el(
                        "",
                        vec![
                            d::div_s("card-title","Invite someone"),
                            d::div_t(
                                "field-hint",
                                "Create a private link, then copy and share it. Anyone with the link can create an account until it expires or runs out of uses.".to_string(),
                            ),
                        ],
                    ),
                    d::el(
                        "flex wrap",
                        vec![
                            d::field_select("Invite role",st.inv_role,&[("requester","Requester"),("manager","Manager")]),
                            d::el(
                                "invite-uses-field",
                                vec![
                                    d::label_for("invite-max-uses", "Max accounts".into()),
                                    num_input_id(
                                        "invite-max-uses",
                                        "input-sm w-74",
                                        "1",
                                        "100",
                                        st.inv_max_uses,
                                    ),
                                ],
                            ),
                            d::show_if(
                                move || invite_uses(&st.inv_max_uses.get()).is_none(),
                                || d::span_t("field-hint", "Enter a whole number from 1 to 100".into())
                            ),
                            d::checkbox_row("check-row", "Allow playback", st.inv_allow_playback),
                            d::btn_dyn_title(
                                "btn sm primary",
                                Box::new(move || {
                                    st.inv_creating.get() || invite_uses(&st.inv_max_uses.get()).is_none()
                                }),
                                Box::new(|| "Create invite link"),
                                Box::new(move || {
                                    if st.inv_creating.get() {
                                        "Creating..."
                                    } else {
                                        "Create invite link"
                                    }
                                    .to_string()
                                }),
                                Box::new(move || {
                                    let role = st.inv_role.get_untracked();
                                    let allow_play = st.inv_allow_playback.get_untracked();
                                    let Some(max_uses) = invite_uses(&st.inv_max_uses.get_untracked()) else { return; };
                                    if app.incognito.get_untracked() || st.inv_creating.get_untracked() { return; }
                                    st.inv_creating.set(true);
                                    let payload = if allow_play {
                                        json!({ "assigned_role": role, "max_uses": max_uses, "scope": { "allow_playback": true } })
                                    } else {
                                        json!({ "assigned_role": role, "max_uses": max_uses })
                                    };
                                    run_api(
                                        "POST",
                                        "/api/v1/auth/invites".to_string(),
                                        payload,
                                        Box::new(move |response| {
                                            let _ = newest_invite.try_set(response["id"].as_str().map(str::to_owned));
                                            app.toast("ok", st.invite_created(&response, &role, max_uses));
                                            app.trigger_refresh();
                                        }),
                                        Box::new(move |error| app.toast("danger", error)),
                                        Some(Box::new(move || { let _ = st.inv_creating.try_set(false); })),
                                    );
                                }),
                            ),
                        ],
                    ),
                ],
            ),
            role_guide(app, st.inv_role),
            d::dyn_v_boxed(Box::new(move || {
                let mut list = match admin_read(app, st.invites, &["invites", "items"]) {
                    Ok(rows) => rows,
                    Err(view) => return view,
                };
                if list.is_empty() {
                    return d::empty();
                }
                let newest = newest_invite.get();
                if let Some(id) = newest.as_deref() {
                    if let Some(position) = list.iter().position(|row| row["id"].as_str() == Some(id)) {
                        list[..=position].rotate_right(1);
                    }
                }
                let origin = crate::api::window().location().origin().unwrap_or_default();
                let rows = list
                    .into_iter()
                    .map(|inv| {
                        let code = s_field(&inv, &["code", "token"]).to_string();
                        let id = s_field(&inv, &["id"]).to_string();
                        let role = s_field(&inv, &["assigned_role", "role"]).to_string();
                        let uses = i_field(&inv, &["uses", "used_count", "use_count"]);
                        let max_uses = i_field(&inv, &["max_uses"]);
                        let expires = s_field(&inv, &["expires_at"]);
                        let expired = !expires.is_empty() && js_sys::Date::parse(expires) <= js_sys::Date::now();
                        let inactive = uses >= max_uses || code.is_empty() || expired;
                        let latest = newest.as_deref() == Some(id.as_str());
                        let expiry = if expires.is_empty() {
                            "No expiry".to_owned()
                        } else {
                            crate::api::fmt_pre(if expired { "Expired " } else { "Expires " }, &crate::api::short_iso_time(expires))
                        };
                        let linked = linked_invite_help(&inv);
                        let meta = if max_uses > 0 {
                            if role.is_empty() {
                                crate::api::sbuf!(uses, "/", max_uses, " uses")
                            } else {
                                crate::api::sbuf!(role, " · ", uses, "/", max_uses, " uses")
                            }
                        } else {
                            role
                        };

                        let sub_del = crate::api::sbuf!(meta, " · ", expiry);
                        let mut top = vec![d::strong_t(meta), d::span_t("field-hint", expiry)];
                        let mut actions = Vec::new();
                        if inactive {
                            if !expired {
                                top.push(d::span_t("field-hint", if max_uses > 0 && uses >= max_uses { "No uses left" } else { "Inactive invite" }.into()));
                            }
                        } else {
                            if latest {
                                top.insert(0, d::status_badge("ok", "Newest invite".into()));
                            }
                            let mut details = Vec::new();
                            if let Some(hint) = linked {
                                top.push(d::div_s("field-hint", hint));
                            } else {
                                // Keep the code out of the HTTP request and proxy access logs.
                                let share_url = crate::api::sbuf!(origin, "/requests#invite=", url_encode(&code));
                                details.push(d::div_t("field-hint mono sensitive-text brk-word", share_url.clone()));
                                actions.push(d::btn("btn xs primary", "Copy Invite Link", move || {
                                    copy_to_clipboard(app, &share_url, "Invite link copied");
                                }));
                            }
                            details.push(d::div_t("mono sensitive-text brk-word", code.clone()));
                            top.push(d::details_box("invite-reveal", "",
                                d::text(if linked.is_some() { "Show code" } else { "Show link and code" }), details));
                            actions.push(d::btn(if linked.is_some() { "btn xs primary" } else { "btn xs" }, "Copy Code", move || {
                                copy_to_clipboard(app, &code, "Invite code copied");
                            }));
                        }
                        actions.push(d::btn_boxed(
                            "btn xs danger",
                            "Revoke".to_string(),
                            id.is_empty(),
                            Box::new(move || {
                                if app.incognito.get_untracked() {
                                    return;
                                }
                                app.confirm_delete(
                                    "Revoke invite?",
                                    sub_del.clone(),
                                    "Stops new sign-ups with this invite. Existing accounts keep their access.".to_string(),
                                    "Revoke Invite",
                                    crate::api::fmt_pre("/api/v1/auth/invites/", &url_encode(&id)),
                                    "Invite revoked",
                                );
                            }),
                        ));
                        d::el2("subbox row", d::el("mw-0 f-1", top), d::el("flex wrap", actions))
                    })
                    .collect();
                d::el("stack", rows)
            })),
        ],
    );

    d::el(
        "stack",
        vec![
            d::show_if(
                move || !requests_portal_available(app),
                move || {
                    d::el2(
                        "flex wrap g-6",
                        d::div_s("field-hint", "Accounts and invitations still work. Title requests and issue reports are unavailable."),
                        d::btn("btn sm", "Open Requests setup", move || app.open_modules("requests")),
                    )
                },
            ),
            d::el("two-col", vec![invites_card, users_card]),
            render_user_modal(app, ui),
        ],
    )
}

fn split_csv(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn tmdb_img(raw: &str, size: &str) -> String {
    let t = raw.trim();
    if t.starts_with('/') {
        crate::api::sbuf!("https://image.tmdb.org/t/p/", size, t)
    } else if t.starts_with("https://") || t.starts_with("http://") {
        t.to_string()
    } else {
        String::new()
    }
}

/// Approval and availability can differ. Keep both facts when they do,
/// and use just one label when the request and its media are at the same step.
fn request_progress(decision: &str, media: &str) -> (String, Option<String>) {
    fn label(raw: &str) -> String {
        match raw {
            "pending" => "Pending approval",
            "approved" => "Approved",
            "processing" => "In queue",
            "available" => "Available",
            "partially_available" => "Partly available",
            "declined" => "Declined",
            "failed" => "Failed",
            "" | "unknown" => "Status unknown",
            other => return other.replace('_', " "),
        }
        .into()
    }
    let decision = decision.trim().to_ascii_lowercase();
    let media = media.trim().to_ascii_lowercase();
    let extra = (!media.is_empty() && media != decision).then(|| label(&media));
    (label(&decision), extra)
}

fn request_status_tone(status: &str) -> &'static str {
    match status.trim().to_ascii_lowercase().as_str() {
        "available" => "ok",
        "pending" => "warn",
        "declined" | "failed" => "danger",
        _ => "info",
    }
}

fn extract_year(v: &Value) -> i64 {
    let y = i_field(v, &["year"]);
    if y > 0 {
        return y;
    }
    s_field(v, &["release_date", "first_air_date"])
        .get(..4)
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0)
}

fn merge_detail_json(base: &Value, detail: &Value) -> Value {
    let mut out = base.as_object().cloned().unwrap_or_default();
    if let Some(dmap) = detail.as_object() {
        for (k, v) in dmap {
            let empty_str = v.as_str().is_some_and(|s| s.trim().is_empty());
            if !v.is_null() && !empty_str {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    Value::Object(out)
}

fn spoken_languages(item: &Value, original: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for key in ["spoken_languages", "languages"] {
        for entry in arr_field(item, &[key]) {
            let raw = entry
                .as_str()
                .unwrap_or_else(|| s_field(entry, &["english_name", "iso_639_1", "name"]));
            let name = d::language_name(raw);
            if !name.is_empty()
                && !name.eq_ignore_ascii_case(original)
                && !names.iter().any(|s| s.eq_ignore_ascii_case(&name))
            {
                names.push(name);
            }
        }
    }
    names
}

fn valid_imdb_id(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.starts_with("tt") && t.len() >= 4 && t[2..].bytes().all(|b| b.is_ascii_digit()) {
        Some(t.to_string())
    } else {
        None
    }
}

fn fmt_runtime(mins: i64) -> String {
    if mins >= 60 {
        crate::api::sbuf!(mins / 60, "h ", mins % 60, "m")
    } else {
        crate::api::fmt_suf(&(mins), "m")
    }
}

fn modal_status_label(status: &str) -> &'static str {
    match status {
        "available" => "Available",
        "partially_available" => "Partially Available",
        "approved" | "processing" => "In queue",
        "tracking" => "Tracking",
        "waiting_release" => "Tracking · Waiting for release",
        "pending" => "Awaiting approval",
        "submitting" => "Requesting…",
        "requested" => "Requested",
        "unknown" => "Queue unavailable",
        "declined" => "Declined",
        "failed" => "Failed",
        _ => "Not Requested",
    }
}

fn missing_seasons(raw: &str) -> bool {
    raw.split(',').all(|part| part.trim().is_empty())
}

fn build_request_payload(
    it: &Value,
    is_4k: bool,
    seasons_raw: &str,
) -> Result<Value, &'static str> {
    let title = s_field(it, &["title", "name"]);
    let kind = norm_kind(it);
    let year = extract_year(it);
    let poster_url = tmdb_img(s_field(it, &["poster_url", "poster_path"]), "w342");
    let mut requested = Vec::new();
    // Only a blank field means all seasons. Never discard malformed entries.
    if kind == "tv" && !seasons_raw.trim().is_empty() {
        for value in seasons_raw.split(',') {
            match value.trim().parse::<i32>() {
                Ok(n) if n >= 0 => requested.push(n),
                _ => return Err("Enter season numbers separated by commas"),
            }
        }
    }
    let mut body = json!({
        "title": title,
        "kind": kind,
        "is_4k": is_4k,
    });
    if let Some(o) = body.as_object_mut() {
        if !requested.is_empty() {
            o.insert("season_numbers".into(), json!(requested));
        }
        match request_key(it) {
            Some(RequestKey::Tmdb(_, id)) => {
                o.insert("tmdb_id".into(), json!(id));
            }
            Some(RequestKey::Tvdb(id)) => {
                o.insert("tvdb_id".into(), json!(id));
                o.insert(
                    "external_id".into(),
                    json!(crate::api::fmt_pre("tvdb:", &id)),
                );
            }
            Some(RequestKey::Tvmaze(id)) => {
                o.insert(
                    "external_id".into(),
                    json!(crate::api::fmt_pre("tvmaze:", &id)),
                );
            }
            None => {}
        }
        if year > 0 {
            o.insert("year".into(), json!(year));
        }
        if !poster_url.is_empty() {
            o.insert("poster_url".into(), json!(poster_url));
        }
    }
    Ok(body)
}

fn request_limit(app: AppState, st: ReqState, kind: &str, is_4k: bool) -> Option<&'static str> {
    if is_admin(app) {
        None
    } else if st.quota.loading.get() {
        Some("Checking request limits…")
    } else if st.quota.error.get().is_some() {
        Some("Request limits unavailable")
    } else {
        st.quota.data.with(|q| request_blocked(q, kind, is_4k))
    }
}

fn request_blocked(q: &Value, kind: &str, is_4k: bool) -> Option<&'static str> {
    if q.is_null() {
        return Some("Request limits unavailable");
    }
    if !b_field(
        q,
        &[if is_4k {
            "can_request_4k"
        } else {
            "can_request"
        }],
    ) {
        return Some(if !is_4k && b_field(q, &["can_request_4k"]) {
            "Select 4K to request this title"
        } else {
            "Requests disabled for this account"
        });
    }
    let left = if kind == "tv" {
        "tv_remaining"
    } else {
        "movie_remaining"
    };
    (q.get(left).and_then(Value::as_u64) == Some(0)).then_some("Request limit reached")
}

fn track_title(app: AppState, st: ReqState, title: String) -> AnyView {
    d::btn("btn primary", "Track this title", move || {
        st.close_detail();
        app.request_filter.set(title.clone());
        app.navigate(Route::Requests(RequestsTab::Requests));
    })
}

fn request_scope(kind: &str, seasons: &str, is_4k: bool) -> String {
    let mut label = if kind == "movie" {
        "Movie".to_string()
    } else if seasons.trim().is_empty() {
        "TV series · All seasons".to_string()
    } else {
        crate::api::fmt_pre("TV series · Seasons ", seasons.trim())
    };
    if is_4k {
        label.push_str(" · 4K");
    }
    label
}

fn request_outcome(response: &Value) -> &'static str {
    match s_field(response, &["status"]) {
        "pending" => "Waiting for a manager to approve your request.",
        "approved" => "Approved. Check tracking for availability.",
        "processing" => "Your request is being processed. Follow progress in Tracking.",
        "available" => "This title is available.",
        "partially_available" => "Some episodes are available.",
        _ => "Check tracking for the latest status.",
    }
}

fn render_discover_detail_modal(app: AppState, st: ReqState) -> AnyView {
    d::show_if_boxed(
        Box::new(move || !app.incognito.get() && !st.selected_item.get().is_null()),
        Box::new(move || {
            let receipt_view = d::show_if_boxed(
                Box::new(move || st.receipt.get().is_some()),
                Box::new(move || {
                    d::dyn_v_boxed(Box::new(move || {
                        let receipt = st.receipt.get().unwrap_or_default();
                        let it = st.selected_item.get();
                        let title = s_field(&it, &["title", "name"]).to_string();
                        let year = extract_year(&it);
                        let heading = if year > 0 {
                            crate::api::sbuf!(title, " (", year, ")")
                        } else {
                            title.clone()
                        };
                        d::el(
                            "stack",
                            vec![
                                d::el_role(
                                    "modal-body stack request-receipt",
                                    "status",
                                    String::new(),
                                    false,
                                    vec![
                                        d::span_t("badge ok", "Request submitted".into()),
                                        d::h3_t("sensitive-text", heading),
                                        d::p_t("sensitive-text", receipt),
                                    ],
                                ),
                                d::el(
                                    "modal-foot",
                                    vec![
                                        d::btn("btn", "Back to Discover", move || {
                                            st.close_detail()
                                        }),
                                        track_title(app, st, title),
                                    ],
                                ),
                            ],
                        )
                    }))
                }),
            );

            let detail_view = d::show_if_boxed(
                Box::new(move || st.receipt.get().is_none()),
                Box::new(move || {
                    let hero_view = d::dyn_v_boxed(Box::new(move || {
                        let it = st.selected_item.get();
                        let title = s_field(&it, &["title", "name"]).to_string();
                        let year = extract_year(&it);
                        let kind = norm_kind(&it);
                        let poster_src =
                            tmdb_img(s_field(&it, &["poster_url", "poster_path"]), "w342");
                        let backdrop_src = tmdb_img(
                            s_field(&it, &["backdrop_url", "backdrop_path", "fanart_url"]),
                            "w780",
                        );
                        let vote = f_field(&it, &["vote_average"]);
                        let runtime = i_field(&it, &["runtime"]);
                        let seasons = i_field(&it, &["number_of_seasons"]);
                        let tmdb_status = s_field(&it, &["status"]).to_string();
                        let tagline = s_field(&it, &["tagline"]).to_string();
                        let quick = request_key(&it).and_then(|key| st.quick_status(key));
                        let mut monarr_status = discover_status(&it);
                        if can_quick_request(&monarr_status) {
                            match quick {
                                Some(QuickRequest::Submitting) => {
                                    monarr_status = "submitting".into()
                                }
                                Some(QuickRequest::Submitted) => monarr_status = "requested".into(),
                                None => {}
                            }
                        }
                        let genres: Vec<String> = arr_field(&it, &["genres"])
                            .iter()
                            .filter_map(|g| {
                                g.as_str()
                                    .or_else(|| g.get("name").and_then(Value::as_str))
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(ToOwned::to_owned)
                            })
                            .take(6)
                            .collect();
                        let heading = if year > 0 {
                            crate::api::sbuf!(title, " (", year, ")")
                        } else {
                            title.clone()
                        };
                        let runtime_lbl = if kind == "tv" && seasons > 0 {
                            crate::api::sbuf!(
                                seasons,
                                " Season",
                                if seasons == 1 { "" } else { "s" }
                            )
                        } else if runtime > 0 {
                            fmt_runtime(runtime)
                        } else {
                            String::new()
                        };
                        let mut hero_kids = Vec::new();
                        if !backdrop_src.is_empty() {
                            hero_kids.push(d::img(
                                "req-detail-backdrop",
                                backdrop_src,
                                String::new(),
                                false,
                            ));
                        }
                        if poster_src.is_empty() {
                            hero_kids.push(d::div_t(
                                "req-detail-poster poster-fallback sensitive-text",
                                title.clone(),
                            ));
                        } else {
                            hero_kids.push(d::img("req-detail-poster", poster_src, title, false));
                        }
                        let mut meta_badges = vec![d::span_t(
                            "badge accent",
                            if kind == "tv" {
                                "TV Series".to_string()
                            } else {
                                "Movie".to_string()
                            },
                        )];
                        if vote > 0.0 {
                            meta_badges.push(d::span_t(
                                "badge info",
                                crate::api::fmt_pre("★ ", &(fmt_fixed1(vote))),
                            ));
                        }
                        if !runtime_lbl.is_empty() {
                            meta_badges.push(d::span_t("badge", runtime_lbl));
                        }
                        let original = d::original_language(&it);
                        if !original.is_empty() {
                            meta_badges.push(d::span_t(
                                "badge",
                                crate::api::fmt_pre("Original · ", &original),
                            ));
                        }
                        if !tmdb_status.is_empty() {
                            meta_badges.push(d::span_t("badge", tmdb_status));
                        }
                        meta_badges.push(d::status_badge(
                            request_status_tone(&monarr_status),
                            modal_status_label(&monarr_status).to_string(),
                        ));
                        let mut head_meta = vec![
                            d::el(
                                "row",
                                vec![
                                    d::h3_t("sensitive-text", heading),
                                    d::btn_dis_fn(
                                        "btn sm",
                                        "Close",
                                        Box::new(move || st.req_submitting.get()),
                                        "",
                                        Box::new(move || st.close_detail()),
                                    ),
                                ],
                            ),
                            d::el("flex wrap", meta_badges),
                        ];
                        if !tagline.is_empty() {
                            head_meta.push(d::div_t("req-detail-tagline sensitive-text", tagline));
                        }
                        if !genres.is_empty() {
                            let genre_badges =
                                genres.into_iter().map(|g| d::span_t("badge", g)).collect();
                            head_meta.push(d::el("flex wrap", genre_badges));
                        }
                        hero_kids.push(d::el("req-detail-head-meta", head_meta));
                        d::el("req-detail-hero", hero_kids)
                    }));

                    let overview_and_links = d::dyn_v_boxed(Box::new(move || {
                        let it = st.selected_item.get();
                        let title_req = s_field(&it, &["title", "name"]).to_string();
                        let kind = norm_kind(&it);
                        let tmdb_id = tmdb_id_of(&it);
                        let overview = s_field(&it, &["overview", "description"]).to_string();
                        let catalog_item_id = s_field(&it, &["catalog_item_id"]).to_string();
                        let imdb_raw = {
                            let top = s_field(&it, &["imdb_id"]);
                            if !top.is_empty() {
                                top.to_string()
                            } else {
                                it.pointer("/external_ids/imdb_id")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string()
                            }
                        };
                        let imdb_id = valid_imdb_id(&imdb_raw);
                        let quick = request_key(&it).and_then(|key| st.quick_status(key));
                        let mut monarr_status = discover_status(&it);
                        if can_quick_request(&monarr_status) {
                            match quick {
                                Some(QuickRequest::Submitting) => {
                                    monarr_status = "submitting".into()
                                }
                                Some(QuickRequest::Submitted) => monarr_status = "requested".into(),
                                None => {}
                            }
                        }
                        let is_available = monarr_status == "available";
                        let tracked =
                            matches!(monarr_status.as_str(), "tracking" | "waiting_release");
                        let already_queued = tracked
                            || quick == Some(QuickRequest::Submitted)
                            || matches!(
                                monarr_status.as_str(),
                                "pending" | "approved" | "processing"
                            );
                        let mut link_kids = Vec::new();
                        if kind == "tv"
                            && is_admin(app)
                            && app.module_active("media-feeds")
                            && !title_req.trim().is_empty()
                        {
                            let title = title_req.clone();
                            link_kids.push(d::btn_dis_fn(
                                "btn xs",
                                "Find YouTube channels",
                                Box::new(move || st.req_submitting.get()),
                                "",
                                Box::new(move || {
                                    st.close_detail();
                                    app.find_youtube_channels(&title);
                                }),
                            ));
                        }
                        if tmdb_id > 0 {
                            link_kids.push(d::ext_link(
                                "btn xs",
                                crate::api::sbuf!(
                                    "https://www.themoviedb.org/",
                                    kind,
                                    "/",
                                    tmdb_id
                                ),
                                "TMDB",
                            ));
                        }
                        if let Some(id) = imdb_id {
                            link_kids.push(d::ext_link(
                                "btn xs",
                                crate::api::fmt_wrap("https://www.imdb.com/title/", &(id), "/"),
                                "IMDb",
                            ));
                        }
                        if !catalog_item_id.is_empty() && is_admin(app) {
                            let cid_open = catalog_item_id.clone();
                            link_kids.push(d::btn_boxed(
                                "btn xs",
                                "Open in Library".to_string(),
                                false,
                                Box::new(move || {
                                    st.close_detail();
                                    app.detail_target.set(Some(DetailTarget {
                                        item_id: cid_open.clone(),
                                        initial_tab: "overview".to_string(),
                                    }));
                                }),
                            ));
                        }
                        if already_queued && kind == "tv" {
                            link_kids.push(track_title(app, st, title_req));
                        }
                        let portal_play =
                            portal_media_action(can_play_portal(app), &it, &catalog_item_id);
                        if let Some(act) = portal_play.clone() {
                            link_kids.push(render_portal_media_btn("btn xs primary", act));
                        }
                        if is_available {
                            let destination = if portal_play.is_some() {
                                "Available in the library — open it right in your browser."
                            } else if b_field(&it, &["available_on_plex"]) {
                                "Available on Plex. Open Plex and search for this title."
                            } else {
                                "Available in the library. Search for this title in your media player."
                            };
                            link_kids.push(d::p_t("request-destination", destination.into()));
                        }
                        let mut body = vec![d::p_t(
                            "req-detail-overview sensitive-text",
                            if overview.is_empty() {
                                "No synopsis available.".to_string()
                            } else {
                                overview
                            },
                        )];
                        let original = d::original_language(&it);
                        let spoken = spoken_languages(&it, &original);
                        if !spoken.is_empty() {
                            let label = if original.is_empty() {
                                "Spoken languages"
                            } else {
                                "Also spoken"
                            };
                            body.push(d::p_t(
                                "field-hint brk-word",
                                crate::api::sbuf!(label, " · ", spoken.join(", ")),
                            ));
                        }
                        body.push(d::el("req-detail-links", link_kids));
                        d::el("stack", body)
                    }));

                    let seasons_field = d::show_if_boxed(
                        Box::new(move || {
                            st.selected_item.with(|it| norm_kind(it) == "tv")
                                && (is_admin(app)
                                    || st.quota.data.with(|q| {
                                        b_field(q, &["can_request"])
                                            || b_field(q, &["can_request_4k"])
                                    }))
                        }),
                        Box::new(move || {
                            let additional_now = move || {
                                let it = st.selected_item.get();
                                let quick = request_key(&it).and_then(|key| st.quick_status(key));
                                let mut ms = discover_status(&it);
                                if can_quick_request(&ms) {
                                    match quick {
                                        Some(QuickRequest::Submitting) => ms = "submitting".into(),
                                        Some(QuickRequest::Submitted) => ms = "requested".into(),
                                        None => {}
                                    }
                                }
                                let is_available = ms == "available";
                                let already_queued = matches!(
                                    ms.as_str(),
                                    "tracking"
                                        | "waiting_release"
                                        | "pending"
                                        | "approved"
                                        | "processing"
                                ) || quick == Some(QuickRequest::Submitted);
                                let q4k = st.req_is_4k.get();
                                let taken = if q4k {
                                    b_field(&it, &["queued_4k"])
                                } else {
                                    quick == Some(QuickRequest::Submitted)
                                        || it
                                            .get("queued_hd")
                                            .and_then(Value::as_bool)
                                            .unwrap_or(already_queued)
                                };
                                (is_available || already_queued) && taken
                            };
                            view! {
                        <div class="field">
                            <label>{move || if additional_now() { "Additional seasons (required)" } else { "Seasons" }}</label>
                            <input
                                type="text"
                                aria-label="Seasons"
                                placeholder=move || if additional_now() { "Enter season numbers, e.g. 3, 4" } else { "Leave blank for all, or enter 1, 3, 4" }
                                prop:value=move || st.req_seasons.get()
                                on:input=move |ev| st.req_seasons.set(event_target_value(&ev))
                            />
                        </div>
                    }
                    .into_any()
                        }),
                    );

                    let four_k_field = d::show_if_boxed(
                        Box::new(move || {
                            st.quota.data.with(|q| b_field(q, &["can_request_4k"])) || is_admin(app)
                        }),
                        Box::new(move || {
                            d::checkbox_row("check-row", "Request 4K quality", st.req_is_4k)
                        }),
                    );

                    let body = d::el(
                        "modal-body",
                        vec![
                            d::show_if_boxed(
                                Box::new(move || st.detail_loading.get()),
                                Box::new(|| {
                                    d::div_t("field-hint", "Loading TMDB details...".to_string())
                                }),
                            ),
                            d::show_if_boxed(
                                Box::new(move || !st.detail_err.get().is_empty()),
                                Box::new(move || d::div_t("field-hint", st.detail_err.get())),
                            ),
                            overview_and_links,
                            seasons_field,
                            four_k_field,
                        ],
                    );

                    let foot_action = d::dyn_v_boxed(Box::new(move || {
                        let it = st.selected_item.get();
                        let kind = norm_kind(&it);
                        let title_req = s_field(&it, &["title", "name"]).to_string();
                        let quick = request_key(&it).and_then(|key| st.quick_status(key));
                        let mut monarr_status = discover_status(&it);
                        if can_quick_request(&monarr_status) {
                            match quick {
                                Some(QuickRequest::Submitting) => {
                                    monarr_status = "submitting".into()
                                }
                                Some(QuickRequest::Submitted) => monarr_status = "requested".into(),
                                None => {}
                            }
                        }
                        let is_available = monarr_status == "available";
                        let already_queued = matches!(
                            monarr_status.as_str(),
                            "tracking" | "waiting_release" | "pending" | "approved" | "processing"
                        ) || quick == Some(QuickRequest::Submitted);
                        let selected_4k = st.req_is_4k.get();
                        let quality_taken = if selected_4k {
                            b_field(&it, &["queued_4k"])
                        } else {
                            quick == Some(QuickRequest::Submitted)
                                || it
                                    .get("queued_hd")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(already_queued)
                        };
                        let is_requested =
                            (already_queued || is_available) && quality_taken && kind != "tv";
                        let additional =
                            kind == "tv" && (is_available || already_queued) && quality_taken;
                        let blocked = request_limit(app, st, kind, selected_4k);
                        if quick == Some(QuickRequest::Submitting) {
                            d::btn_dis("btn", "Requesting…".into(), true, || {})
                        } else if is_available && !selected_4k && kind != "tv" {
                            d::empty()
                        } else if monarr_status == "unknown" || is_requested {
                            track_title(app, st, title_req)
                        } else if st.quota.data.with(browse_only) {
                            d::div_s(
                                "field-hint",
                                "Browse only. Ask the server owner for request access.",
                            )
                        } else if let Some(reason) = blocked {
                            d::div_s("field-hint", reason)
                        } else {
                            let selection = st.detail_epoch.get_untracked();
                            d::btn_busy_dis(
                                "btn primary",
                                "Submit Request",
                                "Submitting...",
                                Box::new(move || st.req_submitting.get()),
                                Box::new(move || {
                                    st.req_submitting.get()
                                        || (additional
                                            && st.req_seasons.with(|s| missing_seasons(s)))
                                }),
                                Box::new(move || {
                                    if app.incognito.get_untracked()
                                        || st.req_submitting.get_untracked()
                                        || st.detail_epoch.get_untracked() != selection
                                    {
                                        return;
                                    }
                                    let seasons = st.req_seasons.get_untracked();
                                    if additional && missing_seasons(&seasons) {
                                        app.toast("warn", "Enter the additional seasons you need.");
                                        return;
                                    }
                                    let it_now = st.selected_item.get_untracked();
                                    let sel_4k = st.req_is_4k.get_untracked();
                                    let body =
                                        match build_request_payload(&it_now, sel_4k, &seasons) {
                                            Ok(b) => b,
                                            Err(msg) => {
                                                app.toast("danger", msg);
                                                return;
                                            }
                                        };
                                    let scope = request_scope(kind, &seasons, sel_4k);
                                    st.req_submitting.set(true);
                                    run_api(
                                        "POST",
                                        "/api/v1/request".to_string(),
                                        body,
                                        Box::new(move |response| {
                                            if st.detail_epoch.try_get_untracked()
                                                == Some(selection)
                                            {
                                                let outcome = request_outcome(&response);
                                                st.receipt.set(Some(crate::api::sbuf!(
                                                    scope, " · ", outcome
                                                )));
                                            } else {
                                                app.toast("ok", "Request submitted");
                                            }
                                            app.trigger_refresh();
                                        }),
                                        Box::new(move |e| app.toast("danger", e)),
                                        Some(Box::new(move || {
                                            if st.detail_epoch.try_get_untracked()
                                                == Some(selection)
                                            {
                                                st.req_submitting.set(false);
                                            }
                                        })),
                                    );
                                }),
                            )
                        }
                    }));

                    let foot = d::el(
                        "modal-foot",
                        vec![
                            d::btn_dis_fn(
                                "btn",
                                "Back to Discover",
                                Box::new(move || st.req_submitting.get()),
                                "",
                                Box::new(move || st.close_detail()),
                            ),
                            foot_action,
                        ],
                    );

                    d::el("stack", vec![hero_view, body, foot])
                }),
            );

            detail_modal_shell(
                Box::new(move || {
                    if !st.req_submitting.get_untracked() {
                        st.close_detail();
                    }
                }),
                vec![receipt_view, detail_view],
            )
        }),
    )
}

fn busy_btn(
    cls: &'static str,
    idle_lbl: &'static str,
    busy_lbl: &'static str,
    busy_key: &'static str,
    busy_sig: RwSignal<Option<&'static str>>,
    cb: Box<dyn Fn()>,
) -> AnyView {
    d::btn_busy_dis(
        cls,
        idle_lbl,
        busy_lbl,
        Box::new(move || busy_sig.get() == Some(busy_key)),
        Box::new(move || busy_sig.get().is_some()),
        cb,
    )
}

fn render_email_feedback(fb_sig: RwSignal<Value>) -> AnyView {
    d::dyn_v_boxed(Box::new(move || {
        let fb = fb_sig.get();
        if fb.is_null() {
            return d::empty();
        }
        let cls = match s_field(&fb, &["tone"]) {
            "ok" => "banner ok stack",
            "danger" => "banner danger stack",
            "warn" => "banner warn stack",
            _ => "banner info stack",
        };
        let title = s_field(&fb, &["title"]).to_string();
        let detail = s_field(&fb, &["detail"]).to_string();
        let checks = arr_field(&fb, &["checks"]).to_vec();

        let mut head = vec![d::strong_t(title)];
        if !detail.is_empty() {
            head.push(d::span_t("field-hint sensitive-text", detail));
        }
        let mut kids = vec![d::el("row w-full", head)];
        if !checks.is_empty() {
            let check_rows = checks
                .into_iter()
                .map(|c| {
                    let ok = b_field(&c, &["ok"]);
                    let lbl = s_field(&c, &["label", "name"]).to_string();
                    let det = s_field(&c, &["detail"]).to_string();
                    let mut row = vec![
                        d::status_badge(
                            if ok { "ok" } else { "danger" },
                            if ok {
                                "PASS".to_string()
                            } else {
                                "FAIL".to_string()
                            },
                        ),
                        d::strong_t(lbl),
                    ];
                    if !det.is_empty() {
                        row.push(d::span_t("field-hint sensitive-text", det));
                    }
                    d::el("flex wrap fs-125", row)
                })
                .collect();
            kids.push(d::el("stack w-full g-6", check_rows));
        }
        d::el_role(cls, "status", String::new(), false, kids)
    }))
}

fn set_email_feedback(fb: RwSignal<Value>, tone: &'static str, title: &'static str, detail: &str) {
    let _ = fb.try_set(json!({
        "tone": tone,
        "title": title,
        "detail": detail,
    }));
}

#[allow(clippy::too_many_arguments)]
fn run_email_api(
    app: AppState,
    email_busy: RwSignal<Option<&'static str>>,
    email_feedback: RwSignal<Value>,
    busy_key: &'static str,
    pending_title: &'static str,
    err_title: &'static str,
    method: &'static str,
    ep: &'static str,
    body: Value,
    on_ok: Box<dyn FnOnce(Value)>,
) {
    email_busy.set(Some(busy_key));
    email_feedback.set(json!({ "tone": "info", "title": pending_title }));
    run_api(
        method,
        ep.to_string(),
        body,
        on_ok,
        Box::new(move |msg| {
            set_email_feedback(email_feedback, "danger", err_title, &msg);
            app.toast("danger", msg);
        }),
        Some(Box::new(move || {
            let _ = email_busy.try_set(None);
        })),
    );
}

fn valid_port(raw: &str) -> Option<u16> {
    raw.trim().parse::<u16>().ok().filter(|p| *p != 0)
}

fn delivery_status(row: &Value) -> (&'static str, &'static str, &'static str) {
    match s_field(row, &["status"]) {
        "sent" => ("Delivered", "badge ok", ""),
        "retrying" if !s_field(row, &["retry_at"]).is_empty() => (
            "Retry scheduled",
            "badge info",
            "Monarr will try again automatically.",
        ),
        "dry_run" => ("Preview", "badge", "No message was sent."),
        "failed" => (
            "Delivery failed",
            "badge danger",
            "Check the channel settings before testing again.",
        ),
        "revoked" | "suppressed_opt_out" | "suppressed" => (
            "Skipped",
            "badge",
            "The recipient or channel no longer accepts this alert.",
        ),
        "rate_limited" => (
            "Rate limited",
            "badge warn",
            "The channel has reached its sending limit.",
        ),
        _ => (
            "Delivery uncertain",
            "badge warn",
            "Check the destination before sending again.",
        ),
    }
}

fn delivery_history(app: AppState, history: PortalRead) -> AnyView {
    let summary = d::dyn_v_boxed(Box::new(move || {
        let (checks, scheduled) = history.data.with(|data| {
            let mut checks = 0;
            let mut scheduled = 0;
            for row in arr_field(data, &["deliveries"]) {
                match delivery_status(row).0 {
                    "Delivery uncertain" | "Delivery failed" => checks += 1,
                    "Retry scheduled" => scheduled += 1,
                    _ => {}
                }
            }
            (checks, scheduled)
        });
        let mut title = "Recent deliveries".to_string();
        if checks > 0 {
            title.push_str(&format!(" · {checks} to check"));
        }
        if scheduled > 0 {
            title.push_str(&format!(" · {scheduled} scheduled"));
        }
        if history.error.get().is_some() {
            title.push_str(" · History unavailable");
        }
        d::strong_t(title)
    }));
    let body = d::dyn_v_boxed(Box::new(move || {
        let data = match portal_response(app, history, "Loading delivery history…") {
            Ok(data) => data,
            Err(view) => return view,
        };
        let rows = arr_field(&data, &["deliveries"]);
        if rows.is_empty() {
            return d::div_s("field-hint", "Channel tests and alerts will appear here.");
        }
        let masked = app.incognito.get();
        let mut items = Vec::new();
        for row in rows {
            let (label, tone, help) = delivery_status(row);
            let channel = if masked {
                "Notification"
            } else {
                s_field(row, &["channel_name", "channel_kind"])
            };
            let when = if label == "Retry scheduled" {
                format!(
                    "Next attempt · {}",
                    crate::api::short_iso_time(s_field(row, &["retry_at"]))
                )
            } else {
                crate::api::short_iso_time(s_field(
                    row,
                    &["delivered_at", "last_attempt_at", "created_at"],
                ))
            };
            let mut detail = vec![
                d::strong_t(channel.to_string()),
                d::div_t("field-hint", when),
            ];
            if !help.is_empty() {
                detail.push(d::div_s("field-hint", help));
            }
            items.push(d::el2(
                "subbox row",
                d::el("mw-0 f-1", detail),
                d::span_t(tone, label.into()),
            ));
        }
        d::el("stack", items)
    }));
    d::details_box("card", "card-title", summary, vec![body])
}

pub(crate) fn render_notifications_workspace(app: AppState) -> AnyView {
    let email_st = d::sig_null();
    let email_error = d::sig_bool(false);
    let email_busy = RwSignal::new(Option::<&'static str>::None);
    let email_feedback = d::sig_null();
    let em_enabled = d::sig_bool(false);
    let em_notify = d::sig_bool(true);
    let em_mode = d::sig_str("capmail");
    let em_addr = d::sig_str("");
    let em_name = d::sig_str("");
    let em_to = d::sig_str("");
    let em_user = d::sig_str("");
    let em_pass = d::sig_str("");
    let em_smtp_host = d::sig_str("");
    let em_smtp_port = d::sig_str("587");
    let em_smtp_tls = d::sig_bool(true);
    let em_in_proto = d::sig_str("imap");
    let em_in_host = d::sig_str("");
    let em_in_port = d::sig_str("993");
    let em_in_tls = d::sig_bool(true);
    let em_mm_url = d::sig_str("");
    let em_mm_domain = d::sig_str("");
    let em_mm_tok = d::sig_str("");

    let send_to = d::sig_str("");
    let send_subj = d::sig_str("Monarr Test Alert");
    let send_body = d::sig_str("Test notification from Monarr.");

    let channels = PortalRead::new();
    let history = PortalRead::new();
    let channel_epoch = RwSignal::new(0u64);
    let editor = channels::Editor::new();
    let ch_action_busy_id = RwSignal::new(Option::<String>::None);
    let email_revision = RwSignal::new(0u64);
    let email_dirty = d::sig_bool(false);
    let email_epoch = RwSignal::new(0u64);
    let local_tick = RwSignal::new(0u64);

    let hydrate_email = move |v: &Value| {
        if email_st.is_disposed() {
            return;
        }
        email_dirty.set(false);
        email_error.set(false);
        em_enabled.set(b_field(v, &["enabled"]));
        em_notify.set(b_field(v, &["notify_on_events"]));
        let m = s_field(v, &["mode"]);
        let blank = !b_field(v, &["enabled"])
            && !b_field(v, &["has_password"])
            && !b_field(
                v,
                &[
                    "has_capmail_provision_token",
                    "has_muddlemail_provision_token",
                ],
            )
            && ["address", "smtp_host", "capmail_url", "muddlemail_url"]
                .iter()
                .all(|key| s_field(v, &[*key]).trim().is_empty());
        if blank {
            em_mode.set("imap_pop".into());
        } else if !m.is_empty() {
            em_mode.set(if m.eq_ignore_ascii_case("imap_pop") {
                "imap_pop".into()
            } else {
                "capmail".into()
            });
        }
        em_addr.set(s_field(v, &["address"]).to_string());
        em_name.set(s_field(v, &["display_name"]).to_string());
        em_to.set(join_str_arr(v, &["notify_to"]));
        em_user.set(s_field(v, &["username"]).to_string());
        em_smtp_host.set(s_field(v, &["smtp_host"]).to_string());
        let sp = i_field(v, &["smtp_port"]);
        if sp > 0 {
            em_smtp_port.set(sp.to_string());
        }
        em_smtp_tls.set(b_field(v, &["smtp_tls"]));
        let proto = if s_field(v, &["incoming_protocol"]) == "pop3" {
            "pop3"
        } else {
            "imap"
        };
        em_in_proto.set(proto.to_string());
        if proto == "pop3" {
            em_in_host.set(s_field(v, &["pop3_host"]).to_string());
            let pp = i_field(v, &["pop3_port"]);
            if pp > 0 {
                em_in_port.set(pp.to_string());
            }
            em_in_tls.set(b_field(v, &["pop3_tls"]));
        } else {
            em_in_host.set(s_field(v, &["imap_host"]).to_string());
            let ipo = i_field(v, &["imap_port"]);
            if ipo > 0 {
                em_in_port.set(ipo.to_string());
            }
            em_in_tls.set(b_field(v, &["imap_tls"]));
        }
        em_mm_url.set(s_field(v, &["capmail_url", "muddlemail_url"]).to_string());
        em_mm_domain.set(s_field(v, &["capmail_domain", "muddlemail_domain"]).to_string());
        email_st.set(v.clone());
    };

    Effect::new(move |_| {
        let _t = app.refresh_tick.get();
        if email_dirty.get_untracked() || email_busy.get_untracked().is_some() {
            return;
        }
        email_error.set(false);
        email_epoch.update(|id| *id += 1);
        let epoch = email_epoch.get_untracked();
        fetch_json(
            "/api/v1/email/status".to_string(),
            Box::new(move |v| {
                if email_epoch.try_get_untracked() == Some(epoch) && !email_dirty.get_untracked() {
                    hydrate_email(&v);
                }
            }),
            Some(Box::new(move |e| {
                if email_epoch.try_get_untracked() == Some(epoch) {
                    email_error.set(true);
                    app.toast(
                        "danger",
                        crate::api::fmt_pre("Couldn’t load email settings. ", &(e)),
                    );
                }
            })),
            None,
        );
    });

    Effect::new(move |_| {
        let _t = app.refresh_tick.get();
        let _lt = local_tick.get();
        channel_epoch.update(|e| *e += 1);
        if app.module_active("notifications") {
            read_portal(
                "/api/v1/notifications/channels".into(),
                channels,
                channel_epoch,
            );
            read_portal(
                "/api/v1/notifications/deliveries?limit=12".into(),
                history,
                channel_epoch,
            );
        } else {
            history.reset();
            channels.reset();
        }
    });

    let save_email = move || {
        if email_st.with_untracked(Value::is_null) || email_error.get_untracked() {
            return;
        }
        let mode = em_mode.get_untracked();
        let proto = em_in_proto.get_untracked();
        let capmail = mode == "capmail";
        if em_enabled.get_untracked() {
            let saved = email_st.get_untracked();
            let problem = if em_addr.get_untracked().trim().is_empty()
                && em_user.get_untracked().trim().is_empty()
            {
                Some("Enter a sender address.")
            } else if capmail && !b_field(&saved, &["has_password"]) {
                Some("Create and enable your CapMail mailbox first, or save these settings with email off.")
            } else if !capmail && em_smtp_host.get_untracked().trim().is_empty() {
                Some("Enter the outgoing SMTP server.")
            } else if !b_field(&saved, &["has_password"]) && em_pass.get_untracked().is_empty() {
                Some("Enter your mailbox password.")
            } else {
                None
            };
            if let Some(problem) = problem {
                set_email_feedback(email_feedback, "warn", "Email setup is incomplete", problem);
                return;
            }
        }
        let (smtp_port, in_port) = if capmail {
            (
                valid_port(&em_smtp_port.get_untracked()).unwrap_or(587),
                valid_port(&em_in_port.get_untracked()).unwrap_or(993),
            )
        } else {
            let Some(sp) = valid_port(&em_smtp_port.get_untracked()) else {
                set_email_feedback(
                    email_feedback,
                    "danger",
                    "Invalid SMTP port",
                    "Enter a whole number from 1 to 65535",
                );
                return;
            };
            let Some(ip) = valid_port(&em_in_port.get_untracked()) else {
                set_email_feedback(
                    email_feedback,
                    "danger",
                    "Invalid incoming port",
                    "Enter a whole number from 1 to 65535",
                );
                return;
            };
            (sp, ip)
        };
        email_epoch.update(|id| *id += 1);
        let revision = email_revision.get_untracked();
        let smtp_host = em_smtp_host.get_untracked().trim().to_string();
        let in_host = em_in_host.get_untracked().trim().to_string();
        let mm_url = em_mm_url.get_untracked().trim().to_string();
        let mm_domain = em_mm_domain.get_untracked().trim().to_string();

        let mut body = json!({
            "enabled": em_enabled.get_untracked(),
            "notify_on_events": em_notify.get_untracked(),
            "mode": mode,
            "address": em_addr.get_untracked().trim(),
            "display_name": em_name.get_untracked().trim(),
            "notify_to": split_csv(&em_to.get_untracked()),
        });
        if let Some(obj) = body.as_object_mut() {
            if capmail {
                obj.insert("capmail_url".into(), json!(mm_url));
                obj.insert("capmail_domain".into(), json!(mm_domain));
            } else {
                obj.insert("username".into(), json!(em_user.get_untracked().trim()));
                obj.insert("smtp_host".into(), json!(smtp_host));
                obj.insert("smtp_port".into(), json!(smtp_port));
                obj.insert("smtp_tls".into(), json!(em_smtp_tls.get_untracked()));
                obj.insert("incoming_protocol".into(), json!(proto));
                if proto == "pop3" {
                    obj.insert("pop3_host".into(), json!(in_host));
                    obj.insert("pop3_port".into(), json!(in_port));
                    obj.insert("pop3_tls".into(), json!(em_in_tls.get_untracked()));
                } else {
                    obj.insert("imap_host".into(), json!(in_host));
                    obj.insert("imap_port".into(), json!(in_port));
                    obj.insert("imap_tls".into(), json!(em_in_tls.get_untracked()));
                }
            }
            let pw = em_pass.get_untracked();
            if !pw.is_empty() {
                obj.insert("password".into(), json!(pw));
            }
        }
        if capmail {
            insert_nonempty_str(
                &mut body,
                "capmail_provision_token",
                &em_mm_tok.get_untracked(),
            );
        }
        run_email_api(
            app,
            email_busy,
            email_feedback,
            "save",
            "Saving email configuration...",
            "Save failed",
            "PUT",
            "/api/v1/email/config",
            body,
            Box::new(move |v| {
                if email_revision.try_get_untracked() == Some(revision) {
                    em_pass.set(String::new());
                    em_mm_tok.set(String::new());
                    hydrate_email(&v);
                }
                let detail = crate::api::sbuf!(
                    "Mode: ",
                    s_field(&v, &["mode"]),
                    " · From: ",
                    s_field(&v, &["address"])
                );
                set_email_feedback(email_feedback, "ok", "Email configuration saved", &detail);
                app.toast("ok", "Email configuration saved");
            }),
        );
    };

    let mode_panel = d::dyn_v_boxed(Box::new(move || {
        if em_mode.get() == "capmail" {
            let st_val = email_st.get();
            let has_tok = b_field(
                &st_val,
                &[
                    "has_capmail_provision_token",
                    "has_muddlemail_provision_token",
                ],
            );
            let tok_lbl = if has_tok {
                "Provisioning token (leave blank to keep the saved token)"
            } else {
                "CapMail Provisioning Token"
            };
            d::el(
                "subbox stack",
                vec![
                    d::el(
                        "provider-onboard",
                        vec![
                            d::el(
                                "mw-0",
                                vec![
                                    d::strong_t("Create a mailbox with CapMail".into()),
                                    d::div_t(
                                        "field-hint",
                                        "Use a provisioning token for this domain without mail read or send permissions. Creating the mailbox saves these settings and enables email immediately.".into(),
                                    ),
                                ],
                            ),
                            d::btn("btn xs", "Use muddlEmail server", move || {
                                em_mode.set("capmail".into());
                                em_mm_url.set("https://mail.muddlemail.com".into());
                                email_dirty.set(true);
                                email_revision.update(|n| *n += 1);
                            }),
                        ],
                    ),
                    d::el(
                        "two-col",
                        vec![
                            d::field_input_ty(
                                "CapMail Server URL",
                                "url",
                                "https://mail.muddlemail.com",
                                em_mm_url,
                            ),
                            d::field_input_ty("Domain (optional)", "text", "From the sender address", em_mm_domain),
                        ],
                    ),
                    d::field_input_ty(
                        tok_lbl,
                        "password",
                        "Domain-scoped CapMail MCP token",
                        em_mm_tok,
                    ),
                    busy_btn(
                        "btn sm",
                        "Create mailbox and enable email",
                        "Provisioning...",
                        "provision",
                        email_busy,
                        Box::new(move || {
                            if !em_addr.get_untracked().contains('@') || em_mm_url.get_untracked().trim().is_empty()
                                || (!has_tok && em_mm_tok.get_untracked().trim().is_empty()) {
                                set_email_feedback(email_feedback, "warn", "Check your mailbox details", "Enter a sender address, CapMail server URL and provisioning token.");
                                return;
                            }
                            let mut payload = json!({
                                "notify_to": split_csv(&em_to.get_untracked()),
                                "notify_on_events": em_notify.get_untracked(),
                                "display_name": em_name.get_untracked().trim(),
                                "capmail_url": em_mm_url.get_untracked().trim(),
                                "capmail_domain": em_mm_domain.get_untracked().trim(),
                                "address": em_addr.get_untracked().trim(),
                            });
                            insert_nonempty_str(
                                &mut payload,
                                "capmail_provision_token",
                                &em_mm_tok.get_untracked(),
                            );
                            if !em_pass.get_untracked().is_empty() {
                                payload["password"] = json!(em_pass.get_untracked());
                            }
                            email_epoch.update(|id| *id += 1);
                            let revision = email_revision.get_untracked();
                            run_email_api(
                                app,
                                email_busy,
                                email_feedback,
                                "provision",
                                "Provisioning CapMail mailbox...",
                                "CapMail provisioning failed",
                                "POST",
                                "/api/v1/email/provision",
                                payload,
                                Box::new(move |v| {
                                    let em = v.get("email").unwrap_or(&v);
                                    if email_revision.try_get_untracked() == Some(revision) {
                                        em_mm_tok.set(String::new());
                                        em_pass.set(String::new());
                                        hydrate_email(em);
                                    }
                                    let addr = s_field(em, &["address"]);
                                    let smtp = s_field(em, &["smtp_host"]);
                                    let imap = s_field(em, &["imap_host"]);
                                    let summary = crate::api::sbuf!(
                                        "Mailbox: ",
                                        addr,
                                        " · IMAP: ",
                                        imap,
                                        " · SMTP: ",
                                        smtp
                                    );
                                    set_email_feedback(
                                        email_feedback,
                                        "ok",
                                        "CapMail mailbox provisioned",
                                        &summary,
                                    );
                                    app.toast("ok", crate::api::fmt_pre("Provisioned ", &(addr)));
                                }),
                            );
                        }),
                    ),
                ],
            )
        } else {
            d::el(
                "subbox stack",
                vec![
                    d::el(
                        "two-col",
                        vec![
                            d::field_input_ty(
                                "SMTP Host",
                                "text",
                                "smtp.example.com",
                                em_smtp_host,
                            ),
                            d::field_input_ty("SMTP Port", "number", "587", em_smtp_port),
                        ],
                    ),
                    d::checkbox_row("check-row", "Use TLS for outgoing mail", em_smtp_tls),
                    d::details_box(
                        "debug-raw",
                        "",
                        d::text("Incoming mail (optional)"),
                        vec![
                            d::div_s(
                                "field-hint",
                                "Sending alerts only requires outgoing mail settings.",
                            ),
                            d::el2(
                                "two-col",
                                d::labelled_control(
                                    "Protocol",
                                    d::select_ex(
                                        "",
                                        "",
                                        "Incoming mail protocol",
                                        Box::new(move || em_in_proto.get()),
                                        Box::new(move |proto| {
                                            if proto == em_in_proto.get_untracked() {
                                                return;
                                            }
                                            let st = email_st.get_untracked();
                                            let (host, port, tls, default) = if proto == "pop3" {
                                                ("pop3_host", "pop3_port", "pop3_tls", 995)
                                            } else {
                                                ("imap_host", "imap_port", "imap_tls", 993)
                                            };
                                            em_in_proto.set(proto);
                                            em_in_host.set(s_field(&st, &[host]).to_string());
                                            let stored = i_field(&st, &[port]);
                                            em_in_port.set(
                                                if stored > 0 { stored } else { default }
                                                    .to_string(),
                                            );
                                            em_in_tls.set(
                                                st.get(tls)
                                                    .and_then(Value::as_bool)
                                                    .unwrap_or(true),
                                            );
                                        }),
                                        Box::new(|| {
                                            vec![
                                                ("imap".into(), "IMAP".into()),
                                                ("pop3".into(), "POP3".into()),
                                            ]
                                        }),
                                    ),
                                ),
                                d::field_input_ty(
                                    "Incoming server",
                                    "text",
                                    "imap.example.com",
                                    em_in_host,
                                ),
                            ),
                            d::el2(
                                "two-col",
                                d::field_input_ty("Incoming port", "number", "993", em_in_port),
                                d::checkbox_row(
                                    "check-row",
                                    "Use TLS for incoming mail",
                                    em_in_tls,
                                ),
                            ),
                        ],
                    ),
                ],
            )
        }
    }));

    let test_connection = busy_btn(
        "btn sm",
        "Test connection",
        "Testing...",
        "test",
        email_busy,
        Box::new(move || {
            run_email_api(
                app,
                email_busy,
                email_feedback,
                "test",
                "Testing email connection...",
                "Connection test failed",
                "POST",
                "/api/v1/email/test",
                json!({}),
                Box::new(move |v| {
                    let ok = v.get("ok").and_then(Value::as_bool) == Some(true);
                    let checks = arr_field(&v, &["checks"]).to_vec();
                    let summary = s_field(
                        &v,
                        if ok {
                            &["summary", "error", "message", "detail"]
                        } else {
                            &["error", "summary", "message", "detail"]
                        },
                    )
                    .to_string();
                    let msg = if summary.is_empty() {
                        if ok {
                            "Email connection test passed"
                        } else {
                            "Email connection test failed"
                        }
                        .to_string()
                    } else {
                        summary
                    };
                    let (tone, title) = if ok {
                        ("ok", "Connection test passed")
                    } else {
                        ("danger", "Connection test failed")
                    };
                    let _ = email_feedback.try_set(json!({
                        "tone": tone,
                        "title": title,
                        "detail": &msg,
                        "checks": checks,
                    }));
                    app.toast(tone, msg);
                }),
            );
        }),
    );
    let send_message = busy_btn(
        "btn sm",
        "Send test email",
        "Sending...",
        "send",
        email_busy,
        Box::new(move || {
            let to_list = split_csv(&send_to.get_untracked());
            if to_list.is_empty()
                && email_st.with_untracked(|st| arr_field(st, &["notify_to"]).is_empty())
            {
                set_email_feedback(
                    email_feedback,
                    "warn",
                    "Choose a recipient",
                    "Enter an email address for this test.",
                );
                return;
            }
            let mut payload = json!({
                "subject": send_subj.get_untracked().trim(),
                "body": send_body.get_untracked(),
            });
            if !to_list.is_empty() {
                if let Some(o) = payload.as_object_mut() {
                    o.insert("to".into(), json!(to_list));
                }
            }
            run_email_api(
                app,
                email_busy,
                email_feedback,
                "send",
                "Sending test email...",
                "Send test email failed",
                "POST",
                "/api/v1/email/send",
                payload,
                Box::new(move |v| {
                    let to_csv = join_str_arr(&v, &["to"]);
                    let reply = s_field(&v, &["smtp_reply"]);
                    let detail = if reply.is_empty() {
                        crate::api::fmt_pre("Delivered to ", &(to_csv))
                    } else {
                        crate::api::sbuf!("To: ", to_csv, " · ", reply)
                    };
                    set_email_feedback(email_feedback, "ok", "Test email sent", &detail);
                    app.toast("ok", crate::api::fmt_pre("Test email sent to ", &(to_csv)));
                }),
            );
        }),
    );
    let inputs = d::fieldset_dis(
        "channel-fields stack",
        Box::new(move || {
            email_error.get() || email_st.with(Value::is_null) || email_busy.get().is_some()
        }),
        vec![
            d::labelled_control(
                "Mailbox setup",
                d::select_ex(
                    "",
                    "",
                    "Mailbox setup",
                    Box::new(move || em_mode.get()),
                    Box::new(move |choice| {
                        if choice != em_mode.get_untracked() {
                            // Never carry credentials typed for one service to another.
                            em_pass.set(String::new());
                            em_mm_tok.set(String::new());
                            em_mode.set(choice);
                        }
                    }),
                    Box::new(|| {
                        vec![
                            ("imap_pop".into(), "Existing mailbox (SMTP)".into()),
                            ("capmail".into(), "CapMail provisioning".into()),
                        ]
                    }),
                ),
            ),
            d::el2(
                "two-col",
                d::field_input_ty("Sender address", "email", "monarr@example.com", em_addr),
                d::field_input("Display name", "Monarr", em_name),
            ),
            d::hide_when(
                Box::new(move || em_mode.get() == "capmail"),
                d::field_input("Username", "Defaults to the sender address", em_user),
            ),
            d::field_input_ty(
                "Mailbox password",
                "password",
                "Leave blank to keep a saved password",
                em_pass,
            ),
            d::show_if(
                move || em_mode.get() == "capmail",
                || {
                    d::div_s(
                        "field-hint",
                        "Leave the password blank to let CapMail generate one for a new mailbox.",
                    )
                },
            ),
            d::show_if(
                move || email_st.with(|v| b_field(v, &["has_password"])),
                || {
                    d::div_s("field-hint","Password saved. Enter a new password if you change the mailbox or mail server.")
                },
            ),
            d::checkbox_row("check-row", "Send automatic email alerts", em_notify),
            d::hide_when(
                Box::new(move || !em_notify.get()),
                d::field_input(
                    "Alert recipients (separate with commas)",
                    "admin@example.com",
                    em_to,
                ),
            ),
            d::show_if(
                move || em_notify.get() && em_to.with(|s| s.trim().is_empty()),
                || {
                    d::div_s(
                        "field-hint",
                        "Automatic alerts start once you add recipients and enable email.",
                    )
                },
            ),
            mode_panel,
            d::checkbox_row("check-row", "Enable email", em_enabled),
            d::show_if(
                move || email_dirty.get(),
                || {
                    d::div_s(
                        "field-hint",
                        "Unsaved email settings. Save before testing your changes.",
                    )
                },
            ),
            d::el2(
                "flex wrap g-8",
                busy_btn(
                    "btn primary",
                    "Save email settings",
                    "Saving…",
                    "save",
                    email_busy,
                    Box::new(save_email),
                ),
                d::show_if(
                    move || email_dirty.get(),
                    move || {
                        d::btn("btn", "Discard changes", move || {
                            em_pass.set(String::new());
                            em_mm_tok.set(String::new());
                            email_feedback.set(Value::Null);
                            hydrate_email(&email_st.get_untracked());
                        })
                    },
                ),
            ),
        ],
    );
    let mark_dirty = move || {
        email_dirty.set(true);
        email_revision.update(|n| *n += 1);
        email_feedback.set(Value::Null);
    };
    let edit = view! {
        <div class="mail-fields" on:input=move |_| mark_dirty() on:change=move |_| mark_dirty()>{inputs}</div>
    }.into_any();
    let test = d::details_box(
        "debug-raw",
        "",
        d::text("Send a test email"),
        vec![d::el(
            "stack mt-8",
            vec![
                d::dyn_v(move || {
                    let saved = email_st.with(|st| join_str_arr(st, &["notify_to"]));
                    if saved.is_empty() || !send_to.with(|s| s.trim().is_empty()) {
                        d::div_s(
                            "field-hint",
                            "This sends a real message to the address below.",
                        )
                    } else {
                        d::div_t(
                            "field-hint sensitive-text",
                            crate::api::fmt_pre(
                                "With the recipient field blank, this sends a real message to ",
                                &saved,
                            ),
                        )
                    }
                }),
                d::field_input(
                    "Test recipients",
                    "Use saved alert recipients if blank",
                    send_to,
                ),
                d::field_input("Subject", "Test alert", send_subj),
                d::labelled_control(
                    "Message",
                    d::textarea_sig("3", "", "Test message", send_body),
                ),
                send_message,
            ],
        )],
    );
    let tests = d::hide_when(
        Box::new(move || email_dirty.get() || email_error.get() || email_st.with(Value::is_null)),
        d::el2(
            "stack",
            d::hide_when(
                Box::new(move || {
                    email_st
                        .with(|st| s_field(st, &["smtp_host", "imap_host", "pop3_host"]).is_empty())
                }),
                d::el1("flex", test_connection),
            ),
            d::hide_when(
                Box::new(move || {
                    !email_st.with(|st| b_field(st, &["enabled"]) && b_field(st, &["has_password"]))
                }),
                test,
            ),
        ),
    );
    let mail_summary = d::span_dyn(
        "field-label",
        Box::new(move || {
            if email_error.get() {
                "Email · unavailable"
            } else if email_dirty.get() {
                "Email · unsaved changes"
            } else if email_st.with(|v| b_field(v, &["enabled"])) {
                "Email · enabled"
            } else if email_st.with(|v| !s_field(v, &["address", "smtp_host"]).is_empty()) {
                "Email · off"
            } else {
                "Set up email"
            }
            .into()
        }),
    );
    let email_editor = d::details_box(
        "card mail-editor",
        "",
        mail_summary,
        vec![d::el(
            "stack mt-8",
            vec![
                d::dyn_v(move || {
                    if email_error.get() {
                        d::el2(
                            "banner warn",
                            d::text("Couldn’t load email settings."),
                            d::btn("btn xs", "Retry", move || app.trigger_refresh()),
                        )
                    } else if email_st.with(Value::is_null) {
                        d::text("Loading email settings…")
                    } else {
                        d::div_s("field-hint", "Choose an existing mailbox or create one with CapMail. Tests use saved settings.")
                    }
                }),
                edit,
                tests,
                render_email_feedback(email_feedback),
            ],
        )],
    );

    let channels_card = d::dyn_v(move || {
        if !app.module_active("notifications") {
            if !app.is_module_compiled("notifications") {
                return d::div_s("field-hint", "This build supports email only.");
            }
            return d::el3("card stack",
                        d::strong_s("Push and chat alerts are off"),
                        d::div_s("field-hint", "Turn on Notifications to use chat apps and webhooks. You can set up email independently."),
                        d::btn("btn", "Open notification module", move || app.open_modules("notifications")));
        }
        let add = move || {
            d::btn_dis_fn(
                "btn primary",
                "Add channel",
                Box::new(move || editor.saving.get() || ch_action_busy_id.get().is_some()),
                "",
                Box::new(move || editor.edit(&Value::Null)),
            )
        };
        let list = match portal_response(app, channels, "Loading channels…") {
            Ok(v) => arr_field(&v, &["channels", "items"]).to_vec(),
            Err(view) => return d::el1("card", view),
        };
        if list.is_empty() {
            return d::el3("card stack", d::h3_t("card-title","Push, chat and webhooks".into()),
                        d::div_s("field-hint", "Send alerts to Discord, Slack, Telegram, Gotify, Pushover, ntfy or a webhook. New channels start paused."),
                        d::el1("flex", add()));
        }
        let items = {
            let rows: Vec<AnyView> = list
                        .into_iter()
                        .map(|n| {
                            let id = s_field(&n, &["id"]).to_string();
                            let name = s_field(&n, &["name", "kind"]).to_string();
                            let kind =
                                s_field(&n, &["kind", "channel_type", "provider"]).to_string();
                            let masked = app.incognito.get();
                            let name = if masked { "Notification channel".to_owned() } else { name };
                            let target = if masked { String::new() } else {
                                channels::destination_host(s_field(&n, &["target", "webhook_url", "url"])).to_string()
                            };
                            let enabled = b_field(&n, &["enabled"]);
                        let can_edit = channels::provider(&kind).is_some();
                        let label = channels::provider(&kind).unwrap_or(&kind).to_string();
                        let severity = match s_field(&n,&["min_severity"]) {
                            "error" => "Errors only",
                            "warning" => "Warnings and errors",
                            "debug" => "All messages",
                            _ => "Updates, warnings and errors",
                        };
                            let id_t = StoredValue::new(id.clone());
                            let id_tog = StoredValue::new(id.clone());
                            let id_del = id;
                            let name_del = name.clone();
                            let mut tog_payload = n.clone();
                            if let Some(o) = tog_payload.as_object_mut() {
                                o.insert("enabled".into(), json!(!enabled));
                                o.remove("secret");
                            }
                            let mut left = vec![d::el(
                                "flex wrap",
                                vec![
                                    d::strong_cls("sensitive-text", name),
                                    d::span_t("badge", label),
                                    d::span_t(
                                        if enabled { "badge ok" } else { "badge info" },
                                        if enabled {
                                            "On".to_string()
                                        } else {
                                            "Paused".to_string()
                                        },
                                    ),
                                ],
                            )];
                            if !target.is_empty() {
                                left.push(d::div_t("field-hint trunc mono sensitive-text", target));
                            }
                            left.push(d::div_s("field-hint", severity));
                        let edit = if can_edit {
                            d::btn_dis_fn("btn xs", "Edit",
                                Box::new(move || editor.saving.get() || ch_action_busy_id.get().is_some()), "",
                                Box::new(move || editor.edit(&n)))
                        } else { d::empty() };
                        let acts = d::el(
                                                            "flex wrap g-6",
                            vec![
                                edit,
                                id_busy_btn(
                                        "btn xs",
                                        "Send test message",
                                    "Sending…",
                                        ch_action_busy_id,
                                        id_t,
                                        Box::new(move || {
                                            let cid = id_t.get_value();
                                            ch_action_busy_id.set(Some(cid.clone()));
                                            run_api(
                                                "POST",
                                                crate::api::fmt_wrap(
                                                    "/api/v1/notifications/channels/",
                                                    &(url_encode(&cid)),
                                                    "/test",
                                                ),
                                                json!({}),
                                                Box::new(move |v| {
                                                    let _ = local_tick.try_update(|n| *n += 1);
                                                    match s_field(&v, &["status"]) {
                                                        "sent" => app.toast("ok", "Test notification sent"),
                                                        "dry_run" => app.toast("info", "Dry run completed. No notification was sent."),
                                                        "failed" => app.toast("danger", "Test failed. Check the channel settings."),
                                                        _ => app.toast("warn", "Delivery uncertain. Check the destination before sending again."),
                                                    }
                                                }),
                                                Box::new(move |e| app.toast("danger", e)),
                                                Some(Box::new(move || {
                                                    let _ = ch_action_busy_id.try_set(None);
                                                })),
                                            );
                                        }),
                                    ),
                                    id_busy_btn(
                                        "btn xs",
                                        if enabled { "Pause" } else { "Enable" },
                                        "Saving...",
                                        ch_action_busy_id,
                                        id_tog,
                                        Box::new(move || {
                                            let cid = id_tog.get_value();
                                            ch_action_busy_id.set(Some(cid.clone()));
                                            run_api(
                                                "PATCH",
                                                crate::api::fmt_pre(
                                                    "/api/v1/notifications/channels/",
                                                    &(url_encode(&cid)),
                                                ),
                                                tog_payload.clone(),
                                                Box::new(move |_| {
                                                    app.toast(
                                                        "ok",
                                                        if enabled {
                                                            "Channel paused"
                                                        } else {
                                                            "Channel enabled"
                                                        },
                                                    );
                                                    let _ = local_tick.try_update(|n| *n += 1);
                                                }),
                                                Box::new(move |e| app.toast("danger", e)),
                                                Some(Box::new(move || {
                                                    let _ = ch_action_busy_id.try_set(None);
                                                })),
                                            );
                                        }),
                                    ),
                                    d::btn_boxed(
                                        "btn xs danger",
                                        "Delete".to_string(),
                                        false,
                                        Box::new(move || {
                                            app.confirm_delete(
                                                "Delete Notification Channel?",
                                                name_del.clone(),
                                                "Removes this notification channel and stops event alerts from being sent to it.".to_string(),
                                                "Delete Channel",
                                                crate::api::fmt_pre(
                                                    "/api/v1/notifications/channels/",
                                                    &(url_encode(&id_del)),
                                                ),
                                                "Channel deleted",
                                            );
                                        }),
                                    ),
                                ],
                            );
                            d::el("subbox stack", vec![d::el("stack g-4 mw-0", left), acts])
                        })
                        .collect();
            d::el("stack", rows)
        };
        d::el3(
            "card stack",
            d::el2(
                "row",
                d::h3_t("card-title", "Notification channels".into()),
                add(),
            ),
            d::div_s(
                "field-hint",
                "Sending a test contacts the destination, even when automatic alerts are paused.",
            ),
            items,
        )
    });

    d::el(
        "page-wrap notification-settings",
        vec![
            d::h2_cls("workspace-title", vec![d::text("Notifications")]),
            channels_card,
            email_editor,
            d::show_if(
                move || {
                    app.module_active("notifications")
                        && (history.error.with(Option::is_some)
                            || history
                                .data
                                .with(|v| !arr_field(v, &["deliveries"]).is_empty()))
                },
                move || delivery_history(app, history),
            ),
            editor.modal(app, local_tick),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::{
        build_request_payload, extract_discover_arr, insert_nonempty_str,
        is_requests_portal_available, join_str_arr, modal_status_label, norm_kind, quota_text,
        request_status_tone, requests_list_endpoint, tmdb_id_of,
    };
    use crate::api::{arr_field, s_field};
    use crate::json_lite::json;
    use crate::state::AuthSession;

    #[test]
    fn notification_history_never_promises_an_unconfirmed_retry() {
        let state = |row| super::delivery_status(&row).0;
        assert_eq!(
            state(json!({"status":"retrying","retry_at":"2026-12-28T12:00:00Z"})),
            "Retry scheduled"
        );
        assert_eq!(state(json!({"status":"retrying"})), "Delivery uncertain");
        assert_eq!(state(json!({"status":"uncertain"})), "Delivery uncertain");
        assert_eq!(state(json!({"status":"sent"})), "Delivered");
    }

    #[test]
    fn details_keep_the_original_language_and_deduplicate_other_spoken_languages() {
        let item = super::merge_detail_json(
            &json!({"original_language":"Russian"}),
            &json!({"original_language":null, "spoken_languages":[
                {"english_name":"Russian"}, {"english_name":"Spanish"}, {"english_name":"Spanish"}
            ], "languages":["Spanish","und"]}),
        );
        let original = super::d::original_language(&item);
        assert_eq!(original, "Russian");
        assert_eq!(super::spoken_languages(&item, &original), ["Spanish"]);
    }

    #[test]
    fn tracking_instructions_respect_workspace_access_and_verified_plex_availability() {
        let held = json!({"stage":"Action needed","next":"Review the held transfer in Pipeline."});
        assert!(!super::tracking_next(&held, false).contains("Pipeline"));
        assert!(super::tracking_next(&held, true).contains("Activity"));
        let available = json!({"stage":"Available","available_on_plex":true});
        assert!(super::tracking_next(&available, false).contains("Plex"));
        assert!(!super::tracking_next(&json!({"stage":"Available"}), false).contains("Plex"));
        let local_video = json!({"stage":"Available","kind":"movie","catalog_item_id":"cat-1"});
        assert_eq!(
            super::portal_media_action(true, &local_video, ""),
            Some(("play", "Watch Now", "cat-1".into(), String::new()))
        );
        assert_eq!(super::portal_media_action(false, &local_video, ""), None);
        let local_comic = json!({"stage":"Available","kind":"comic","catalog_item_id":"cbz-1"});
        assert_eq!(
            super::portal_media_action(true, &local_comic, ""),
            Some(("read", "Read", "cbz-1".into(), String::new()))
        );
        assert!(super::tracking_next_for(&local_video, false, true).contains("watch"));
        assert!(super::tracking_next_for(&local_comic, false, true).contains("read"));
    }

    #[test]
    fn receipt_distinguishes_approval_from_available_media() {
        assert_eq!(
            super::request_scope("tv", "1, 3", true),
            "TV series · Seasons 1, 3 · 4K"
        );
        assert_eq!(
            super::request_scope("tv", "", false),
            "TV series · All seasons"
        );
        assert!(!super::request_outcome(&json!({"status":"approved"})).contains("is available"));
        assert!(super::request_outcome(&json!({"status":"available"})).contains("is available"));
    }

    #[test]
    fn account_role_changes_do_not_copy_previous_grants_into_requester() {
        use super::{RequestGrants, UserAdminUi};
        use leptos::prelude::*;
        Owner::new().with(|| {
            let ui = UserAdminUi::new();
            let original = RequestGrants::from_user(&json!({"permissions": 15}));
            assert_eq!(original, RequestGrants::role_defaults("manager"));
            ui.original.set(("manager".into(), original));
            ui.choose_role("requester".into());
            assert!(!ui.aa_mv.get_untracked() && !ui.aa_tv.get_untracked());
            assert!(!ui.allow_4k.get_untracked() && !ui.aa_4k.get_untracked());
            ui.choose_role("manager".into());
            assert!(ui.allow_4k.get_untracked() && ui.aa_4k.get_untracked());
            let mut patch = json!({});
            original.write_changes(ui.baseline("manager"), &mut patch);
            assert_eq!(patch, json!({}));
            RequestGrants { movies: false, four_k: false, ..original }.write_changes(original, &mut patch);
            assert_eq!(patch, json!({"auto_approve_movies":false, "allow_4k_requests":false, "auto_approve_4k":false}));

            let special = json!({"role":"requester","permissions":128,"enabled":true});
            let admin = RequestGrants::from_user(&special);
            assert_eq!(admin, RequestGrants::role_defaults("admin"));
            assert!(!super::enabled_admin_role(&special));
            assert!(super::enabled_admin_role(&json!({"role":"admin","enabled":true})));
            assert!(!super::enabled_admin_role(&json!({"role":"admin","enabled":false})));
            ui.original.set(("requester".into(), admin));
            assert!(ui.baseline("requester").admin);
            assert!(!ui.baseline("manager").admin);
            let mut patch = json!({"display_name":"Renamed"});
            RequestGrants::default().write_changes(admin, &mut patch);
            let partial = RequestGrants::from_user(&json!({"role":"requester","permissions":9}));
            assert!(partial.auto_four_k && !partial.four_k);
            partial.write_changes(partial, &mut patch);
            assert_eq!(patch, json!({"display_name":"Renamed"}));
        });
    }

    #[test]
    fn new_enabled_admin_needs_a_browser_login() {
        use super::new_account_login_error;
        assert!(new_account_login_error("admin", true, "alex", "", "").is_some());
        assert!(new_account_login_error("admin", true, "__alex", "", "a-password").is_some());
        assert!(
            new_account_login_error("admin", true, "__alex", "a@example.org", "a-password")
                .is_none()
        );
        assert!(new_account_login_error("admin", false, "alex", "", "").is_none());
        assert!(new_account_login_error("requester", true, "alex", "", "").is_none());
        assert!(new_account_login_error("requester", true, "__alex", "", "a-password").is_some());
        assert!(new_account_login_error(
            "manager",
            true,
            "__alex",
            "__a@example.org",
            "a-password"
        )
        .is_some());
        assert!(new_account_login_error("requester", false, "__alex", "", "").is_none());
    }

    #[test]
    fn invite_receipt_describes_the_issued_access_then_resets_the_form() {
        use leptos::prelude::*;
        Owner::new().with(|| {
            let st = super::ReqState::new();
            st.inv_role.set("manager".into());
            st.inv_max_uses.set("8".into());
            let receipt = st.invite_created(
                &json!({"assigned_role":"manager","max_uses":8}),
                "requester",
                1,
            );
            assert!(receipt.contains("Manager") && receipt.contains("8 accounts"));
            assert_eq!(st.inv_role.get_untracked(), "requester");
            assert_eq!(st.inv_max_uses.get_untracked(), "1");
            assert!(st
                .invite_created(&json!({}), "manager", 3)
                .contains("Manager invite created for 3 accounts"));
        });
    }

    #[test]
    fn invite_links_require_local_redemption() {
        use super::linked_invite_help;
        assert!(linked_invite_help(&json!({})).is_none());
        assert!(linked_invite_help(&json!({"scope":{"allow_playback":true}})).is_none());
        assert!(linked_invite_help(&json!({"scope":{"provider":"plex"}}))
            .unwrap()
            .contains("Plex"));
        assert!(linked_invite_help(&json!({"scope":{"server_instance":"movies"}})).is_some());
    }

    #[test]
    fn validate_invite_and_mail_limits_without_coercion() {
        for raw in ["", "-1", "0", "2.5", "65536"] {
            assert!(super::invite_uses(raw).is_none());
            assert!(super::valid_port(raw).is_none());
        }
        assert_eq!(super::invite_uses("1"), Some(1));
        assert_eq!(super::invite_uses("100"), Some(100));
        assert_eq!(super::invite_uses("101"), None);
        assert_eq!(super::valid_port("1"), Some(1));
        assert_eq!(super::valid_port("65535"), Some(65535));
    }

    #[test]
    fn distinguish_inherited_explicit_zero_and_unlimited() {
        let q = json!({"effective":5, "days":7, "can_request":true, "movie_remaining":0,"tv_remaining":1});
        assert_eq!(
            super::quota_label(&q, "effective", "override", "days"),
            "5 / 7d (default)"
        );
        assert_eq!(
            super::quota_label(
                &json!({"effective":0, "override":0,"days":7}),
                "effective",
                "override",
                "days"
            ),
            "0 / 7d"
        );
        assert_eq!(
            super::quota_label(&json!({"effective":null}), "effective", "override", "days"),
            "unlimited"
        );
        assert!(super::request_blocked(&q, "movie", false).is_some());
        assert!(super::request_blocked(&q, "tv", false).is_none());
        assert!(super::request_blocked(&q, "tv", true).is_some());
    }

    #[test]
    fn quick_requests_keep_movie_and_series_identities_and_use_all_seasons() {
        let movie = json!({"title":"Frozen","kind":"movie","tmdb_id":12,"year":2013});
        let series = json!({"name":"Frozen","media_type":"tv","id":12});
        assert!(super::request_key(&movie) != super::request_key(&series));
        assert_eq!(
            build_request_payload(&movie, false, "").unwrap(),
            json!({"title":"Frozen","kind":"movie","tmdb_id":12,"year":2013,"is_4k":false})
        );
        assert_eq!(
            build_request_payload(&series, false, "").unwrap(),
            json!({"title":"Frozen","kind":"tv","tmdb_id":12,"is_4k":false})
        );
        let fallback = json!({"kind":"tv","title":"Echo","tvmaze_id":12});
        let payload = build_request_payload(&fallback, false, "").unwrap();
        assert!(payload.get("tmdb_id").is_none());
        assert_eq!(payload["external_id"], json!("tvmaze:12"));
        assert!(super::request_key(&series) != super::request_key(&fallback));
    }

    #[test]
    fn quick_requests_leave_existing_or_uncertain_availability_to_details() {
        let eligible = |it| super::can_quick_request(&super::discover_status(&it));
        assert!(eligible(json!({"monarr_status":"not_requested"})));
        assert!(eligible(json!({"availability":"failed"})));
        for status in [
            "available",
            "partially_available",
            "processing",
            "pending",
            "tracking",
            "waiting_release",
            "unknown",
        ] {
            assert!(!eligible(json!({"monarr_status":status})), "{status}");
        }
        assert!(!eligible(
            json!({"in_library":false, "available_on_plex":true})
        ));
        assert!(!eligible(
            json!({"availability":"not_requested", "queued_hd":true})
        ));
        assert!(!eligible(json!({"queued_4k":true})));
    }

    #[test]
    fn build_request_payload_validates_tv_seasons_and_optional_fields() {
        let ok = build_request_payload(
            &json!({"name":"Severance","media_type":"tv","id":95396,
                "first_air_date":"2022-02-18","poster_path":"/abc.jpg"}),
            true,
            "1, 2",
        )
        .expect("valid tv payload");
        assert_eq!(
            ok,
            json!({
                "title": "Severance",
                "kind": "tv",
                "is_4k": true,
                "season_numbers": [1, 2],
                "tmdb_id": 95396,
                "year": 2022,
                "poster_url": "https://image.tmdb.org/t/p/w342/abc.jpg",
            })
        );

        let tv = |raw: &str| {
            build_request_payload(&json!({"title":"Severance","kind":"tv"}), false, raw)
        };
        assert!(tv("  ").unwrap().get("season_numbers").is_none());
        assert_eq!(tv("0, 1").unwrap()["season_numbers"], json!([0, 1]));
        assert!(super::missing_seasons(" , , "));
        assert!(!super::missing_seasons("0"));
        for raw in [",", " , , ", "1,", "1,,2", "1, nope", "-1", "2147483648"] {
            assert!(tv(raw).is_err(), "accepted invalid seasons {raw:?}");
        }

        let movie = build_request_payload(&json!({"title":"Dune","kind":"movie"}), false, "bad")
            .expect("movie ignores seasons input");
        assert_eq!(
            movie,
            json!({
                "title": "Dune",
                "kind": "movie",
                "is_4k": false,
            })
        );
    }

    #[test]
    fn payload_and_discover_helpers_preserve_contract() {
        let mut obj = json!({ "a": 1 });
        insert_nonempty_str(&mut obj, "secret", "   ");
        assert!(obj.get("secret").is_none());
        insert_nonempty_str(&mut obj, "secret", " tok ");
        assert_eq!(obj.get("secret").and_then(|v| v.as_str()), Some("tok"));

        let v = json!({ "to": ["a@example.com", "b@example.com"] });
        assert_eq!(join_str_arr(&v, &["to"]), "a@example.com, b@example.com");

        assert_eq!(norm_kind(&json!({ "media_type": "TV" })), "tv");
        assert_eq!(norm_kind(&json!({ "kind": "series" })), "tv");
        assert_eq!(norm_kind(&json!({ "kind": "movie" })), "movie");

        assert_eq!(tmdb_id_of(&json!({ "tmdbId": 42, "id": 7 })), 42);
        assert_eq!(extract_discover_arr(json!([1, 2])).len(), 2);
        assert_eq!(extract_discover_arr(json!({ "candidates": [1] })).len(), 1);
        assert_eq!(request_status_tone("pending"), "warn");
        assert_eq!(modal_status_label("processing"), "In queue");
        assert_eq!(
            modal_status_label("waiting_release"),
            "Tracking · Waiting for release"
        );
        assert_ne!(
            request_status_tone("approved"),
            request_status_tone("available")
        );
    }

    #[test]
    fn request_progress_shows_availability_only_when_it_adds_information() {
        assert_eq!(
            super::request_progress("available", "Available"),
            ("Available".into(), None)
        );
        assert_eq!(
            super::request_progress("pending", ""),
            ("Pending approval".into(), None)
        );
        assert_eq!(
            super::request_progress("approved", "processing"),
            ("Approved".into(), Some("In queue".into()))
        );
        assert_eq!(
            super::request_progress("approved", "available"),
            ("Approved".into(), Some("Available".into()))
        );
    }

    #[test]
    fn quota_distinguishes_explicit_zero_unlimited_and_missing_data() {
        let viewer =
            json!({"can_request":false,"can_request_4k":false,"movie_limit":null,"tv_limit":null});
        assert!(super::browse_only(&viewer));
        let auth = AuthSession::verified(
            &json!({"kind":"session","user_id":"viewer","quota":viewer.clone()}),
        );
        assert!(auth.requests_browse_only);
        assert!(quota_text(&viewer).starts_with("Browse only"));
        let four_k =
            json!({"can_request":false,"can_request_4k":true,"movie_limit":null,"tv_limit":null});
        assert!(!super::browse_only(&four_k));
        assert!(quota_text(&four_k).starts_with("4K requests only"));
        assert_eq!(
            super::request_blocked(&four_k, "tv", false),
            Some("Select 4K to request this title")
        );
        assert!(super::request_blocked(&four_k, "tv", true).is_none());
        assert_eq!(
            quota_text(
                &json!({"movie_remaining":0, "movie_limit":5,"movie_used":1, "tv_limit":null})
            ),
            "Movies 0 left · TV series unlimited"
        );
        assert_eq!(
            quota_text(&json!({"movie_limit":3,"movie_used":1})),
            "Movies 2 left · TV series unknown"
        );
        assert_eq!(
            quota_text(&json!({"movie_limit":null,"tv_limit":null})),
            "Unlimited requests"
        );
    }

    #[test]
    fn disabled_requests_only_offers_working_library_entry_points() {
        use super::direct_add_source;
        let modules = [
            json!({"id":"media-tv","state":"disabled"}),
            json!({"id":"media-movies","state":"running","compiled":false}),
            json!({"id":"media-feeds","state":"running","dependency_satisfied":false}),
            json!({"id":"media-books","state":"running"}),
            json!({"id":"media-tv","state":"running"}),
        ];
        assert_eq!(direct_add_source(&modules[..3]), None);
        assert_eq!(direct_add_source(&modules[..4]), Some("book"));
        assert_eq!(direct_add_source(&modules[3..]), Some("all"));
    }

    #[test]
    fn requests_portal_availability_handles_unknown_modules_only_for_verified_session() {
        let default_auth = AuthSession::default();
        assert!(!is_requests_portal_available(&default_auth, false, false));
        assert!(!is_requests_portal_available(&default_auth, true, true));

        let requester = AuthSession {
            checked: true,
            unlocked: true,
            auth_required: true,
            is_admin: false,
            role: "requester".to_string(),
            username: "alice".to_string(),
            session_user: true,
            ..AuthSession::default()
        };
        // Portal shell leaves modules empty; verified signed-in requester should be allowed.
        assert!(is_requests_portal_available(&requester, false, false));
        let admin = AuthSession {
            is_admin: true,
            ..requester.clone()
        };
        assert!(!is_requests_portal_available(&admin, false, false));
        let off = AuthSession::verified(&crate::json_lite::json!({
            "authenticated":true, "kind":"session", "role":"requester",
            "user_id":"viewer", "requests_available":false
        }));
        assert!(!is_requests_portal_available(&off, false, false));
        // When modules are explicitly loaded, never infer over a disabled module.
        assert!(!is_requests_portal_available(&requester, true, false));
        assert!(is_requests_portal_available(&requester, true, true));

        let no_auth_admin = AuthSession {
            checked: true,
            unlocked: true,
            auth_required: false,
            is_admin: true,
            role: "admin".to_string(),
            username: "admin".to_string(),
            session_user: true,
            ..AuthSession::default()
        };
        assert!(!is_requests_portal_available(&no_auth_admin, false, false));
        assert!(is_requests_portal_available(&no_auth_admin, true, true));

        let locked = AuthSession {
            unlocked: false,
            ..requester
        };
        assert!(!is_requests_portal_available(&locked, false, false));
        assert!(!is_requests_portal_available(&locked, true, true));
    }

    #[test]
    fn requests_list_endpoint_scopes_requesters_to_mine_and_keeps_global_for_managers() {
        let requester = AuthSession {
            checked: true,
            unlocked: true,
            auth_required: true,
            is_admin: false,
            role: "requester".to_string(),
            username: "alice".to_string(),
            session_user: true,
            ..AuthSession::default()
        };
        assert_eq!(requests_list_endpoint(&requester), "/api/v1/requests/mine");

        let manager = AuthSession {
            role: "Manager".to_string(),
            ..requester.clone()
        };
        assert_eq!(requests_list_endpoint(&manager), "/api/v1/request");
        let account = AuthSession {
            user_id: "u-alice".into(),
            ..manager.clone()
        };
        let own = json!({"user_id": "u-alice"});
        assert!(super::owns_request(&account, &own));
        assert!(super::owns_request(
            &account,
            &json!({"user_id": null, "requested_by_user_id":"u-alice"})
        ));
        assert!(!super::owns_request(&manager, &own));
        for other in [
            json!({"requested_by":"alice"}),
            json!({"user_id":"u-bob", "requested_by":"alice"}),
            json!({"user_id":"u-alice", "requested_by_user_id":"u-bob"}),
            json!({"user_id":false}),
        ] {
            assert!(!super::owns_request(&account, &other));
        }

        let admin = AuthSession {
            is_admin: true,
            role: "admin".to_string(),
            ..requester
        };
        assert_eq!(requests_list_endpoint(&admin), "/api/v1/request");

        let native_mine = json!([
            { "id": "req-1", "status": "pending", "title": "Dune" }
        ]);
        let extracted = arr_field(&native_mine, &["requests", "results", "items"]);
        assert_eq!(extracted.len(), 1);
        assert_eq!(s_field(&extracted[0], &["id"]), "req-1");
        assert_eq!(s_field(&extracted[0], &["status"]), "pending");
        assert_eq!(s_field(&extracted[0], &["title"]), "Dune");
    }
}
