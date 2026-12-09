use crate::api::{
    api_delete, api_get, api_patch, api_post, api_put, arr_field, b_field, copy_to_clipboard,
    f_field, fmt_fixed1, i_field, s_field, spawn_mutation, url_encode,
};
use crate::components::dom as d;
use crate::json_lite::{json, Value};
use crate::state::{AppState, DetailTarget, RequestsTab, Route};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

// ---------------------------------------------------------------------------
// Local Non-Generic AnyView & Async Helpers (Zero Generic Monomorphization)
// ---------------------------------------------------------------------------

mod rk {
    use super::*;

    pub fn subnav_btn(
        tab: Signal<RequestsTab>,
        target: RequestsTab,
        label: &'static str,
        app: AppState,
    ) -> AnyView {
        view! {
            <button
                class=move || if tab.get() == target { "subnav-tab active" } else { "subnav-tab" }
                type="button"
                on:click=move |_| app.navigate(Route::Requests(target))
            >{label}</button>
        }
        .into_any()
    }

    pub fn poster_card(on_click: Box<dyn Fn()>, kids: Vec<AnyView>) -> AnyView {
        view! { <div class="poster-card" on:click=move |_| on_click()>{kids}</div> }.into_any()
    }

    pub fn img_el(cls: &'static str, src: String, alt: String, lazy: bool) -> AnyView {
        d::img(cls, src, alt, lazy)
    }

    pub fn btn_ex(
        cls: &'static str,
        disabled: Box<dyn Fn() -> bool + Send + Sync>,
        title: Option<Box<dyn Fn() -> &'static str + Send + Sync>>,
        label: Box<dyn Fn() -> &'static str + Send + Sync>,
        on_click: Box<dyn Fn()>,
    ) -> AnyView {
        view! {
            <button
                class=cls
                type="button"
                disabled=disabled
                title=move || title.as_ref().map(|f| f())
                on:click=move |_| on_click()
            >{move || label()}</button>
        }
        .into_any()
    }

    pub fn btn_disabled(cls: &'static str, label: &'static str) -> AnyView {
        d::btn_dis(cls, label.to_string(), true, || {})
    }

    pub fn select_aria_static(
        cls: &'static str,
        aria: &'static str,
        sig: RwSignal<String>,
        opts: &'static [(&'static str, &'static str)],
    ) -> AnyView {
        d::select_static(cls, aria, sig, opts)
    }

    pub fn num_input_ex(
        cls: &'static str,
        min: &'static str,
        max: &'static str,
        title: &'static str,
        aria: &'static str,
        sig: RwSignal<String>,
    ) -> AnyView {
        view! {
            <input
                type="number"
                class=cls
                min=min
                max=max
                title=title
                aria-label=aria
                prop:value=move || sig.get()
                on:input=move |ev| sig.set(event_target_value(&ev))
            />
        }
        .into_any()
    }

    pub fn p_cls(cls: &'static str, text: String) -> AnyView {
        d::p_t(cls, text)
    }

    pub fn ext_a(cls: &'static str, href: String, label: &'static str) -> AnyView {
        d::ext_link(cls, href, label)
    }

    pub fn detail_modal_shell(on_backdrop: Box<dyn Fn()>, kids: Vec<AnyView>) -> AnyView {
        view! {
            <div class="backdrop" on:click=move |_| on_backdrop()>
                <div
                    class="modal-card req-detail-modal"
                    role="dialog"
                    aria-modal="true"
                    on:click=move |ev| ev.stop_propagation()
                >{kids}</div>
            </div>
        }
        .into_any()
    }
}

fn fetch_json(
    url: String,
    on_ok: Box<dyn FnOnce(Value)>,
    on_err: Option<Box<dyn FnOnce(String)>>,
    on_finally: Option<Box<dyn FnOnce()>>,
) {
    spawn_local(async move {
        match api_get(&url).await {
            Ok(v) => on_ok(v),
            Err(e) => {
                if let Some(cb) = on_err {
                    cb(e.to_string());
                }
            }
        }
        if let Some(fin) = on_finally {
            fin();
        }
    });
}

fn run_api(
    method: &'static str,
    ep: String,
    body: Value,
    on_ok: Box<dyn FnOnce(Value)>,
    on_err: Box<dyn FnOnce(String)>,
    on_finally: Option<Box<dyn FnOnce()>>,
) {
    spawn_local(async move {
        let res = match method {
            "PUT" => api_put(&ep, body).await,
            "PATCH" => api_patch(&ep, body).await,
            "DELETE" => api_delete(&ep).await,
            _ => api_post(&ep, body).await,
        };
        match res {
            Ok(v) => on_ok(v),
            Err(e) => on_err(e.to_string()),
        }
        if let Some(fin) = on_finally {
            fin();
        }
    });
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

fn is_admin(app: AppState) -> bool {
    app.auth.get().is_admin
}

fn can_manage(app: AppState) -> bool {
    let auth = app.auth.get();
    auth.is_admin || auth.role.eq_ignore_ascii_case("manager")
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
    allow_4k: RwSignal<bool>,
    quota: RwSignal<Value>,
    discover_q: RwSignal<String>,
    discover_items: RwSignal<Vec<Value>>,
    req_items: RwSignal<Vec<Value>>,
    issues: RwSignal<Vec<Value>>,
    users: RwSignal<Vec<Value>>,
    invites: RwSignal<Vec<Value>>,
    selected_item: RwSignal<Value>,
    detail_loading: RwSignal<bool>,
    detail_err: RwSignal<String>,
    req_is_4k: RwSignal<bool>,
    req_submitting: RwSignal<bool>,
    sync_busy: RwSignal<bool>,
    req_busy_id: RwSignal<Option<String>>,
    issue_title: RwSignal<String>,
    issue_msg: RwSignal<String>,
    issue_submitting: RwSignal<bool>,
    issue_busy_id: RwSignal<Option<String>>,
    import_plex_busy: RwSignal<bool>,
    user_busy_id: RwSignal<Option<String>>,
    inv_role: RwSignal<String>,
    inv_max_uses: RwSignal<String>,
    inv_creating: RwSignal<bool>,
    inv_busy_id: RwSignal<Option<String>>,
}

impl ReqState {
    fn new() -> Self {
        Self {
            allow_4k: d::sig_bool(false),
            quota: d::sig_null(),
            discover_q: d::sig_str(""),
            discover_items: RwSignal::new(Vec::new()),
            req_items: RwSignal::new(Vec::new()),
            issues: RwSignal::new(Vec::new()),
            users: RwSignal::new(Vec::new()),
            invites: RwSignal::new(Vec::new()),
            selected_item: d::sig_null(),
            detail_loading: d::sig_bool(false),
            detail_err: d::sig_str(""),
            req_is_4k: d::sig_bool(false),
            req_submitting: d::sig_bool(false),
            sync_busy: d::sig_bool(false),
            req_busy_id: RwSignal::new(None),
            issue_title: d::sig_str(""),
            issue_msg: d::sig_str(""),
            issue_submitting: d::sig_bool(false),
            issue_busy_id: RwSignal::new(None),
            import_plex_busy: d::sig_bool(false),
            user_busy_id: RwSignal::new(None),
            inv_role: d::sig_str("requester"),
            inv_max_uses: d::sig_str("5"),
            inv_creating: d::sig_bool(false),
            inv_busy_id: RwSignal::new(None),
        }
    }

    fn run_discover(&self, app: AppState) {
        let q = self.discover_q.get_untracked().trim().to_string();
        let ep = if q.is_empty() {
            "/api/v1/discover/trending".to_string()
        } else {
            crate::api::fmt_pre("/api/v1/discover/search?q=", &(url_encode(&q)))
        };
        let items = self.discover_items;
        fetch_json(
            ep,
            Box::new(move |v| {
                let _ = items.try_set(extract_discover_arr(v));
            }),
            Some(Box::new(move |e| app.toast("danger", e))),
            None,
        );
    }

    fn open_discover_detail(&self, it: Value) {
        let tid = i_field(&it, &["tmdb_id", "tmdbId", "id"]);
        let k_raw = s_field(&it, &["media_type", "kind"]);
        let kind = if k_raw.eq_ignore_ascii_case("tv") || k_raw.eq_ignore_ascii_case("series") {
            "tv"
        } else {
            "movie"
        };
        self.selected_item.set(it);
        self.req_is_4k.set(false);
        self.req_submitting.set(false);
        self.detail_err.set(String::new());
        if tid > 0 {
            self.detail_loading.set(true);
            let sel = self.selected_item;
            let err_sig = self.detail_err;
            let load_sig = self.detail_loading;
            fetch_json(
                crate::api::sbuf!("/api/v1/discover/", kind, "/", tid),
                Box::new(move |v| {
                    let detail = v
                        .get("candidates")
                        .and_then(|c| c.get(0))
                        .cloned()
                        .unwrap_or(v);
                    if let Some(cur) = sel.try_get_untracked() {
                        if !cur.is_null() && i_field(&cur, &["tmdb_id", "tmdbId", "id"]) == tid {
                            let _ = sel.try_set(merge_detail_json(&cur, &detail));
                        }
                    }
                }),
                Some(Box::new(move |e| {
                    let _ = err_sig.try_set(e);
                })),
                Some(Box::new(move || {
                    let _ = load_sig.try_set(false);
                })),
            );
        } else {
            self.detail_loading.set(false);
        }
    }
}

pub fn requests_view(tab: Signal<RequestsTab>) -> AnyView {
    let app = expect_context::<AppState>();
    let st = ReqState::new();

    Effect::new(move |_| {
        let _ = app.escape_tick.get();
        if !st.req_submitting.get_untracked() {
            st.selected_item.set(Value::Null);
        }
    });

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let discover_ok = app.module_active("media-movies") || app.module_active("horizon");
        if app.auth.get().is_admin {
            let _ = st.allow_4k.try_set(true);
        } else {
            fetch_json(
                "/api/v1/auth/me".to_string(),
                Box::new(move |me| {
                    let ok_4k = b_field(&me, &["is_admin"])
                        || me
                            .get("user")
                            .is_some_and(|u| b_field(u, &["allow_4k_requests"]));
                    let _ = st.allow_4k.try_set(ok_4k);
                }),
                None,
                None,
            );
        }
        fetch_json(
            "/api/v1/requests/quota".to_string(),
            Box::new(move |v| {
                let _ = st.quota.try_set(v);
            }),
            None,
            None,
        );
        if discover_ok {
            fetch_json(
                "/api/v1/discover/trending".to_string(),
                Box::new(move |v| {
                    let _ = st.discover_items.try_set(extract_discover_arr(v));
                }),
                None,
                None,
            );
        }
    });

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        if !app.module_active("requests") {
            st.req_items.set(Vec::new());
            st.issues.set(Vec::new());
            return;
        }
        fetch_json(
            "/api/v1/request".to_string(),
            Box::new(move |v| {
                let _ = st
                    .req_items
                    .try_set(arr_field(&v, &["requests", "results", "items"]).to_vec());
            }),
            None,
            None,
        );
        fetch_json(
            "/api/v1/issues".to_string(),
            Box::new(move |v| {
                let _ = st
                    .issues
                    .try_set(arr_field(&v, &["issues", "items"]).to_vec());
            }),
            None,
            None,
        );
    });

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let admin = app.auth.get().is_admin;
        let inv_ok = app.is_module_compiled("requests");
        if admin && inv_ok {
            fetch_json(
                "/api/v1/auth/users".to_string(),
                Box::new(move |v| {
                    let _ = st
                        .users
                        .try_set(arr_field(&v, &["users", "items"]).to_vec());
                }),
                None,
                None,
            );
            fetch_json(
                "/api/v1/auth/invites".to_string(),
                Box::new(move |v| {
                    let _ = st
                        .invites
                        .try_set(arr_field(&v, &["invites", "items"]).to_vec());
                }),
                None,
                None,
            );
        } else {
            let _ = st.users.try_set(Vec::new());
            let _ = st.invites.try_set(Vec::new());
        }
    });

    let subnav = d::el(
        "subnav-bar",
        vec![
            d::dyn_v_boxed(Box::new(move || {
                let mut btns = vec![
                    rk::subnav_btn(tab, RequestsTab::Discover, "Discover", app),
                    rk::subnav_btn(tab, RequestsTab::Requests, "Requests", app),
                    rk::subnav_btn(tab, RequestsTab::Issues, "Issues", app),
                ];
                if is_admin(app) {
                    btns.push(rk::subnav_btn(
                        tab,
                        RequestsTab::Users,
                        "Users & Invites",
                        app,
                    ));
                    btns.push(rk::subnav_btn(
                        tab,
                        RequestsTab::Notifications,
                        "Notifications",
                        app,
                    ));
                }
                d::el("subnav-tabs", btns)
            })),
            d::el(
                "flex wrap portal-search-bar",
                vec![
                    d::dyn_v_boxed(Box::new(move || {
                        let q = st.quota.get();
                        let txt = if q.is_null() {
                            "Quota: —".to_string()
                        } else if b_field(&q, &["unlimited"]) {
                            "Quota: Unlimited".to_string()
                        } else {
                            let mv_rem = i_field(&q, &["movie_remaining", "movies_remaining"]);
                            let tv_rem = i_field(&q, &["tv_remaining"]);
                            let mv_rem = if mv_rem > 0 {
                                mv_rem
                            } else {
                                (i_field(&q, &["movie_limit"]) - i_field(&q, &["movie_used"]))
                                    .max(0)
                            };
                            let tv_rem = if tv_rem > 0 {
                                tv_rem
                            } else {
                                (i_field(&q, &["tv_limit"]) - i_field(&q, &["tv_used"])).max(0)
                            };
                            crate::api::sbuf!("Remaining: MV ", mv_rem, " · TV ", tv_rem)
                        };
                        d::span_t("badge info", txt)
                    })),
                    d::input_ex(d::InputCfg {
                        id: "",
                        cls: "input-sm portal-search-input",
                        min: "",
                        step: "",
                        ty: Box::new(|| "search"),
                        placeholder: Box::new(|| "Search movies, series...".to_string()),
                        value: Box::new(move || st.discover_q.get()),
                        on_input: Box::new(move |v| st.discover_q.set(v)),
                        on_enter: Some(Box::new(move || st.run_discover(app))),
                    }),
                    d::btn_boxed(
                        "btn sm primary",
                        "Search".to_string(),
                        false,
                        Box::new(move || st.run_discover(app)),
                    ),
                ],
            ),
        ],
    );

    let page_wrap = d::el(
        "page-wrap",
        vec![
            d::show_if_boxed(
                Box::new(move || tab.get() == RequestsTab::Discover),
                Box::new(move || render_discover_tab(st)),
            ),
            d::show_if_boxed(
                Box::new(move || tab.get() == RequestsTab::Requests),
                Box::new(move || render_requests_tab(app, st)),
            ),
            d::show_if_boxed(
                Box::new(move || tab.get() == RequestsTab::Issues),
                Box::new(move || render_issues_tab(app, st)),
            ),
            d::show_if_boxed(
                Box::new(move || tab.get() == RequestsTab::Users && is_admin(app)),
                Box::new(move || render_users_invites_tab(app, st)),
            ),
            d::show_if_boxed(
                Box::new(move || tab.get() == RequestsTab::Notifications && is_admin(app)),
                Box::new(move || render_notifications_workspace(app)),
            ),
        ],
    );

    d::el(
        "",
        vec![subnav, page_wrap, render_discover_detail_modal(app, st)],
    )
}

fn render_discover_tab(st: ReqState) -> AnyView {
    d::dyn_v_boxed(Box::new(move || {
        let list = st.discover_items.get();
        if list.is_empty() {
            return d::empty_state("Search or browse trending media", "");
        }
        let cards = list
            .into_iter()
            .map(|it| {
                let title = s_field(&it, &["title", "name"]).to_string();
                let kind = s_field(&it, &["media_type", "kind"]).to_string();
                let poster_src = tmdb_img(s_field(&it, &["poster_url", "poster_path"]), "w342");
                let status = s_field(
                    &it,
                    &["monarr_status", "availability_status", "availability"],
                )
                .to_string();
                let show_status = !status.is_empty() && status != "not_requested";
                let art = if poster_src.is_empty() {
                    d::div_t("poster-fallback", title.clone())
                } else {
                    rk::img_el("", poster_src, title.clone(), true)
                };
                let mut corner = vec![d::span_t(
                    "badge info",
                    if kind.is_empty() {
                        "media".to_string()
                    } else {
                        kind
                    },
                )];
                if show_status {
                    corner.push(d::span_t(status_badge_cls(&status), status));
                }
                rk::poster_card(
                    Box::new(move || st.open_discover_detail(it.clone())),
                    vec![
                        d::el("poster-art", vec![art, d::el("poster-corner", corner)]),
                        d::el("poster-meta", vec![d::div_t("poster-title", title)]),
                    ],
                )
            })
            .collect();
        d::el("poster-grid", cards)
    }))
}

fn render_requests_tab(app: AppState, st: ReqState) -> AnyView {
    let sync_btn = d::show_if_boxed(
        Box::new(move || is_admin(app)),
        Box::new(move || {
            rk::btn_ex(
                "btn sm",
                Box::new(move || st.sync_busy.get()),
                None,
                Box::new(move || {
                    if st.sync_busy.get() {
                        "Syncing..."
                    } else {
                        "Sync Availability"
                    }
                }),
                Box::new(move || {
                    st.sync_busy.set(true);
                    run_toast_api(
                        app,
                        "POST",
                        "/api/v1/requests/sync-availability".to_string(),
                        json!({}),
                        "Synced availability",
                        Some(Box::new(move || {
                            let _ = st.sync_busy.try_set(false);
                        })),
                    );
                }),
            )
        }),
    );

    d::el(
        "card",
        vec![
            d::el(
                "card-head",
                vec![
                    d::div_t("card-title", "Media Requests".to_string()),
                    sync_btn,
                ],
            ),
            d::dyn_v_boxed(Box::new(move || {
                if !app.module_active("requests") {
                    return d::empty_state(
                        "Requests module is disabled",
                        "Enable [modules] requests in Settings → Setup & Modules to manage media requests.",
                    );
                }
                let list = st.req_items.get();
                if list.is_empty() {
                    return d::empty_state("No media requests yet", "");
                }
                let rows = list
                    .into_iter()
                    .map(|r| {
                        let id = s_field(&r, &["id"]).to_string();
                        let title = s_field(&r, &["title"]).to_string();
                        let kind = s_field(&r, &["kind", "media_type"]).to_string();
                        let user = s_field(&r, &["requested_by", "username"]).to_string();
                        let status = s_field(&r, &["status"]).to_string();
                        let reason = s_field(&r, &["declined_reason"]).to_string();
                        let st_lc = status.to_ascii_lowercase();
                        let show_approve =
                            matches!(st_lc.as_str(), "pending" | "declined" | "failed");
                        let show_decline = !matches!(st_lc.as_str(), "declined" | "available");
                        let tone = request_status_tone(&status);
                        let id_sv = StoredValue::new(id);

                        let mut title_cell = vec![d::span_t("sensitive-text", title)];
                        if !reason.is_empty() {
                            title_cell.push(d::div_t("field-hint", reason));
                        }

                        let actions = d::dyn_v_boxed(Box::new(move || {
                            let mut btns = Vec::new();
                            if can_manage(app) {
                                if show_approve {
                                    btns.push(rk::btn_ex(
                                        "btn xs primary",
                                        Box::new(move || {
                                            st.req_busy_id
                                                .get()
                                                .is_some_and(|b| b == id_sv.get_value())
                                        }),
                                        None,
                                        Box::new(move || {
                                            if st
                                                .req_busy_id
                                                .get()
                                                .is_some_and(|b| b == id_sv.get_value())
                                            {
                                                "..."
                                            } else {
                                                "Approve"
                                            }
                                        }),
                                        Box::new(move || {
                                            let i = id_sv.get_value();
                                            st.req_busy_id.set(Some(i.clone()));
                                            run_toast_api(
                                                app,
                                                "POST",
                                                crate::api::fmt_wrap(
                                                    "/api/v1/request/",
                                                    &(url_encode(&i)),
                                                    "/approve",
                                                ),
                                                json!({}),
                                                "Request approved",
                                                Some(Box::new(move || {
                                                    let _ = st.req_busy_id.try_set(None);
                                                })),
                                            );
                                        }),
                                    ));
                                }
                                if show_decline {
                                    btns.push(rk::btn_ex(
                                        "btn xs warning",
                                        Box::new(move || {
                                            st.req_busy_id
                                                .get()
                                                .is_some_and(|b| b == id_sv.get_value())
                                        }),
                                        None,
                                        Box::new(|| "Decline"),
                                        Box::new(move || {
                                            let i = id_sv.get_value();
                                            st.req_busy_id.set(Some(i.clone()));
                                            run_toast_api(
                                                app,
                                                "POST",
                                                crate::api::fmt_wrap(
                                                    "/api/v1/request/",
                                                    &(url_encode(&i)),
                                                    "/decline",
                                                ),
                                                json!({}),
                                                "Request declined",
                                                Some(Box::new(move || {
                                                    let _ = st.req_busy_id.try_set(None);
                                                })),
                                            );
                                        }),
                                    ));
                                }
                            }
                            btns.push(rk::btn_ex(
                                "btn xs danger",
                                Box::new(move || {
                                    st.req_busy_id.get().is_some_and(|b| b == id_sv.get_value())
                                }),
                                None,
                                Box::new(|| "Remove"),
                                Box::new(move || {
                                    let i = id_sv.get_value();
                                    st.req_busy_id.set(Some(i.clone()));
                                    run_toast_api(
                                        app,
                                        "DELETE",
                                        crate::api::fmt_pre("/api/v1/request/", &(url_encode(&i))),
                                        Value::Null,
                                        "Request removed",
                                        Some(Box::new(move || {
                                            let _ = st.req_busy_id.try_set(None);
                                        })),
                                    );
                                }),
                            ));
                            d::el("flex wrap", btns)
                        }));

                        d::tr_cells(vec![
                            d::td_ex("", String::new(), title_cell),
                            d::td_v("", d::span_t("badge", kind)),
                            d::td_t("sensitive-text", user),
                            d::td_v("", d::status_badge(tone, status)),
                            d::td_v("", actions),
                        ])
                    })
                    .collect();
                d::table_view(&["Title", "Kind", "Requester", "Status", "Actions"], rows)
            })),
        ],
    )
}

fn render_issues_tab(app: AppState, st: ReqState) -> AnyView {
    let report_card = d::el(
        "card",
        vec![
            d::div_t(
                "card-title",
                "Report Playback or Subtitle Issue".to_string(),
            ),
            d::input_sig("text", "", "Title or episode affected", st.issue_title),
            d::textarea_sig(
                "3",
                "",
                "Describe missing audio, wrong video, or subtitle sync...",
                st.issue_msg,
            ),
            rk::btn_ex(
                "btn primary",
                Box::new(move || !app.module_active("requests") || st.issue_submitting.get()),
                None,
                Box::new(move || {
                    if st.issue_submitting.get() {
                        "Submitting..."
                    } else {
                        "Submit Issue"
                    }
                }),
                Box::new(move || {
                    let t = st.issue_title.get_untracked();
                    let m = st.issue_msg.get_untracked();
                    st.issue_submitting.set(true);
                    run_api(
                        "POST",
                        "/api/v1/issues".to_string(),
                        json!({ "title": t, "message": m }),
                        Box::new(move |_| {
                            let _ = st.issue_title.try_set(String::new());
                            let _ = st.issue_msg.try_set(String::new());
                            app.toast("ok", "Issue submitted");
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
            d::div_t("card-title", "Open & Resolved Issues".to_string()),
            d::dyn_v_boxed(Box::new(move || {
                if !app.module_active("requests") {
                    return d::empty_state(
                        "Requests module is disabled",
                        "Enable [modules] requests in Settings → Setup & Modules to track playback issues.",
                    );
                }
                let list = st.issues.get();
                if list.is_empty() {
                    return d::empty_state("No issues reported", "");
                }
                let rows = list
                    .into_iter()
                    .map(|is| {
                        let id = s_field(&is, &["id"]).to_string();
                        let t = s_field(&is, &["title"]).to_string();
                        let status = s_field(&is, &["status"]).to_string();
                        let msg = s_field(&is, &["message"]).to_string();
                        let is_resolved = status.eq_ignore_ascii_case("resolved");
                        let id_sv = StoredValue::new(id);

                        let mut left = vec![d::el(
                            "flex wrap",
                            vec![
                                d::strong_t(t),
                                d::status_badge(if is_resolved { "ok" } else { "warn" }, status),
                            ],
                        )];
                        if !msg.is_empty() {
                            left.push(d::div_t("field-hint", msg));
                        }
                        let resolve_btn = d::show_if_boxed(
                            Box::new(move || can_manage(app) && !is_resolved),
                            Box::new(move || {
                                rk::btn_ex(
                                    "btn xs primary",
                                    Box::new(move || {
                                        st.issue_busy_id
                                            .get()
                                            .is_some_and(|b| b == id_sv.get_value())
                                    }),
                                    None,
                                    Box::new(move || {
                                        if st
                                            .issue_busy_id
                                            .get()
                                            .is_some_and(|b| b == id_sv.get_value())
                                        {
                                            "Resolving..."
                                        } else {
                                            "Resolve"
                                        }
                                    }),
                                    Box::new(move || {
                                        let i = id_sv.get_value();
                                        st.issue_busy_id.set(Some(i.clone()));
                                        run_toast_api(
                                            app,
                                            "POST",
                                            crate::api::fmt_wrap(
                                                "/api/v1/issues/",
                                                &(url_encode(&i)),
                                                "/resolve",
                                            ),
                                            json!({}),
                                            "Issue resolved",
                                            Some(Box::new(move || {
                                                let _ = st.issue_busy_id.try_set(None);
                                            })),
                                        );
                                    }),
                                )
                            }),
                        );
                        d::el("subbox row", vec![d::el("mw-0", left), resolve_btn])
                    })
                    .collect();
                d::el("stack", rows)
            })),
        ],
    );

    d::el("two-col", vec![report_card, list_card])
}

fn render_users_invites_tab(app: AppState, st: ReqState) -> AnyView {
    let users_card = d::el(
        "card",
        vec![
            d::el(
                "card-head",
                vec![
                    d::div_t("card-title", "Users & Quotas".to_string()),
                    rk::btn_ex(
                        "btn sm",
                        Box::new(move || st.import_plex_busy.get()),
                        None,
                        Box::new(move || {
                            if st.import_plex_busy.get() {
                                "Importing..."
                            } else {
                                "Import Plex Friends"
                            }
                        }),
                        Box::new(move || {
                            st.import_plex_busy.set(true);
                            run_api(
                                "POST",
                                "/api/v1/auth/plex/import-friends".to_string(),
                                json!({}),
                                Box::new(move |v| {
                                    let cnt = i_field(&v, &["imported_count", "friends_imported"]);
                                    app.toast(
                                        "ok",
                                        crate::api::fmt_wrap(
                                            "Imported ",
                                            &(cnt),
                                            " Plex friend(s)",
                                        ),
                                    );
                                    app.trigger_refresh();
                                }),
                                Box::new(move |e| app.toast("danger", e)),
                                Some(Box::new(move || {
                                    let _ = st.import_plex_busy.try_set(false);
                                })),
                            );
                        }),
                    ),
                ],
            ),
            d::dyn_v_boxed(Box::new(move || {
                let list = st.users.get();
                if list.is_empty() {
                    return d::empty_state("No portal users yet", "");
                }
                let rows = list
                    .into_iter()
                    .map(|u| {
                        let id = s_field(&u, &["id"]).to_string();
                        let name = s_field(&u, &["username", "email"]).to_string();
                        let role = s_field(&u, &["role"]).to_string();
                        let is_u_admin = role.eq_ignore_ascii_case("admin");
                        let aa_mv = b_field(&u, &["auto_approve_movies"]);
                        let aa_tv = b_field(&u, &["auto_approve_tv"]);
                        let aa_both = aa_mv && aa_tv;
                        let (aa_tone, aa_lbl) = if is_u_admin {
                            ("ok", "Auto-Approve: Admin (Always)")
                        } else if aa_both {
                            ("ok", "Auto-Approve: On")
                        } else if aa_mv || aa_tv {
                            ("info", "Auto-Approve: Partial")
                        } else {
                            ("info", "Auto-Approve: Off")
                        };
                        let mv_q = u.get("movie_quota_limit").and_then(Value::as_u64);
                        let tv_q = u.get("tv_quota_limit").and_then(Value::as_u64);
                        let q_summary = crate::api::sbuf!(
                            "Quota: MV ",
                            mv_q.map_or_else(|| "∞".to_string(), |n| n.to_string()),
                            " · TV ",
                            tv_q.map_or_else(|| "∞".to_string(), |n| n.to_string())
                        );
                        let id_sv = StoredValue::new(id);

                        let mut kids = vec![d::el(
                            "mw-0",
                            vec![
                                d::el(
                                    "flex wrap",
                                    vec![
                                        d::strong_cls("sensitive-text", name),
                                        d::span_t("badge", role),
                                        d::status_badge(aa_tone, aa_lbl.to_string()),
                                    ],
                                ),
                                d::div_t("field-hint", q_summary),
                            ],
                        )];
                        if !is_u_admin {
                            kids.push(rk::btn_ex(
                                "btn xs",
                                Box::new(move || {
                                    st.user_busy_id
                                        .get()
                                        .is_some_and(|b| b == id_sv.get_value())
                                }),
                                None,
                                Box::new(move || {
                                    if st
                                        .user_busy_id
                                        .get()
                                        .is_some_and(|b| b == id_sv.get_value())
                                    {
                                        "Saving..."
                                    } else {
                                        "Toggle Auto-Approve"
                                    }
                                }),
                                Box::new(move || {
                                    let i = id_sv.get_value();
                                    let next = !aa_both;
                                    st.user_busy_id.set(Some(i.clone()));
                                    run_toast_api(
                                        app,
                                        "PATCH",
                                        crate::api::fmt_pre(
                                            "/api/v1/auth/users/",
                                            &(url_encode(&i)),
                                        ),
                                        json!({
                                            "auto_approve_movies": next,
                                            "auto_approve_tv": next
                                        }),
                                        if next {
                                            "Auto-approve enabled"
                                        } else {
                                            "Auto-approve disabled"
                                        },
                                        Some(Box::new(move || {
                                            let _ = st.user_busy_id.try_set(None);
                                        })),
                                    );
                                }),
                            ));
                        }
                        d::el("subbox row", kids)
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
                            d::div_t("card-title", "Invite Links".to_string()),
                            d::div_t(
                                "field-hint",
                                "Share the link below — recipients open it to set a username & password.".to_string(),
                            ),
                        ],
                    ),
                    d::el(
                        "flex wrap",
                        vec![
                            rk::select_aria_static(
                                "input-sm",
                                "Invite role",
                                st.inv_role,
                                &[("requester", "Requester"), ("manager", "Manager")],
                            ),
                            rk::num_input_ex(
                                "input-sm w-74",
                                "1",
                                "100",
                                "Max uses",
                                "Max uses",
                                st.inv_max_uses,
                            ),
                            rk::btn_ex(
                                "btn sm primary",
                                Box::new(move || {
                                    !app.is_module_compiled("requests") || st.inv_creating.get()
                                }),
                                Some(Box::new(move || {
                                    if app.is_module_compiled("requests") {
                                        "Create invite link"
                                    } else {
                                        "Disabled: requests/auth invites not compiled in this build"
                                    }
                                })),
                                Box::new(move || {
                                    if st.inv_creating.get() {
                                        "Creating..."
                                    } else {
                                        "+ Create Invite"
                                    }
                                }),
                                Box::new(move || {
                                    let role = st.inv_role.get_untracked();
                                    let max_uses = st
                                        .inv_max_uses
                                        .get_untracked()
                                        .trim()
                                        .parse::<u32>()
                                        .unwrap_or(5)
                                        .clamp(1, 1000);
                                    st.inv_creating.set(true);
                                    run_toast_api(
                                        app,
                                        "POST",
                                        "/api/v1/auth/invites".to_string(),
                                        json!({ "assigned_role": role, "max_uses": max_uses }),
                                        "Created invite link",
                                        Some(Box::new(move || {
                                            let _ = st.inv_creating.try_set(false);
                                        })),
                                    );
                                }),
                            ),
                        ],
                    ),
                ],
            ),
            d::dyn_v_boxed(Box::new(move || {
                if !app.is_module_compiled("requests") {
                    return d::empty_state("Invites not compiled in this build", "");
                }
                let list = st.invites.get();
                if list.is_empty() {
                    return d::empty_state(
                        "No active invite links",
                        "Create an invite link to onboard family or friends.",
                    );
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
                        let share_url = crate::api::sbuf!(origin, "/requests?invite=", url_encode(&code));
                        let link_copy = share_url.clone();
                        let code_copy = code.clone();
                        let id_sv = StoredValue::new(id);
                        let meta = if max_uses > 0 {
                            if role.is_empty() {
                                crate::api::sbuf!(uses, "/", max_uses, " uses")
                            } else {
                                crate::api::sbuf!(role, " · ", uses, "/", max_uses, " uses")
                            }
                        } else {
                            role
                        };

                        let mut top = vec![d::span_t("mono sensitive-text", code)];
                        if !meta.is_empty() {
                            top.push(d::span_t("field-hint", meta));
                        }
                        d::el(
                            "subbox row",
                            vec![
                                d::el(
                                    "mw-0 f-1",
                                    vec![
                                        d::el("flex wrap", top),
                                        d::div_t(
                                            "field-hint mono trunc sensitive-text",
                                            share_url,
                                        ),
                                    ],
                                ),
                                d::el(
                                    "flex wrap",
                                    vec![
                                        d::btn_boxed(
                                            "btn xs primary",
                                            "Copy Invite Link".to_string(),
                                            false,
                                            Box::new(move || {
                                                copy_to_clipboard(
                                                    app,
                                                    &link_copy,
                                                    "Invite link copied",
                                                );
                                            }),
                                        ),
                                        d::btn_boxed(
                                            "btn xs",
                                            "Copy Code".to_string(),
                                            false,
                                            Box::new(move || {
                                                copy_to_clipboard(
                                                    app,
                                                    &code_copy,
                                                    "Invite code copied",
                                                );
                                            }),
                                        ),
                                        rk::btn_ex(
                                            "btn xs danger",
                                            Box::new(move || {
                                                st.inv_busy_id
                                                    .get()
                                                    .is_some_and(|b| b == id_sv.get_value())
                                            }),
                                            None,
                                            Box::new(move || {
                                                if st
                                                    .inv_busy_id
                                                    .get()
                                                    .is_some_and(|b| b == id_sv.get_value())
                                                {
                                                    "..."
                                                } else {
                                                    "Revoke"
                                                }
                                            }),
                                            Box::new(move || {
                                                let i = id_sv.get_value();
                                                st.inv_busy_id.set(Some(i.clone()));
                                                run_toast_api(
                                                    app,
                                                    "DELETE",
                                                    crate::api::fmt_pre("/api/v1/auth/invites/", &(url_encode(&i))),
                                                    Value::Null,
                                                    "Invite revoked",
                                                    Some(Box::new(move || {
                                                        let _ = st.inv_busy_id.try_set(None);
                                                    })),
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

    d::el("two-col", vec![users_card, invites_card])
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

fn request_status_tone(status: &str) -> &'static str {
    match status.trim().to_ascii_lowercase().as_str() {
        "approved" | "available" => "ok",
        "pending" => "warn",
        "declined" | "failed" => "danger",
        _ => "info",
    }
}

fn status_badge_cls(status: &str) -> &'static str {
    match request_status_tone(status) {
        "ok" => "badge ok",
        "warn" => "badge warn",
        "danger" => "badge danger",
        _ => "badge info",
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
        "approved" | "processing" => "Requested",
        "pending" => "Pending Approval",
        "declined" => "Declined",
        "failed" => "Failed",
        _ => "Not Requested",
    }
}

fn render_discover_detail_modal(app: AppState, st: ReqState) -> AnyView {
    d::show_if_boxed(
        Box::new(move || !st.selected_item.get().is_null()),
        Box::new(move || {
            let it = st.selected_item.get();
            let title = s_field(&it, &["title", "name"]).to_string();
            let year = extract_year(&it);
            let kind_raw = s_field(&it, &["media_type", "kind"]);
            let kind =
                if kind_raw.eq_ignore_ascii_case("tv") || kind_raw.eq_ignore_ascii_case("series") {
                    "tv"
                } else {
                    "movie"
                };
            let tmdb_id = i_field(&it, &["tmdb_id", "tmdbId", "id"]);
            let poster_src = tmdb_img(s_field(&it, &["poster_url", "poster_path"]), "w342");
            let backdrop_src = tmdb_img(
                s_field(&it, &["backdrop_url", "backdrop_path", "fanart_url"]),
                "w780",
            );
            let vote = f_field(&it, &["vote_average"]);
            let runtime = i_field(&it, &["runtime"]);
            let seasons = i_field(&it, &["number_of_seasons"]);
            let tmdb_status = s_field(&it, &["status"]).to_string();
            let tagline = s_field(&it, &["tagline"]).to_string();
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

            let monarr_status = {
                let s = s_field(
                    &it,
                    &[
                        "monarr_status",
                        "availability_status",
                        "availability",
                        "request_status",
                    ],
                )
                .trim()
                .to_ascii_lowercase();
                if !s.is_empty() {
                    s
                } else if b_field(&it, &["in_library", "available_on_plex"]) {
                    "available".to_string()
                } else {
                    "not_requested".to_string()
                }
            };
            let is_available = monarr_status == "available";
            let is_requested = matches!(
                monarr_status.as_str(),
                "pending" | "approved" | "processing"
            );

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
                crate::api::sbuf!(seasons, " Season", if seasons == 1 { "" } else { "s" })
            } else if runtime > 0 {
                fmt_runtime(runtime)
            } else {
                String::new()
            };
            let poster_req = poster_src.clone();
            let title_req = title.clone();

            let mut hero_kids = Vec::new();
            if !backdrop_src.is_empty() {
                hero_kids.push(rk::img_el(
                    "req-detail-backdrop",
                    backdrop_src,
                    String::new(),
                    false,
                ));
            }
            if poster_src.is_empty() {
                hero_kids.push(d::div_t("req-detail-poster poster-fallback", title.clone()));
            } else {
                hero_kids.push(rk::img_el("req-detail-poster", poster_src, title, false));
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
                        d::h3_dyn(Box::new(move || heading.clone())),
                        rk::btn_ex(
                            "btn sm",
                            Box::new(move || st.req_submitting.get()),
                            None,
                            Box::new(|| "Close"),
                            Box::new(move || st.selected_item.set(Value::Null)),
                        ),
                    ],
                ),
                d::el("flex wrap", meta_badges),
            ];
            if !tagline.is_empty() {
                head_meta.push(d::div_t("req-detail-tagline", tagline));
            }
            if !genres.is_empty() {
                let genre_badges = genres.into_iter().map(|g| d::span_t("badge", g)).collect();
                head_meta.push(d::el("flex wrap", genre_badges));
            }
            hero_kids.push(d::el("req-detail-head-meta", head_meta));

            let mut link_kids = Vec::new();
            if tmdb_id > 0 {
                link_kids.push(rk::ext_a(
                    "btn xs",
                    crate::api::sbuf!("https://www.themoviedb.org/", kind, "/", tmdb_id),
                    "TMDB",
                ));
            }
            if let Some(id) = imdb_id {
                link_kids.push(rk::ext_a(
                    "btn xs",
                    crate::api::fmt_wrap("https://www.imdb.com/title/", &(id), "/"),
                    "IMDb",
                ));
            }
            if !catalog_item_id.is_empty() && is_admin(app) {
                link_kids.push(d::btn_boxed(
                    "btn xs",
                    "Open in Library".to_string(),
                    false,
                    Box::new(move || {
                        st.selected_item.set(Value::Null);
                        app.detail_target.set(Some(DetailTarget {
                            item_id: catalog_item_id.clone(),
                            initial_tab: "overview".to_string(),
                        }));
                    }),
                ));
            }

            let body = d::el(
                "modal-body",
                vec![
                    d::show_if_boxed(
                        Box::new(move || st.detail_loading.get()),
                        Box::new(|| d::div_t("field-hint", "Loading TMDB details...".to_string())),
                    ),
                    d::show_if_boxed(
                        Box::new(move || !st.detail_err.get().is_empty()),
                        Box::new(move || d::div_t("field-hint", st.detail_err.get())),
                    ),
                    rk::p_cls(
                        "req-detail-overview",
                        if overview.is_empty() {
                            "No synopsis available.".to_string()
                        } else {
                            overview
                        },
                    ),
                    d::el("req-detail-links", link_kids),
                    d::show_if_boxed(
                        Box::new(move || {
                            (st.allow_4k.get() || is_admin(app)) && !is_available && !is_requested
                        }),
                        Box::new(move || {
                            d::checkbox_row("check-row", "Request 4K quality", st.req_is_4k)
                        }),
                    ),
                ],
            );

            let primary_action = if is_available {
                rk::btn_disabled("btn", "Already Available")
            } else if is_requested {
                rk::btn_disabled("btn", "Already Requested")
            } else {
                rk::btn_ex(
                    "btn primary",
                    Box::new(move || st.req_submitting.get()),
                    None,
                    Box::new(move || {
                        if st.req_submitting.get() {
                            "Submitting..."
                        } else {
                            "Submit Request"
                        }
                    }),
                    Box::new(move || {
                        let t = title_req.clone();
                        let p_s = poster_req.clone();
                        let is_4k = st.req_is_4k.get_untracked();
                        st.req_submitting.set(true);
                        let mut body = json!({
                            "title": t,
                            "kind": kind,
                            "is_4k": is_4k,
                        });
                        if let Some(o) = body.as_object_mut() {
                            if tmdb_id > 0 {
                                o.insert("tmdb_id".into(), json!(tmdb_id));
                            }
                            if year > 0 {
                                o.insert("year".into(), json!(year));
                            }
                            if !p_s.is_empty() {
                                o.insert("poster_url".into(), json!(p_s));
                            }
                        }
                        run_api(
                            "POST",
                            "/api/v1/request".to_string(),
                            body,
                            Box::new(move |_| {
                                let _ = st.selected_item.try_set(Value::Null);
                                app.toast("ok", "Request submitted");
                                app.trigger_refresh();
                            }),
                            Box::new(move |e| app.toast("danger", e)),
                            Some(Box::new(move || {
                                let _ = st.req_submitting.try_set(false);
                            })),
                        );
                    }),
                )
            };

            let foot = d::el(
                "modal-foot",
                vec![
                    rk::btn_ex(
                        "btn",
                        Box::new(move || st.req_submitting.get()),
                        None,
                        Box::new(|| "Cancel"),
                        Box::new(move || st.selected_item.set(Value::Null)),
                    ),
                    primary_action,
                ],
            );

            rk::detail_modal_shell(
                Box::new(move || {
                    if !st.req_submitting.get_untracked() {
                        st.selected_item.set(Value::Null);
                    }
                }),
                vec![d::el("req-detail-hero", hero_kids), body, foot],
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
    rk::btn_ex(
        cls,
        Box::new(move || busy_sig.get().is_some()),
        None,
        Box::new(move || {
            if busy_sig.get() == Some(busy_key) {
                busy_lbl
            } else {
                idle_lbl
            }
        }),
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
            head.push(d::span_t("field-hint", detail));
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
                        row.push(d::span_t("field-hint", det));
                    }
                    d::el("flex wrap fs-125", row)
                })
                .collect();
            kids.push(d::el("stack w-full g-6", check_rows));
        }
        d::el_role(cls, "status", String::new(), false, kids)
    }))
}

fn render_notifications_workspace(app: AppState) -> AnyView {
    let email_st = d::sig_null();
    let email_busy = RwSignal::new(Option::<&'static str>::None);
    let email_feedback = d::sig_null();
    let em_enabled = d::sig_bool(false);
    let em_notify = d::sig_bool(true);
    let em_mode = d::sig_str("imap_pop");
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

    let channels = d::sig_vals();
    let ch_name = d::sig_str("");
    let ch_kind = d::sig_str("discord");
    let ch_target = d::sig_str("");
    let ch_secret = d::sig_str("");

    let local_tick = RwSignal::new(0u64);

    let hydrate_email = move |v: &Value| {
        em_enabled.set(b_field(v, &["enabled"]));
        em_notify.set(b_field(v, &["notify_on_events"]));
        let m = s_field(v, &["mode"]);
        if !m.is_empty() {
            em_mode.set(m.to_string());
        }
        em_addr.set(s_field(v, &["address"]).to_string());
        em_name.set(s_field(v, &["display_name"]).to_string());
        let to_csv = arr_field(v, &["notify_to"])
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        em_to.set(to_csv);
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
        em_mm_url.set(s_field(v, &["muddlemail_url"]).to_string());
        em_mm_domain.set(s_field(v, &["muddlemail_domain"]).to_string());
        email_st.set(v.clone());
    };

    Effect::new(move |_| {
        let _t = app.refresh_tick.get();
        let _lt = local_tick.get();
        let notif_ok = app.is_module_running("notifications");
        fetch_json(
            "/api/v1/email/status".to_string(),
            Box::new(move |v| hydrate_email(&v)),
            Some(Box::new(move |e| {
                app.toast("danger", crate::api::fmt_pre("Email status failed: ", &(e)));
            })),
            None,
        );
        if notif_ok {
            fetch_json(
                "/api/v1/notifications/channels".to_string(),
                Box::new(move |v| {
                    let _ = channels.try_set(arr_field(&v, &["channels", "items"]).to_vec());
                }),
                Some(Box::new(move |e| {
                    app.toast(
                        "danger",
                        crate::api::fmt_pre("Channels load failed: ", &(e)),
                    );
                })),
                None,
            );
        } else {
            let _ = channels.try_set(Vec::new());
        }
    });

    let save_email = move || {
        let mode = em_mode.get_untracked();
        let proto = em_in_proto.get_untracked();
        let in_port: u16 = em_in_port
            .get_untracked()
            .trim()
            .parse()
            .unwrap_or(if proto == "pop3" { 995 } else { 993 });
        let smtp_port: u16 = em_smtp_port.get_untracked().trim().parse().unwrap_or(587);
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
            "username": em_user.get_untracked().trim(),
        });
        if let Some(obj) = body.as_object_mut() {
            if mode == "muddlemail" || !mm_url.is_empty() {
                obj.insert("muddlemail_url".into(), json!(mm_url));
            }
            if mode == "muddlemail" || !mm_domain.is_empty() {
                obj.insert("muddlemail_domain".into(), json!(mm_domain));
            }
            if mode != "muddlemail" || !smtp_host.is_empty() {
                obj.insert("smtp_host".into(), json!(smtp_host));
                obj.insert("smtp_port".into(), json!(smtp_port));
                obj.insert("smtp_tls".into(), json!(em_smtp_tls.get_untracked()));
            }
            if mode != "muddlemail" || !in_host.is_empty() {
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
            let tok = em_mm_tok.get_untracked();
            if !tok.trim().is_empty() {
                obj.insert("muddlemail_provision_token".into(), json!(tok.trim()));
            }
        }
        email_busy.set(Some("save"));
        email_feedback.set(json!({ "tone": "info", "title": "Saving email configuration..." }));
        run_api(
            "PUT",
            "/api/v1/email/config".to_string(),
            body,
            Box::new(move |v| {
                let _ = em_pass.try_set(String::new());
                let _ = em_mm_tok.try_set(String::new());
                hydrate_email(&v);
                let detail = crate::api::sbuf!(
                    "Mode: ",
                    s_field(&v, &["mode"]),
                    " · From: ",
                    s_field(&v, &["address"])
                );
                let _ = email_feedback.try_set(
                    json!({ "tone": "ok", "title": "Email configuration saved", "detail": detail }),
                );
                app.toast("ok", "Email configuration saved");
            }),
            Box::new(move |msg| {
                let _ = email_feedback
                    .try_set(json!({ "tone": "danger", "title": "Save failed", "detail": &msg }));
                app.toast("danger", msg);
            }),
            Some(Box::new(move || {
                let _ = email_busy.try_set(None);
            })),
        );
    };

    let mode_panel = d::dyn_v_boxed(Box::new(move || {
        if em_mode.get() == "muddlemail" {
            let has_tok = b_field(&email_st.get(), &["has_muddlemail_provision_token"]);
            let tok_lbl = if has_tok {
                "Provision Token (Sealed — leave blank to reuse)"
            } else {
                "Provision Token"
            };
            d::el(
                "subbox stack",
                vec![
                    d::el(
                        "two-col",
                        vec![
                            d::field_input_ty(
                                "MuddleMail URL",
                                "url",
                                "https://mail.example.com",
                                em_mm_url,
                            ),
                            d::field_input_ty("Domain", "text", "example.com", em_mm_domain),
                        ],
                    ),
                    d::field_input_ty(
                        tok_lbl,
                        "password",
                        "MuddleMail MCP bearer token",
                        em_mm_tok,
                    ),
                    busy_btn(
                        "btn sm",
                        "Provision MuddleMail",
                        "Provisioning...",
                        "provision",
                        email_busy,
                        Box::new(move || {
                            let mut payload = json!({
                                "muddlemail_url": em_mm_url.get_untracked().trim(),
                                "domain": em_mm_domain.get_untracked().trim(),
                                "address": em_addr.get_untracked().trim(),
                            });
                            let tok = em_mm_tok.get_untracked();
                            if !tok.trim().is_empty() {
                                if let Some(o) = payload.as_object_mut() {
                                    o.insert("provision_token".into(), json!(tok.trim()));
                                }
                            }
                            email_busy.set(Some("provision"));
                            email_feedback.set(json!({
                                "tone": "info",
                                "title": "Provisioning MuddleMail mailbox..."
                            }));
                            run_api(
                                "POST",
                                "/api/v1/email/provision".to_string(),
                                payload,
                                Box::new(move |v| {
                                    let _ = em_mm_tok.try_set(String::new());
                                    let em = v.get("email").unwrap_or(&v);
                                    hydrate_email(em);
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
                                    let _ = email_feedback.try_set(json!({
                                        "tone": "ok",
                                        "title": "MuddleMail mailbox provisioned",
                                        "detail": summary,
                                    }));
                                    app.toast("ok", crate::api::fmt_pre("Provisioned ", &(addr)));
                                    local_tick.update(|n| *n += 1);
                                }),
                                Box::new(move |msg| {
                                    let _ = email_feedback.try_set(json!({
                                        "tone": "danger",
                                        "title": "MuddleMail provisioning failed",
                                        "detail": &msg,
                                    }));
                                    app.toast("danger", msg);
                                }),
                                Some(Box::new(move || {
                                    let _ = email_busy.try_set(None);
                                })),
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
                    d::checkbox_row("check-row", "SMTP TLS / STARTTLS", em_smtp_tls),
                    d::el(
                        "two-col",
                        vec![
                            d::field_select(
                                "Incoming Protocol",
                                em_in_proto,
                                &[("imap", "IMAP"), ("pop3", "POP3")],
                            ),
                            d::field_input_ty(
                                "Incoming Host",
                                "text",
                                "imap.example.com",
                                em_in_host,
                            ),
                        ],
                    ),
                    d::el(
                        "two-col",
                        vec![
                            d::field_input_ty("Incoming Port", "number", "993", em_in_port),
                            d::checkbox_row("check-row", "Incoming TLS", em_in_tls),
                        ],
                    ),
                ],
            )
        }
    }));

    let email_card = d::el(
        "card",
        vec![
            d::el(
                "card-head",
                vec![
                    d::el(
                        "",
                        vec![
                            d::div_t("card-title", "Email Alerts (SMTP / MuddleMail)".to_string()),
                            d::div_t(
                                "field-hint",
                                "Active on NAS & Full builds; secrets sealed in AES-256-GCM Vault."
                                    .to_string(),
                            ),
                        ],
                    ),
                    d::dyn_v_boxed(Box::new(move || {
                        let st = email_st.get();
                        let on = b_field(&st, &["enabled"]);
                        let has_pw = b_field(&st, &["has_password"]);
                        d::el(
                            "flex wrap",
                            vec![
                                d::span_t(
                                    if on { "badge ok" } else { "badge info" },
                                    if on {
                                        "Enabled".to_string()
                                    } else {
                                        "Disabled".to_string()
                                    },
                                ),
                                d::span_t(
                                    if has_pw { "badge ok" } else { "badge warn" },
                                    if has_pw {
                                        "Password Sealed".to_string()
                                    } else {
                                        "No Password".to_string()
                                    },
                                ),
                            ],
                        )
                    })),
                ],
            ),
            d::el(
                "flex wrap",
                vec![
                    d::checkbox_row("check-row", "Enable Email", em_enabled),
                    d::checkbox_row("check-row", "Notify on Events", em_notify),
                ],
            ),
            d::el(
                "two-col",
                vec![
                    d::field_select(
                        "Mode",
                        em_mode,
                        &[
                            ("imap_pop", "SMTP / IMAP / POP3"),
                            ("muddlemail", "MuddleMail Self-Provision"),
                        ],
                    ),
                    d::field_input_ty("From Address", "email", "monarr@example.com", em_addr),
                ],
            ),
            d::el(
                "two-col",
                vec![
                    d::field_input_ty("Display Name", "text", "Monarr", em_name),
                    d::field_input_ty(
                        "Notify Recipients (CSV)",
                        "text",
                        "admin@example.com",
                        em_to,
                    ),
                ],
            ),
            d::el(
                "two-col",
                vec![
                    d::field_input_ty("Username", "text", "SMTP/IMAP username", em_user),
                    d::field_input_ty(
                        "Password (Vault write-only)",
                        "password",
                        "Leave blank to keep existing",
                        em_pass,
                    ),
                ],
            ),
            mode_panel,
            d::el(
                "flex wrap",
                vec![
                    busy_btn(
                        "btn sm primary",
                        "Save Email Config",
                        "Saving...",
                        "save",
                        email_busy,
                        Box::new(save_email),
                    ),
                    busy_btn(
                        "btn sm",
                        "Test Connection",
                        "Testing...",
                        "test",
                        email_busy,
                        Box::new(move || {
                            email_busy.set(Some("test"));
                            email_feedback.set(json!({
                                "tone": "info",
                                "title": "Testing email connection..."
                            }));
                            run_api(
                                "POST",
                                "/api/v1/email/test".to_string(),
                                json!({}),
                                Box::new(move |v| {
                                    let ok = v.get("ok").and_then(Value::as_bool).unwrap_or(true);
                                    let checks = arr_field(&v, &["checks"]).to_vec();
                                    let summary =
                                        s_field(&v, &["summary", "error", "message", "detail"])
                                            .to_string();
                                    if ok {
                                        let msg = if summary.is_empty() {
                                            "Email connection test passed".to_string()
                                        } else {
                                            summary
                                        };
                                        let _ = email_feedback.try_set(json!({
                                            "tone": "ok",
                                            "title": "Connection test passed",
                                            "detail": &msg,
                                            "checks": checks,
                                        }));
                                        app.toast("ok", msg);
                                    } else {
                                        let err =
                                            s_field(&v, &["error", "summary", "message", "detail"])
                                                .to_string();
                                        let msg = if err.is_empty() {
                                            "Email connection test failed".to_string()
                                        } else {
                                            err
                                        };
                                        let _ = email_feedback.try_set(json!({
                                            "tone": "danger",
                                            "title": "Connection test failed",
                                            "detail": &msg,
                                            "checks": checks,
                                        }));
                                        app.toast("danger", msg);
                                    }
                                }),
                                Box::new(move |msg| {
                                    let _ = email_feedback.try_set(json!({
                                        "tone": "danger",
                                        "title": "Connection test failed",
                                        "detail": &msg,
                                    }));
                                    app.toast("danger", msg);
                                }),
                                Some(Box::new(move || {
                                    let _ = email_busy.try_set(None);
                                })),
                            );
                        }),
                    ),
                ],
            ),
            render_email_feedback(email_feedback),
            d::el(
                "subbox stack",
                vec![
                    d::div_t("field-label", "Send Test Email".to_string()),
                    d::field_input_ty(
                        "",
                        "text",
                        "To (optional CSV; defaults to Notify Recipients)",
                        send_to,
                    ),
                    d::field_input_ty("", "text", "Subject", send_subj),
                    d::field_input_ty("", "text", "Message body...", send_body),
                    busy_btn(
                        "btn sm",
                        "Send Email",
                        "Sending...",
                        "send",
                        email_busy,
                        Box::new(move || {
                            let to_list = split_csv(&send_to.get_untracked());
                            let mut payload = json!({
                                "subject": send_subj.get_untracked().trim(),
                                "body": send_body.get_untracked(),
                            });
                            if !to_list.is_empty() {
                                if let Some(o) = payload.as_object_mut() {
                                    o.insert("to".into(), json!(to_list));
                                }
                            }
                            email_busy.set(Some("send"));
                            email_feedback
                                .set(json!({ "tone": "info", "title": "Sending test email..." }));
                            run_api(
                                "POST",
                                "/api/v1/email/send".to_string(),
                                payload,
                                Box::new(move |v| {
                                    let to_csv = arr_field(&v, &["to"])
                                        .iter()
                                        .filter_map(Value::as_str)
                                        .collect::<Vec<_>>()
                                        .join(", ");
                                    let reply = s_field(&v, &["smtp_reply"]);
                                    let detail = if reply.is_empty() {
                                        crate::api::fmt_pre("Delivered to ", &(to_csv))
                                    } else {
                                        crate::api::sbuf!("To: ", to_csv, " · ", reply)
                                    };
                                    let _ = email_feedback.try_set(json!({
                                        "tone": "ok",
                                        "title": "Test email sent",
                                        "detail": detail,
                                    }));
                                    app.toast(
                                        "ok",
                                        crate::api::fmt_pre("Test email sent to ", &(to_csv)),
                                    );
                                    local_tick.update(|n| *n += 1);
                                }),
                                Box::new(move |msg| {
                                    let _ = email_feedback.try_set(json!({
                                        "tone": "danger",
                                        "title": "Send test email failed",
                                        "detail": &msg,
                                    }));
                                    app.toast("danger", msg);
                                }),
                                Some(Box::new(move || {
                                    let _ = email_busy.try_set(None);
                                })),
                            );
                        }),
                    ),
                ],
            ),
        ],
    );

    let channels_card = d::el(
        "card",
        vec![
            d::div_t(
                "card-title",
                "Notification Channels (Webhooks & Push)".to_string(),
            ),
            d::dyn_v_boxed(Box::new(move || {
                if !app.is_module_running("notifications") {
                    let compiled = app.is_module_compiled("notifications");
                    return d::empty_state(
                        if compiled {
                            "Notifications module disabled"
                        } else {
                            "Webhook/push module not compiled"
                        },
                        if compiled {
                            "Enable the notifications module in Settings -> Setup to manage Discord/Webhook/Push channels. Email Alerts on the left remain active."
                        } else {
                            "Built without the notifications feature; use Email Alerts on the left for outbound alerts."
                        },
                    );
                }
                let add_form = d::el(
                    "subbox stack",
                    vec![
                        d::div_t("field-label", "Add Notification Channel".to_string()),
                        d::el(
                            "two-col",
                            vec![
                                d::field_input_ty("", "text", "Channel name", ch_name),
                                d::field_select(
                                    "",
                                    ch_kind,
                                    &[
                                        ("discord", "Discord"),
                                        ("webhook", "Webhook"),
                                        ("slack", "Slack"),
                                        ("telegram", "Telegram"),
                                        ("gotify", "Gotify"),
                                        ("pushover", "Pushover"),
                                        ("ntfy", "ntfy"),
                                    ],
                                ),
                            ],
                        ),
                        d::field_input_ty("", "url", "Webhook URL or target endpoint", ch_target),
                        d::field_input_ty("", "password", "Optional secret / token", ch_secret),
                        d::btn_boxed(
                            "btn sm primary",
                            "+ Add Channel".to_string(),
                            false,
                            Box::new(move || {
                                let name = ch_name.get_untracked().trim().to_string();
                                let target = ch_target.get_untracked().trim().to_string();
                                if name.is_empty() || target.is_empty() {
                                    app.toast("warn", "Enter channel name and target URL");
                                    return;
                                }
                                let mut body = json!({
                                    "name": name,
                                    "kind": ch_kind.get_untracked(),
                                    "target": target,
                                    "enabled": true,
                                });
                                let sec = ch_secret.get_untracked();
                                if !sec.trim().is_empty() {
                                    if let Some(o) = body.as_object_mut() {
                                        o.insert("secret".into(), json!(sec.trim()));
                                    }
                                }
                                ch_name.set(String::new());
                                ch_target.set(String::new());
                                ch_secret.set(String::new());
                                spawn_mutation(
                                    app,
                                    "POST",
                                    "/api/v1/notifications/channels".to_string(),
                                    Some(body),
                                    "Channel saved",
                                    Some(local_tick),
                                );
                            }),
                        ),
                    ],
                );
                let list = channels.get();
                let items = if list.is_empty() {
                    d::empty_state("No notification channels configured", "")
                } else {
                    let rows: Vec<AnyView> = list
                        .into_iter()
                        .map(|n| {
                            let id = s_field(&n, &["id"]).to_string();
                            let name = s_field(&n, &["name", "kind"]).to_string();
                            let kind =
                                s_field(&n, &["kind", "channel_type", "provider"]).to_string();
                            let target = s_field(&n, &["target", "webhook_url", "url"]).to_string();
                            let enabled = b_field(&n, &["enabled"]);
                            let id_t = id.clone();
                            let id_tog = id.clone();
                            let id_del = id;
                            let mut tog_payload = n.clone();
                            if let Some(o) = tog_payload.as_object_mut() {
                                o.insert("enabled".into(), json!(!enabled));
                                o.remove("secret");
                            }
                            let mut left = vec![d::el(
                                "flex wrap",
                                vec![
                                    d::strong_t(name),
                                    d::span_t("badge", kind),
                                    d::span_t(
                                        if enabled { "badge ok" } else { "badge info" },
                                        if enabled {
                                            "On".to_string()
                                        } else {
                                            "Off".to_string()
                                        },
                                    ),
                                ],
                            )];
                            if !target.is_empty() {
                                left.push(d::div_t("field-hint trunc mono sensitive-text", target));
                            }
                            let acts = d::el(
                                "flex",
                                vec![
                                    d::btn_boxed(
                                        "btn xs",
                                        "Test".to_string(),
                                        false,
                                        Box::new(move || {
                                            run_api(
                                                "POST",
                                                crate::api::fmt_wrap(
                                                    "/api/v1/notifications/channels/",
                                                    &(url_encode(&id_t)),
                                                    "/test",
                                                ),
                                                json!({}),
                                                Box::new(move |v| {
                                                    if s_field(&v, &["status"])
                                                        .eq_ignore_ascii_case("failed")
                                                    {
                                                        let err = s_field(
                                                            &v,
                                                            &["error_detail", "error", "message"],
                                                        );
                                                        app.toast(
                                                            "danger",
                                                            if err.is_empty() {
                                                                "Test notification failed"
                                                            } else {
                                                                err
                                                            },
                                                        );
                                                    } else {
                                                        app.toast("ok", "Test notification sent");
                                                    }
                                                }),
                                                Box::new(move |e| app.toast("danger", e)),
                                                None,
                                            );
                                        }),
                                    ),
                                    d::btn_boxed(
                                        "btn xs",
                                        if enabled { "Disable" } else { "Enable" }.to_string(),
                                        false,
                                        Box::new(move || {
                                            spawn_mutation(
                                                app,
                                                "PATCH",
                                                crate::api::fmt_pre(
                                                    "/api/v1/notifications/channels/",
                                                    &(url_encode(&id_tog)),
                                                ),
                                                Some(tog_payload.clone()),
                                                if enabled {
                                                    "Channel disabled"
                                                } else {
                                                    "Channel enabled"
                                                },
                                                Some(local_tick),
                                            );
                                        }),
                                    ),
                                    d::btn_boxed(
                                        "btn xs danger",
                                        "Delete".to_string(),
                                        false,
                                        Box::new(move || {
                                            spawn_mutation(
                                                app,
                                                "DELETE",
                                                crate::api::fmt_pre(
                                                    "/api/v1/notifications/channels/",
                                                    &(url_encode(&id_del)),
                                                ),
                                                None,
                                                "Channel deleted",
                                                Some(local_tick),
                                            );
                                        }),
                                    ),
                                ],
                            );
                            d::el("subbox row", vec![d::el("", left), acts])
                        })
                        .collect();
                    d::el("stack", rows)
                };
                d::el("stack", vec![add_form, items])
            })),
        ],
    );

    d::el("two-col", vec![email_card, channels_card])
}
