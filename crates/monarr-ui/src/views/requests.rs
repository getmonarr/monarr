use crate::api::{
    api_delete, api_get, api_patch, api_post, api_put, arr_field, b_field, copy_to_clipboard,
    f_field, i_field, s_field, spawn_mutation, url_encode,
};
use crate::components::modals::ui_kit as k;
use crate::components::primitives::{EmptyState, SensitiveText, StatusBadge};
use crate::state::{AppState, DetailTarget, RequestsTab, Route};
use leptos::prelude::*;
use serde_json::{json, Value};
use wasm_bindgen_futures::spawn_local;

#[component]
pub fn RequestsView(tab: Signal<RequestsTab>) -> impl IntoView {
    let app = expect_context::<AppState>();
    let is_admin = move || app.auth.get().is_admin;
    let can_manage = move || {
        let auth = app.auth.get();
        auth.is_admin || auth.role.eq_ignore_ascii_case("manager")
    };
    let allow_4k = RwSignal::new(false);
    let quota = RwSignal::new(Value::Null);
    let discover_q = RwSignal::new(String::new());
    let discover_items = RwSignal::new(Vec::<Value>::new());
    let req_items = RwSignal::new(Vec::<Value>::new());
    let issues = RwSignal::new(Vec::<Value>::new());
    let users = RwSignal::new(Vec::<Value>::new());
    let invites = RwSignal::new(Vec::<Value>::new());

    let selected_item = RwSignal::new(Value::Null);
    let detail_loading = RwSignal::new(false);
    let detail_err = RwSignal::new(String::new());
    let req_is_4k = RwSignal::new(false);
    let req_submitting = RwSignal::new(false);

    let sync_busy = RwSignal::new(false);
    let req_busy_id = RwSignal::new(Option::<String>::None);
    let issue_title = RwSignal::new(String::new());
    let issue_msg = RwSignal::new(String::new());
    let issue_submitting = RwSignal::new(false);
    let issue_busy_id = RwSignal::new(Option::<String>::None);

    let import_plex_busy = RwSignal::new(false);
    let user_busy_id = RwSignal::new(Option::<String>::None);
    let inv_role = RwSignal::new("requester".to_string());
    let inv_max_uses = RwSignal::new("5".to_string());
    let inv_creating = RwSignal::new(false);
    let inv_busy_id = RwSignal::new(Option::<String>::None);

    Effect::new(move |_| {
        let _ = app.escape_tick.get();
        if !req_submitting.get_untracked() {
            selected_item.set(Value::Null);
        }
    });

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let discover_ok = app.module_active("media-movies") || app.module_active("horizon");
        let admin_now = app.auth.get().is_admin;
        spawn_local(async move {
            if admin_now {
                let _ = allow_4k.try_set(true);
            } else if let Ok(me) = api_get("/api/v1/auth/me").await {
                let ok_4k = b_field(&me, &["is_admin"])
                    || me
                        .get("user")
                        .is_some_and(|u| b_field(u, &["allow_4k_requests"]));
                let _ = allow_4k.try_set(ok_4k);
            }
            if let Ok(v) = api_get("/api/v1/requests/quota").await {
                let _ = quota.try_set(v);
            }
            if discover_ok {
                if let Ok(v) = api_get("/api/v1/discover/trending").await {
                    let arr = if let Some(a) = v.as_array() {
                        a.clone()
                    } else {
                        arr_field(&v, &["results", "items", "candidates"]).to_vec()
                    };
                    let _ = discover_items.try_set(arr);
                }
            }
        });
    });

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        if !app.module_active("requests") {
            req_items.set(Vec::new());
            issues.set(Vec::new());
            return;
        }
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/request").await {
                let _ =
                    req_items.try_set(arr_field(&v, &["requests", "results", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/issues").await {
                let _ = issues.try_set(arr_field(&v, &["issues", "items"]).to_vec());
            }
        });
    });

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let admin = app.auth.get().is_admin;
        let inv_ok = app.is_module_compiled("requests");
        spawn_local(async move {
            if admin && inv_ok {
                if let Ok(v) = api_get("/api/v1/auth/users").await {
                    let _ = users.try_set(arr_field(&v, &["users", "items"]).to_vec());
                }
                if let Ok(v) = api_get("/api/v1/auth/invites").await {
                    let _ = invites.try_set(arr_field(&v, &["invites", "items"]).to_vec());
                }
            } else {
                let _ = users.try_set(Vec::new());
                let _ = invites.try_set(Vec::new());
            }
        });
    });

    let run_discover = move |_| {
        let q = discover_q.get_untracked().trim().to_string();
        spawn_local(async move {
            let ep = if q.is_empty() {
                "/api/v1/discover/trending".to_string()
            } else {
                format!("/api/v1/discover/search?q={}", url_encode(&q))
            };
            match api_get(&ep).await {
                Ok(v) => {
                    let arr = if let Some(a) = v.as_array() {
                        a.clone()
                    } else {
                        arr_field(&v, &["results", "items", "candidates"]).to_vec()
                    };
                    let _ = discover_items.try_set(arr);
                }
                Err(e) => app.toast("danger", e.to_string()),
            }
        });
    };

    let open_discover_detail = move |it: Value| {
        let tid = i_field(&it, &["tmdb_id", "tmdbId", "id"]);
        let k_raw = s_field(&it, &["media_type", "kind"]);
        let kind = if k_raw.eq_ignore_ascii_case("tv") || k_raw.eq_ignore_ascii_case("series") {
            "tv"
        } else {
            "movie"
        };
        selected_item.set(it);
        req_is_4k.set(false);
        req_submitting.set(false);
        detail_err.set(String::new());
        if tid > 0 {
            detail_loading.set(true);
            spawn_local(async move {
                match api_get(&format!("/api/v1/discover/{kind}/{tid}")).await {
                    Ok(v) => {
                        let detail = v
                            .get("candidates")
                            .and_then(|c| c.get(0))
                            .cloned()
                            .unwrap_or(v);
                        if let Some(cur) = selected_item.try_get_untracked() {
                            if !cur.is_null() && i_field(&cur, &["tmdb_id", "tmdbId", "id"]) == tid
                            {
                                let _ = selected_item.try_set(merge_detail_json(&cur, &detail));
                            }
                        }
                    }
                    Err(e) => {
                        let _ = detail_err.try_set(e.to_string());
                    }
                }
                let _ = detail_loading.try_set(false);
            });
        } else {
            detail_loading.set(false);
        }
    };

    view! {
        <div>
            <div class="subnav-bar">
                <div class="subnav-tabs">
                    <button class=move || if tab.get() == RequestsTab::Discover { "subnav-tab active" } else { "subnav-tab" } type="button" on:click=move |_| app.navigate(Route::Requests(RequestsTab::Discover))>"Discover"</button>
                    <button class=move || if tab.get() == RequestsTab::Requests { "subnav-tab active" } else { "subnav-tab" } type="button" on:click=move |_| app.navigate(Route::Requests(RequestsTab::Requests))>"Requests"</button>
                    <button class=move || if tab.get() == RequestsTab::Issues { "subnav-tab active" } else { "subnav-tab" } type="button" on:click=move |_| app.navigate(Route::Requests(RequestsTab::Issues))>"Issues"</button>
                    <Show when=is_admin>
                        <button class=move || if tab.get() == RequestsTab::Users { "subnav-tab active" } else { "subnav-tab" } type="button" on:click=move |_| app.navigate(Route::Requests(RequestsTab::Users))>"Users & Invites"</button>
                        <button class=move || if tab.get() == RequestsTab::Notifications { "subnav-tab active" } else { "subnav-tab" } type="button" on:click=move |_| app.navigate(Route::Requests(RequestsTab::Notifications))>"Notifications"</button>
                    </Show>
                </div>
                <div class="flex wrap portal-search-bar">
                    <span class="badge info">
                        {move || {
                            let q = quota.get();
                            if q.is_null() {
                                "Quota: —".to_string()
                            } else if b_field(&q, &["unlimited"]) {
                                "Quota: Unlimited".to_string()
                            } else {
                                let mv_rem = i_field(&q, &["movie_remaining", "movies_remaining"]);
                                let tv_rem = i_field(&q, &["tv_remaining"]);
                                let mv_rem = if mv_rem > 0 { mv_rem } else { (i_field(&q, &["movie_limit"]) - i_field(&q, &["movie_used"])).max(0) };
                                let tv_rem = if tv_rem > 0 { tv_rem } else { (i_field(&q, &["tv_limit"]) - i_field(&q, &["tv_used"])).max(0) };
                                format!("Remaining: MV {mv_rem} · TV {tv_rem}")
                            }
                        }}
                    </span>
                    <input
                        type="search"
                        class="input-sm portal-search-input"
                        placeholder="Search movies, series..."
                        prop:value=move || discover_q.get()
                        on:input=move |ev| discover_q.set(event_target_value(&ev))
                        on:keydown=move |ev| { if ev.key() == "Enter" { run_discover(()); } }
                    />
                    <button class="btn sm primary" type="button" on:click=move |_| run_discover(())>"Search"</button>
                </div>
            </div>

            <div class="page-wrap">
                <Show when=move || tab.get() == RequestsTab::Discover>
                    {move || {
                        let list = discover_items.get();
                        if list.is_empty() {
                            return view! { <EmptyState title="Search or browse trending media".to_string() /> }.into_any();
                        }
                        view! {
                            <div class="poster-grid">
                                {list.into_iter().map(|it| {
                                    let title = s_field(&it, &["title", "name"]).to_string();
                                    let kind = s_field(&it, &["media_type", "kind"]).to_string();
                                    let poster_src = tmdb_img(s_field(&it, &["poster_url", "poster_path"]), "w342");
                                    let status = s_field(&it, &["monarr_status", "availability_status", "availability"]).to_string();
                                    let show_status = !status.is_empty() && status != "not_requested";
                                    let st_cls = format!("badge {}", request_status_tone(&status));
                                    let it_c = it.clone();
                                    view! {
                                        <div class="poster-card" on:click=move |_| open_discover_detail(it_c.clone())>
                                            <div class="poster-art">
                                                {if poster_src.is_empty() {
                                                    view! { <div class="poster-fallback">{title.clone()}</div> }.into_any()
                                                } else {
                                                    view! { <img src=poster_src alt=title.clone() loading="lazy" /> }.into_any()
                                                }}
                                                <div class="poster-corner">
                                                    <span class="badge info">{if kind.is_empty() { "media".to_string() } else { kind }}</span>
                                                    {show_status.then(|| view! { <span class=st_cls>{status}</span> })}
                                                </div>
                                            </div>
                                            <div class="poster-meta">
                                                <div class="poster-title">{title}</div>
                                            </div>
                                        </div>
                                    }
                                }).collect_view()}
                            </div>
                        }.into_any()
                    }}
                </Show>

                <Show when=move || tab.get() == RequestsTab::Requests>
                    <div class="card">
                        <div class="card-head">
                            <div class="card-title">"Media Requests"</div>
                            <Show when=is_admin>
                                <button
                                    class="btn sm"
                                    type="button"
                                    disabled=move || sync_busy.get()
                                    on:click=move |_| {
                                        sync_busy.set(true);
                                        spawn_local(async move {
                                            match api_post("/api/v1/requests/sync-availability", json!({})).await {
                                                Ok(_) => {
                                                    app.toast("ok", "Synced availability");
                                                    app.trigger_refresh();
                                                }
                                                Err(e) => app.toast("danger", e.to_string()),
                                            }
                                            let _ = sync_busy.try_set(false);
                                        });
                                    }
                                >
                                    {move || if sync_busy.get() { "Syncing..." } else { "Sync Availability" }}
                                </button>
                            </Show>
                        </div>
                        {move || {
                            if !app.module_active("requests") {
                                return view! {
                                    <EmptyState
                                        title="Requests module is disabled".to_string()
                                        detail="Enable [modules] requests in Settings → Setup & Modules to manage media requests.".to_string()
                                    />
                                }.into_any();
                            }
                            let list = req_items.get();
                            if list.is_empty() {
                                return view! { <EmptyState title="No media requests yet".to_string() /> }.into_any();
                            }
                            view! {
                                <div class="table-wrap">
                                    <table>
                                        <thead><tr><th>"Title"</th><th>"Kind"</th><th>"Requester"</th><th>"Status"</th><th>"Actions"</th></tr></thead>
                                        <tbody>
                                            {list.into_iter().map(|r| {
                                                let id = s_field(&r, &["id"]).to_string();
                                                let title = s_field(&r, &["title"]).to_string();
                                                let kind = s_field(&r, &["kind", "media_type"]).to_string();
                                                let user = s_field(&r, &["requested_by", "username"]).to_string();
                                                let status = s_field(&r, &["status"]).to_string();
                                                let reason = s_field(&r, &["declined_reason"]).to_string();
                                                let st_lc = status.to_ascii_lowercase();
                                                let show_approve = matches!(st_lc.as_str(), "pending" | "declined" | "failed");
                                                let show_decline = !matches!(st_lc.as_str(), "declined" | "available");
                                                let tone = request_status_tone(&status);
                                                let id_a = StoredValue::new(id.clone());
                                                let id_d = StoredValue::new(id.clone());
                                                let id_x = StoredValue::new(id.clone());
                                                let id_busy = StoredValue::new(id);
                                                let row_busy = move || req_busy_id.get().is_some_and(|b| b == id_busy.get_value());
                                                view! {
                                                    <tr>
                                                        <td>
                                                            <SensitiveText text=title />
                                                            {(!reason.is_empty()).then(|| view! { <div class="field-hint">{reason}</div> })}
                                                        </td>
                                                        <td><span class="badge">{kind}</span></td>
                                                        <td class="sensitive-text">{user}</td>
                                                        <td><StatusBadge tone=tone label=status /></td>
                                                        <td>
                                                            <div class="flex wrap">
                                                                <Show when=can_manage>
                                                                    {show_approve.then(|| view! {
                                                                        <button
                                                                            class="btn xs primary"
                                                                            type="button"
                                                                            disabled=row_busy
                                                                            on:click=move |_| {
                                                                                let i = id_a.get_value();
                                                                                req_busy_id.set(Some(i.clone()));
                                                                                spawn_local(async move {
                                                                                    match api_post(&format!("/api/v1/request/{}/approve", url_encode(&i)), json!({})).await {
                                                                                        Ok(_) => { app.toast("ok", "Request approved"); app.trigger_refresh(); }
                                                                                        Err(e) => app.toast("danger", e.to_string()),
                                                                                    }
                                                                                    let _ = req_busy_id.try_set(None);
                                                                                });
                                                                            }
                                                                        >{move || if row_busy() { "..." } else { "Approve" }}</button>
                                                                    })}
                                                                    {show_decline.then(|| view! {
                                                                        <button
                                                                            class="btn xs warning"
                                                                            type="button"
                                                                            disabled=row_busy
                                                                            on:click=move |_| {
                                                                                let i = id_d.get_value();
                                                                                req_busy_id.set(Some(i.clone()));
                                                                                spawn_local(async move {
                                                                                    match api_post(&format!("/api/v1/request/{}/decline", url_encode(&i)), json!({})).await {
                                                                                        Ok(_) => { app.toast("ok", "Request declined"); app.trigger_refresh(); }
                                                                                        Err(e) => app.toast("danger", e.to_string()),
                                                                                    }
                                                                                    let _ = req_busy_id.try_set(None);
                                                                                });
                                                                            }
                                                                        >"Decline"</button>
                                                                    })}
                                                                </Show>
                                                                <button
                                                                    class="btn xs danger"
                                                                    type="button"
                                                                    disabled=row_busy
                                                                    on:click=move |_| {
                                                                        let i = id_x.get_value();
                                                                        req_busy_id.set(Some(i.clone()));
                                                                        spawn_local(async move {
                                                                            match api_delete(&format!("/api/v1/request/{}", url_encode(&i))).await {
                                                                                Ok(_) => { app.toast("ok", "Request removed"); app.trigger_refresh(); }
                                                                                Err(e) => app.toast("danger", e.to_string()),
                                                                            }
                                                                            let _ = req_busy_id.try_set(None);
                                                                        });
                                                                    }
                                                                >"Remove"</button>
                                                            </div>
                                                        </td>
                                                    </tr>
                                                }
                                            }).collect_view()}
                                        </tbody>
                                    </table>
                                </div>
                            }.into_any()
                        }}
                    </div>
                </Show>

                <Show when=move || tab.get() == RequestsTab::Issues>
                    <div class="two-col">
                        <div class="card">
                            <div class="card-title">"Report Playback or Subtitle Issue"</div>
                            <input type="text" placeholder="Title or episode affected" prop:value=move || issue_title.get() on:input=move |ev| issue_title.set(event_target_value(&ev)) />
                            <textarea rows="3" placeholder="Describe missing audio, wrong video, or subtitle sync..." prop:value=move || issue_msg.get() on:input=move |ev| issue_msg.set(event_target_value(&ev))></textarea>
                            <button class="btn primary" type="button" disabled=move || !app.module_active("requests") || issue_submitting.get() on:click=move |_| {
                                let t = issue_title.get_untracked();
                                let m = issue_msg.get_untracked();
                                issue_submitting.set(true);
                                spawn_local(async move {
                                    match api_post("/api/v1/issues", json!({ "title": t, "message": m })).await {
                                        Ok(_) => { let _ = issue_title.try_set(String::new()); let _ = issue_msg.try_set(String::new()); app.toast("ok", "Issue submitted"); app.trigger_refresh(); }
                                        Err(e) => app.toast("danger", e.to_string()),
                                    }
                                    let _ = issue_submitting.try_set(false);
                                });
                            }>{move || if issue_submitting.get() { "Submitting..." } else { "Submit Issue" }}</button>
                        </div>
                        <div class="card">
                            <div class="card-title">"Open & Resolved Issues"</div>
                            {move || {
                                if !app.module_active("requests") {
                                    return view! {
                                        <EmptyState
                                            title="Requests module is disabled".to_string()
                                            detail="Enable [modules] requests in Settings → Setup & Modules to track playback issues.".to_string()
                                        />
                                    }.into_any();
                                }
                                let list = issues.get();
                                if list.is_empty() {
                                    return view! { <EmptyState title="No issues reported".to_string() /> }.into_any();
                                }
                                list.into_iter().map(|is| {
                                    let id = s_field(&is, &["id"]).to_string();
                                    let t = s_field(&is, &["title"]).to_string();
                                    let st = s_field(&is, &["status"]).to_string();
                                    let msg = s_field(&is, &["message"]).to_string();
                                    let is_resolved = st.eq_ignore_ascii_case("resolved");
                                    let id_r = StoredValue::new(id.clone());
                                    let id_b = StoredValue::new(id);
                                    let row_busy = move || issue_busy_id.get().is_some_and(|b| b == id_b.get_value());
                                    view! {
                                        <div class="subbox row">
                                            <div style="min-width:0;">
                                                <div class="flex wrap">
                                                    <strong>{t}</strong>
                                                    <StatusBadge tone={if is_resolved { "ok" } else { "warn" }} label=st />
                                                </div>
                                                {(!msg.is_empty()).then(|| view! { <div class="field-hint">{msg}</div> })}
                                            </div>
                                            <Show when=move || can_manage() && !is_resolved>
                                                <button
                                                    class="btn xs primary"
                                                    type="button"
                                                    disabled=row_busy
                                                    on:click=move |_| {
                                                        let i = id_r.get_value();
                                                        issue_busy_id.set(Some(i.clone()));
                                                        spawn_local(async move {
                                                            match api_post(&format!("/api/v1/issues/{}/resolve", url_encode(&i)), json!({})).await {
                                                                Ok(_) => { app.toast("ok", "Issue resolved"); app.trigger_refresh(); }
                                                                Err(e) => app.toast("danger", e.to_string()),
                                                            }
                                                            let _ = issue_busy_id.try_set(None);
                                                        });
                                                    }
                                                >{move || if row_busy() { "Resolving..." } else { "Resolve" }}</button>
                                            </Show>
                                        </div>
                                    }
                                }).collect_view().into_any()
                            }}
                        </div>
                    </div>
                </Show>

                <Show when=move || tab.get() == RequestsTab::Users && is_admin()>
                    <div class="two-col">
                        <div class="card">
                            <div class="card-head">
                                <div class="card-title">"Users & Quotas"</div>
                                <button
                                    class="btn sm"
                                    type="button"
                                    disabled=move || import_plex_busy.get()
                                    on:click=move |_| {
                                        import_plex_busy.set(true);
                                        spawn_local(async move {
                                            match api_post("/api/v1/auth/plex/import-friends", json!({})).await {
                                                Ok(v) => {
                                                    let cnt = i_field(&v, &["imported_count", "friends_imported"]);
                                                    app.toast("ok", format!("Imported {cnt} Plex friend(s)"));
                                                    app.trigger_refresh();
                                                }
                                                Err(e) => app.toast("danger", e.to_string()),
                                            }
                                            let _ = import_plex_busy.try_set(false);
                                        });
                                    }
                                >
                                    {move || if import_plex_busy.get() { "Importing..." } else { "Import Plex Friends" }}
                                </button>
                            </div>
                            {move || {
                                let list = users.get();
                                if list.is_empty() {
                                    return view! { <EmptyState title="No portal users yet".to_string() /> }.into_any();
                                }
                                list.into_iter().map(|u| {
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
                                    let q_summary = format!(
                                        "Quota: MV {} · TV {}",
                                        mv_q.map_or_else(|| "∞".to_string(), |n| n.to_string()),
                                        tv_q.map_or_else(|| "∞".to_string(), |n| n.to_string()),
                                    );
                                    let id_u = StoredValue::new(id.clone());
                                    let id_b = StoredValue::new(id);
                                    let row_busy = move || user_busy_id.get().is_some_and(|b| b == id_b.get_value());
                                    view! {
                                        <div class="subbox row">
                                            <div style="min-width:0;">
                                                <div class="flex wrap">
                                                    <strong class="sensitive-text">{name}</strong>
                                                    <span class="badge">{role}</span>
                                                    <StatusBadge tone=aa_tone label=aa_lbl.to_string() />
                                                </div>
                                                <div class="field-hint">{q_summary}</div>
                                            </div>
                                            {(!is_u_admin).then(|| view! {
                                                <button
                                                    class="btn xs"
                                                    type="button"
                                                    disabled=row_busy
                                                    on:click=move |_| {
                                                        let i = id_u.get_value();
                                                        let next = !aa_both;
                                                        user_busy_id.set(Some(i.clone()));
                                                        spawn_local(async move {
                                                            match api_patch(
                                                                &format!("/api/v1/auth/users/{}", url_encode(&i)),
                                                                json!({ "auto_approve_movies": next, "auto_approve_tv": next }),
                                                            ).await {
                                                                Ok(_) => {
                                                                    app.toast("ok", if next { "Auto-approve enabled" } else { "Auto-approve disabled" });
                                                                    app.trigger_refresh();
                                                                }
                                                                Err(e) => app.toast("danger", e.to_string()),
                                                            }
                                                            let _ = user_busy_id.try_set(None);
                                                        });
                                                    }
                                                >{move || if row_busy() { "Saving..." } else { "Toggle Auto-Approve" }}</button>
                                            })}
                                        </div>
                                    }
                                }).collect_view().into_any()
                            }}
                        </div>
                        <div class="card">
                            <div class="card-head">
                                <div>
                                    <div class="card-title">"Invite Links"</div>
                                    <div class="field-hint">"Share the link below — recipients open it to set a username & password."</div>
                                </div>
                                <div class="flex wrap">
                                    <select
                                        class="input-sm"
                                        aria-label="Invite role"
                                        prop:value=move || inv_role.get()
                                        on:change=move |ev| inv_role.set(event_target_value(&ev))
                                    >
                                        <option value="requester">"Requester"</option>
                                        <option value="manager">"Manager"</option>
                                    </select>
                                    <input
                                        type="number"
                                        class="input-sm"
                                        min="1"
                                        max="100"
                                        style="width:74px;"
                                        title="Max uses"
                                        aria-label="Max uses"
                                        prop:value=move || inv_max_uses.get()
                                        on:input=move |ev| inv_max_uses.set(event_target_value(&ev))
                                    />
                                    <button
                                        class="btn sm primary"
                                        type="button"
                                        disabled=move || !app.is_module_compiled("requests") || inv_creating.get()
                                        title=move || if app.is_module_compiled("requests") { "Create invite link" } else { "Disabled: requests/auth invites not compiled in this build" }
                                        on:click=move |_| {
                                            let role = inv_role.get_untracked();
                                            let max_uses = inv_max_uses
                                                .get_untracked()
                                                .trim()
                                                .parse::<u32>()
                                                .unwrap_or(5)
                                                .clamp(1, 1000);
                                            inv_creating.set(true);
                                            spawn_local(async move {
                                                match api_post(
                                                    "/api/v1/auth/invites",
                                                    json!({ "assigned_role": role, "max_uses": max_uses }),
                                                ).await {
                                                    Ok(_) => {
                                                        app.toast("ok", "Created invite link");
                                                        app.trigger_refresh();
                                                    }
                                                    Err(e) => app.toast("danger", e.to_string()),
                                                }
                                                let _ = inv_creating.try_set(false);
                                            });
                                        }
                                    >{move || if inv_creating.get() { "Creating..." } else { "+ Create Invite" }}</button>
                                </div>
                            </div>
                            {move || {
                                if !app.is_module_compiled("requests") {
                                    return view! { <EmptyState title="Invites not compiled in this build".to_string() /> }.into_any();
                                }
                                let list = invites.get();
                                if list.is_empty() {
                                    return view! {
                                        <EmptyState
                                            title="No active invite links".to_string()
                                            detail="Create an invite link to onboard family or friends.".to_string()
                                        />
                                    }.into_any();
                                }
                                let origin = crate::api::window().location().origin().unwrap_or_default();
                                list.into_iter().map(|inv| {
                                    let code = s_field(&inv, &["code", "token"]).to_string();
                                    let id = s_field(&inv, &["id"]).to_string();
                                    let role = s_field(&inv, &["assigned_role", "role"]).to_string();
                                    let uses = i_field(&inv, &["uses", "used_count", "use_count"]);
                                    let max_uses = i_field(&inv, &["max_uses"]);
                                    let share_url = format!("{origin}/requests?invite={}", url_encode(&code));
                                    let link_copy = share_url.clone();
                                    let code_copy = code.clone();
                                    let id_d = StoredValue::new(id.clone());
                                    let id_b = StoredValue::new(id);
                                    let row_busy = move || inv_busy_id.get().is_some_and(|b| b == id_b.get_value());
                                    let meta = if max_uses > 0 {
                                        if role.is_empty() {
                                            format!("{uses}/{max_uses} uses")
                                        } else {
                                            format!("{role} · {uses}/{max_uses} uses")
                                        }
                                    } else {
                                        role
                                    };
                                    view! {
                                        <div class="subbox row">
                                            <div style="min-width:0;flex:1;">
                                                <div class="flex wrap">
                                                    <span class="mono sensitive-text">{code}</span>
                                                    {(!meta.is_empty()).then(|| view! { <span class="field-hint">{meta}</span> })}
                                                </div>
                                                <div class="field-hint mono trunc sensitive-text">{share_url}</div>
                                            </div>
                                            <div class="flex wrap">
                                                <button class="btn xs primary" type="button" on:click=move |_| {
                                                    copy_to_clipboard(app, &link_copy, "Invite link copied");
                                                }>"Copy Invite Link"</button>
                                                <button class="btn xs" type="button" on:click=move |_| {
                                                    copy_to_clipboard(app, &code_copy, "Invite code copied");
                                                }>"Copy Code"</button>
                                                <button
                                                    class="btn xs danger"
                                                    type="button"
                                                    disabled=row_busy
                                                    on:click=move |_| {
                                                        let i = id_d.get_value();
                                                        inv_busy_id.set(Some(i.clone()));
                                                        spawn_local(async move {
                                                            match api_delete(&format!("/api/v1/auth/invites/{}", url_encode(&i))).await {
                                                                Ok(_) => {
                                                                    app.toast("ok", "Invite revoked");
                                                                    app.trigger_refresh();
                                                                }
                                                                Err(e) => app.toast("danger", e.to_string()),
                                                            }
                                                            let _ = inv_busy_id.try_set(None);
                                                        });
                                                    }
                                                >{move || if row_busy() { "..." } else { "Revoke" }}</button>
                                            </div>
                                        </div>
                                    }
                                }).collect_view().into_any()
                            }}
                        </div>
                    </div>
                </Show>

                {k::show_if(
                    Box::new(move || tab.get() == RequestsTab::Notifications && is_admin()),
                    Box::new(move || render_notifications_workspace(app)),
                )}
            </div>

            {render_discover_detail_modal(
                app,
                selected_item,
                detail_loading,
                detail_err,
                req_is_4k,
                req_submitting,
                allow_4k,
                is_admin,
            )}
        </div>
    }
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
        format!("https://image.tmdb.org/t/p/{size}{t}")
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
        format!("{}h {}m", mins / 60, mins % 60)
    } else {
        format!("{mins}m")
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

#[allow(clippy::too_many_arguments)]
fn render_discover_detail_modal(
    app: AppState,
    selected_item: RwSignal<Value>,
    detail_loading: RwSignal<bool>,
    detail_err: RwSignal<String>,
    req_is_4k: RwSignal<bool>,
    req_submitting: RwSignal<bool>,
    allow_4k: RwSignal<bool>,
    is_admin: impl Fn() -> bool + Copy + Send + Sync + 'static,
) -> AnyView {
    view! {
        <Show when=move || !selected_item.get().is_null()>
            {move || {
                let it = selected_item.get();
                let title = s_field(&it, &["title", "name"]).to_string();
                let year = extract_year(&it);
                let kind_raw = s_field(&it, &["media_type", "kind"]);
                let kind = if kind_raw.eq_ignore_ascii_case("tv") || kind_raw.eq_ignore_ascii_case("series") {
                    "tv"
                } else {
                    "movie"
                };
                let tmdb_id = i_field(&it, &["tmdb_id", "tmdbId", "id"]);
                let poster_src = tmdb_img(s_field(&it, &["poster_url", "poster_path"]), "w342");
                let backdrop_src = tmdb_img(s_field(&it, &["backdrop_url", "backdrop_path", "fanart_url"]), "w780");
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
                    let s = s_field(&it, &["monarr_status", "availability_status", "availability", "request_status"])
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
                let is_requested = matches!(monarr_status.as_str(), "pending" | "approved" | "processing");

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

                let heading = if year > 0 { format!("{title} ({year})") } else { title.clone() };
                let runtime_lbl = if kind == "tv" && seasons > 0 {
                    format!("{seasons} Season{}", if seasons == 1 { "" } else { "s" })
                } else if runtime > 0 {
                    fmt_runtime(runtime)
                } else {
                    String::new()
                };
                let poster_req = poster_src.clone();
                let title_req = title.clone();

                view! {
                    <div class="backdrop" on:click=move |_| if !req_submitting.get_untracked() { selected_item.set(Value::Null); }>
                        <div class="modal-card req-detail-modal" role="dialog" aria-modal="true" on:click=move |ev| ev.stop_propagation()>
                            <div class="req-detail-hero">
                                {(!backdrop_src.is_empty()).then(|| view! {
                                    <img class="req-detail-backdrop" src=backdrop_src alt="" />
                                })}
                                {if poster_src.is_empty() {
                                    view! { <div class="req-detail-poster poster-fallback">{title.clone()}</div> }.into_any()
                                } else {
                                    view! { <img class="req-detail-poster" src=poster_src alt=title.clone() /> }.into_any()
                                }}
                                <div class="req-detail-head-meta">
                                    <div class="row">
                                        <h3>{heading}</h3>
                                        <button class="btn sm" type="button" disabled=move || req_submitting.get() on:click=move |_| selected_item.set(Value::Null)>"Close"</button>
                                    </div>
                                    <div class="flex wrap">
                                        <span class="badge accent">{if kind == "tv" { "TV Series" } else { "Movie" }}</span>
                                        {(vote > 0.0).then(|| view! { <span class="badge info">{format!("★ {vote:.1}")}</span> })}
                                        {(!runtime_lbl.is_empty()).then(|| view! { <span class="badge">{runtime_lbl}</span> })}
                                        {(!tmdb_status.is_empty()).then(|| view! { <span class="badge">{tmdb_status}</span> })}
                                        <StatusBadge tone=request_status_tone(&monarr_status) label=modal_status_label(&monarr_status).to_string() />
                                    </div>
                                    {(!tagline.is_empty()).then(|| view! { <div class="req-detail-tagline">{tagline}</div> })}
                                    {(!genres.is_empty()).then(|| view! {
                                        <div class="flex wrap">
                                            {genres.into_iter().map(|g| view! { <span class="badge">{g}</span> }).collect_view()}
                                        </div>
                                    })}
                                </div>
                            </div>
                            <div class="modal-body">
                                <Show when=move || detail_loading.get()>
                                    <div class="field-hint">"Loading TMDB details..."</div>
                                </Show>
                                <Show when=move || !detail_err.get().is_empty()>
                                    <div class="field-hint">{move || detail_err.get()}</div>
                                </Show>
                                <p class="req-detail-overview">{if overview.is_empty() { "No synopsis available.".to_string() } else { overview }}</p>
                                <div class="req-detail-links">
                                    {(tmdb_id > 0).then(|| {
                                        let url = format!("https://www.themoviedb.org/{kind}/{tmdb_id}");
                                        view! { <a class="btn xs" href=url target="_blank" rel="noopener noreferrer">"TMDB"</a> }
                                    })}
                                    {imdb_id.map(|id| {
                                        let url = format!("https://www.imdb.com/title/{id}/");
                                        view! { <a class="btn xs" href=url target="_blank" rel="noopener noreferrer">"IMDb"</a> }
                                    })}
                                    {(!catalog_item_id.is_empty() && is_admin()).then(|| {
                                        let cid = catalog_item_id.clone();
                                        view! {
                                            <button
                                                class="btn xs"
                                                type="button"
                                                on:click=move |_| {
                                                    selected_item.set(Value::Null);
                                                    app.detail_target.set(Some(DetailTarget {
                                                        item_id: cid.clone(),
                                                        initial_tab: "overview".to_string(),
                                                    }));
                                                }
                                            >"Open in Library"</button>
                                        }
                                    })}
                                </div>
                                <Show when=move || (allow_4k.get() || is_admin()) && !is_available && !is_requested>
                                    <label class="check-row">
                                        <input
                                            type="checkbox"
                                            prop:checked=move || req_is_4k.get()
                                            on:change=move |ev| req_is_4k.set(event_target_checked(&ev))
                                        />
                                        <span>"Request 4K quality"</span>
                                    </label>
                                </Show>
                            </div>
                            <div class="modal-foot">
                                <button class="btn" type="button" disabled=move || req_submitting.get() on:click=move |_| selected_item.set(Value::Null)>"Cancel"</button>
                                {if is_available {
                                    view! { <button class="btn" type="button" disabled=true>"Already Available"</button> }.into_any()
                                } else if is_requested {
                                    view! { <button class="btn" type="button" disabled=true>"Already Requested"</button> }.into_any()
                                } else {
                                    view! {
                                        <button
                                            class="btn primary"
                                            type="button"
                                            disabled=move || req_submitting.get()
                                            on:click=move |_| {
                                                let t = title_req.clone();
                                                let k_s = kind.to_string();
                                                let p_s = poster_req.clone();
                                                let is_4k = req_is_4k.get_untracked();
                                                req_submitting.set(true);
                                                let mut body = json!({
                                                    "title": t,
                                                    "kind": k_s,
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
                                                spawn_local(async move {
                                                    match api_post("/api/v1/request", body).await {
                                                        Ok(_) => {
                                                            let _ = selected_item.try_set(Value::Null);
                                                            app.toast("ok", "Request submitted");
                                                            app.trigger_refresh();
                                                        }
                                                        Err(e) => app.toast("danger", e.to_string()),
                                                    }
                                                    let _ = req_submitting.try_set(false);
                                                });
                                            }
                                        >{move || if req_submitting.get() { "Submitting..." } else { "Submit Request" }}</button>
                                    }.into_any()
                                }}
                            </div>
                        </div>
                    </div>
                }
            }}
        </Show>
    }
    .into_any()
}

fn busy_btn(
    cls: &'static str,
    idle_lbl: &'static str,
    busy_lbl: &'static str,
    busy_key: &'static str,
    busy_sig: RwSignal<Option<&'static str>>,
    cb: Box<dyn Fn()>,
) -> AnyView {
    view! {
        <button
            class=cls
            type="button"
            disabled=move || busy_sig.get().is_some()
            on:click=move |_| cb()
        >
            {move || if busy_sig.get() == Some(busy_key) { busy_lbl } else { idle_lbl }}
        </button>
    }
    .into_any()
}

fn render_email_feedback(fb_sig: RwSignal<Value>) -> AnyView {
    k::dyn_v(Box::new(move || {
        let fb = fb_sig.get();
        if fb.is_null() {
            return view! { <span></span> }.into_any();
        }
        let tone = s_field(&fb, &["tone"]);
        let cls = match tone {
            "ok" => "banner ok stack",
            "danger" => "banner danger stack",
            "warn" => "banner warn stack",
            _ => "banner info stack",
        };
        let title = s_field(&fb, &["title"]).to_string();
        let detail = s_field(&fb, &["detail"]).to_string();
        let checks = arr_field(&fb, &["checks"]).to_vec();
        view! {
            <div class=cls role="status">
                <div class="row" style="width:100%;">
                    <strong>{title}</strong>
                    {(!detail.is_empty()).then(|| view! { <span class="field-hint">{detail}</span> })}
                </div>
                {(!checks.is_empty()).then(|| view! {
                    <div class="stack" style="width:100%;gap:6px;">
                        {checks.into_iter().map(|c| {
                            let ok = b_field(&c, &["ok"]);
                            let lbl = s_field(&c, &["label", "name"]).to_string();
                            let det = s_field(&c, &["detail"]).to_string();
                            view! {
                                <div class="flex wrap" style="font-size:12.5px;">
                                    <StatusBadge tone={if ok { "ok" } else { "danger" }} label={if ok { "PASS".to_string() } else { "FAIL".to_string() }} />
                                    <strong>{lbl}</strong>
                                    {(!det.is_empty()).then(|| view! { <span class="field-hint">{det}</span> })}
                                </div>
                            }
                        }).collect_view()}
                    </div>
                })}
            </div>
        }.into_any()
    }))
}

fn render_notifications_workspace(app: AppState) -> AnyView {
    let email_st = RwSignal::new(Value::Null);
    let email_busy = RwSignal::new(Option::<&'static str>::None);
    let email_feedback = RwSignal::new(Value::Null);
    let em_enabled = RwSignal::new(false);
    let em_notify = RwSignal::new(true);
    let em_mode = RwSignal::new("imap_pop".to_string());
    let em_addr = RwSignal::new(String::new());
    let em_name = RwSignal::new(String::new());
    let em_to = RwSignal::new(String::new());
    let em_user = RwSignal::new(String::new());
    let em_pass = RwSignal::new(String::new());
    let em_smtp_host = RwSignal::new(String::new());
    let em_smtp_port = RwSignal::new("587".to_string());
    let em_smtp_tls = RwSignal::new(true);
    let em_in_proto = RwSignal::new("imap".to_string());
    let em_in_host = RwSignal::new(String::new());
    let em_in_port = RwSignal::new("993".to_string());
    let em_in_tls = RwSignal::new(true);
    let em_mm_url = RwSignal::new(String::new());
    let em_mm_domain = RwSignal::new(String::new());
    let em_mm_tok = RwSignal::new(String::new());

    let send_to = RwSignal::new(String::new());
    let send_subj = RwSignal::new("Monarr Test Alert".to_string());
    let send_body = RwSignal::new("Test notification from Monarr.".to_string());

    let channels = RwSignal::new(Vec::<Value>::new());
    let ch_name = RwSignal::new(String::new());
    let ch_kind = RwSignal::new("discord".to_string());
    let ch_target = RwSignal::new(String::new());
    let ch_secret = RwSignal::new(String::new());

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
        spawn_local(async move {
            match api_get("/api/v1/email/status").await {
                Ok(v) => hydrate_email(&v),
                Err(e) => app.toast("danger", format!("Email status failed: {e}")),
            }
            if notif_ok {
                match api_get("/api/v1/notifications/channels").await {
                    Ok(v) => {
                        let _ = channels.try_set(arr_field(&v, &["channels", "items"]).to_vec());
                    }
                    Err(e) => app.toast("danger", format!("Channels load failed: {e}")),
                }
            } else {
                let _ = channels.try_set(Vec::new());
            }
        });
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
        spawn_local(async move {
            match api_put("/api/v1/email/config", body).await {
                Ok(v) => {
                    let _ = em_pass.try_set(String::new());
                    let _ = em_mm_tok.try_set(String::new());
                    hydrate_email(&v);
                    let detail = format!(
                        "Mode: {} · From: {}",
                        s_field(&v, &["mode"]),
                        s_field(&v, &["address"])
                    );
                    let _ = email_feedback.try_set(
                        json!({ "tone": "ok", "title": "Email configuration saved", "detail": detail }),
                    );
                    app.toast("ok", "Email configuration saved");
                }
                Err(e) => {
                    let msg = e.to_string();
                    let _ = email_feedback.try_set(
                        json!({ "tone": "danger", "title": "Save failed", "detail": &msg }),
                    );
                    app.toast("danger", msg);
                }
            }
            let _ = email_busy.try_set(None);
        });
    };

    let mode_panel = k::dyn_v(Box::new(move || {
        if em_mode.get() == "muddlemail" {
            let has_tok = b_field(&email_st.get(), &["has_muddlemail_provision_token"]);
            let tok_lbl = if has_tok {
                "Provision Token (Sealed — leave blank to reuse)"
            } else {
                "Provision Token"
            };
            k::div(
                "subbox stack",
                vec![
                    k::div(
                        "two-col",
                        vec![
                            k::input(
                                "MuddleMail URL",
                                "url",
                                "https://mail.example.com",
                                em_mm_url,
                            ),
                            k::input("Domain", "text", "example.com", em_mm_domain),
                        ],
                    ),
                    k::input(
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
                            email_feedback.set(
                                json!({ "tone": "info", "title": "Provisioning MuddleMail mailbox..." }),
                            );
                            spawn_local(async move {
                                match api_post("/api/v1/email/provision", payload).await {
                                    Ok(v) => {
                                        let _ = em_mm_tok.try_set(String::new());
                                        let em = v.get("email").unwrap_or(&v);
                                        hydrate_email(em);
                                        let addr = s_field(em, &["address"]);
                                        let smtp = s_field(em, &["smtp_host"]);
                                        let imap = s_field(em, &["imap_host"]);
                                        let summary = format!(
                                            "Mailbox: {addr} · IMAP: {imap} · SMTP: {smtp}"
                                        );
                                        let _ = email_feedback.try_set(json!({
                                            "tone": "ok",
                                            "title": "MuddleMail mailbox provisioned",
                                            "detail": summary,
                                        }));
                                        app.toast("ok", format!("Provisioned {addr}"));
                                        local_tick.update(|n| *n += 1);
                                    }
                                    Err(e) => {
                                        let msg = e.to_string();
                                        let _ = email_feedback.try_set(json!({
                                            "tone": "danger",
                                            "title": "MuddleMail provisioning failed",
                                            "detail": &msg,
                                        }));
                                        app.toast("danger", msg);
                                    }
                                }
                                let _ = email_busy.try_set(None);
                            });
                        }),
                    ),
                ],
            )
        } else {
            k::div(
                "subbox stack",
                vec![
                    k::div(
                        "two-col",
                        vec![
                            k::input("SMTP Host", "text", "smtp.example.com", em_smtp_host),
                            k::input("SMTP Port", "number", "587", em_smtp_port),
                        ],
                    ),
                    k::check("SMTP TLS / STARTTLS", em_smtp_tls),
                    k::div(
                        "two-col",
                        vec![
                            k::select(
                                "Incoming Protocol",
                                em_in_proto,
                                &[("imap", "IMAP"), ("pop3", "POP3")],
                            ),
                            k::input("Incoming Host", "text", "imap.example.com", em_in_host),
                        ],
                    ),
                    k::div(
                        "two-col",
                        vec![
                            k::input("Incoming Port", "number", "993", em_in_port),
                            k::check("Incoming TLS", em_in_tls),
                        ],
                    ),
                ],
            )
        }
    }));

    let email_card = k::div(
        "card",
        vec![
            k::div(
                "card-head",
                vec![
                    k::div(
                        "",
                        vec![
                            k::div_text(
                                "card-title",
                                "Email Alerts (SMTP / MuddleMail)".to_string(),
                            ),
                            k::div_text(
                                "field-hint",
                                "Active on NAS & Full builds; secrets sealed in AES-256-GCM Vault."
                                    .to_string(),
                            ),
                        ],
                    ),
                    k::dyn_v(Box::new(move || {
                        let st = email_st.get();
                        let on = b_field(&st, &["enabled"]);
                        let has_pw = b_field(&st, &["has_password"]);
                        k::div(
                            "flex wrap",
                            vec![
                                k::span(
                                    if on { "badge ok" } else { "badge info" },
                                    if on {
                                        "Enabled".to_string()
                                    } else {
                                        "Disabled".to_string()
                                    },
                                ),
                                k::span(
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
            k::div(
                "flex wrap",
                vec![
                    k::check("Enable Email", em_enabled),
                    k::check("Notify on Events", em_notify),
                ],
            ),
            k::div(
                "two-col",
                vec![
                    k::select(
                        "Mode",
                        em_mode,
                        &[
                            ("imap_pop", "SMTP / IMAP / POP3"),
                            ("muddlemail", "MuddleMail Self-Provision"),
                        ],
                    ),
                    k::input("From Address", "email", "monarr@example.com", em_addr),
                ],
            ),
            k::div(
                "two-col",
                vec![
                    k::input("Display Name", "text", "Monarr", em_name),
                    k::input(
                        "Notify Recipients (CSV)",
                        "text",
                        "admin@example.com",
                        em_to,
                    ),
                ],
            ),
            k::div(
                "two-col",
                vec![
                    k::input("Username", "text", "SMTP/IMAP username", em_user),
                    k::input(
                        "Password (Vault write-only)",
                        "password",
                        "Leave blank to keep existing",
                        em_pass,
                    ),
                ],
            ),
            mode_panel,
            k::div(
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
                            email_feedback.set(
                                json!({ "tone": "info", "title": "Testing email connection..." }),
                            );
                            spawn_local(async move {
                                match api_post("/api/v1/email/test", json!({})).await {
                                    Ok(v) => {
                                        let ok =
                                            v.get("ok").and_then(Value::as_bool).unwrap_or(true);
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
                                            let err = s_field(
                                                &v,
                                                &["error", "summary", "message", "detail"],
                                            )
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
                                    }
                                    Err(e) => {
                                        let msg = e.to_string();
                                        let _ = email_feedback.try_set(json!({
                                            "tone": "danger",
                                            "title": "Connection test failed",
                                            "detail": &msg,
                                        }));
                                        app.toast("danger", msg);
                                    }
                                }
                                let _ = email_busy.try_set(None);
                            });
                        }),
                    ),
                ],
            ),
            render_email_feedback(email_feedback),
            k::div(
                "subbox stack",
                vec![
                    k::div_text("field-label", "Send Test Email".to_string()),
                    k::input(
                        "",
                        "text",
                        "To (optional CSV; defaults to Notify Recipients)",
                        send_to,
                    ),
                    k::input("", "text", "Subject", send_subj),
                    k::input("", "text", "Message body...", send_body),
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
                            spawn_local(async move {
                                match api_post("/api/v1/email/send", payload).await {
                                    Ok(v) => {
                                        let to_csv = arr_field(&v, &["to"])
                                            .iter()
                                            .filter_map(Value::as_str)
                                            .collect::<Vec<_>>()
                                            .join(", ");
                                        let reply = s_field(&v, &["smtp_reply"]);
                                        let detail = if reply.is_empty() {
                                            format!("Delivered to {to_csv}")
                                        } else {
                                            format!("To: {to_csv} · {reply}")
                                        };
                                        let _ = email_feedback.try_set(json!({
                                            "tone": "ok",
                                            "title": "Test email sent",
                                            "detail": detail,
                                        }));
                                        app.toast("ok", format!("Test email sent to {to_csv}"));
                                        local_tick.update(|n| *n += 1);
                                    }
                                    Err(e) => {
                                        let msg = e.to_string();
                                        let _ = email_feedback.try_set(json!({
                                            "tone": "danger",
                                            "title": "Send test email failed",
                                            "detail": &msg,
                                        }));
                                        app.toast("danger", msg);
                                    }
                                }
                                let _ = email_busy.try_set(None);
                            });
                        }),
                    ),
                ],
            ),
        ],
    );

    let channels_card = k::div(
        "card",
        vec![
            k::div_text(
                "card-title",
                "Notification Channels (Webhooks & Push)".to_string(),
            ),
            k::dyn_v(Box::new(move || {
                if !app.is_module_running("notifications") {
                    let compiled = app.is_module_compiled("notifications");
                    return view! {
                        <EmptyState
                            title=if compiled { "Notifications module disabled".to_string() } else { "Webhook/push module not compiled".to_string() }
                            detail=if compiled {
                                "Enable the notifications module in Settings -> Setup to manage Discord/Webhook/Push channels. Email Alerts on the left remain active.".to_string()
                            } else {
                                "Built without the notifications feature; use Email Alerts on the left for outbound alerts.".to_string()
                            }
                        />
                    }.into_any();
                }
                let add_form = k::div(
                    "subbox stack",
                    vec![
                        k::div_text("field-label", "Add Notification Channel".to_string()),
                        k::div(
                            "two-col",
                            vec![
                                k::input("", "text", "Channel name", ch_name),
                                k::select(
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
                        k::input("", "url", "Webhook URL or target endpoint", ch_target),
                        k::input("", "password", "Optional secret / token", ch_secret),
                        k::btn(
                            "btn sm primary",
                            "+ Add Channel",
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
                    view! { <EmptyState title="No notification channels configured".to_string() /> }
                        .into_any()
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
                            let mut left = vec![k::div(
                                "flex wrap",
                                vec![
                                    k::strong(name),
                                    k::span("badge", kind),
                                    k::span(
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
                                left.push(k::div_text(
                                    "field-hint trunc mono sensitive-text",
                                    target,
                                ));
                            }
                            let acts = k::div(
                                "flex",
                                vec![
                                    k::btn(
                                        "btn xs",
                                        "Test",
                                        Box::new(move || {
                                            let i = id_t.clone();
                                            spawn_local(async move {
                                                match api_post(
                                                    &format!(
                                                        "/api/v1/notifications/channels/{}/test",
                                                        url_encode(&i)
                                                    ),
                                                    json!({}),
                                                )
                                                .await
                                                {
                                                    Ok(v)
                                                        if s_field(&v, &["status"])
                                                            .eq_ignore_ascii_case("failed") =>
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
                                                    }
                                                    Ok(_) => {
                                                        app.toast("ok", "Test notification sent")
                                                    }
                                                    Err(e) => app.toast("danger", e.to_string()),
                                                }
                                            });
                                        }),
                                    ),
                                    k::btn(
                                        "btn xs",
                                        if enabled { "Disable" } else { "Enable" },
                                        Box::new(move || {
                                            spawn_mutation(
                                                app,
                                                "PATCH",
                                                format!(
                                                    "/api/v1/notifications/channels/{}",
                                                    url_encode(&id_tog)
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
                                    k::btn(
                                        "btn xs danger",
                                        "Delete",
                                        Box::new(move || {
                                            spawn_mutation(
                                                app,
                                                "DELETE",
                                                format!(
                                                    "/api/v1/notifications/channels/{}",
                                                    url_encode(&id_del)
                                                ),
                                                None,
                                                "Channel deleted",
                                                Some(local_tick),
                                            );
                                        }),
                                    ),
                                ],
                            );
                            k::div("subbox row", vec![k::div("", left), acts])
                        })
                        .collect();
                    k::div("stack", rows)
                };
                k::div("stack", vec![add_form, items])
            })),
        ],
    );

    k::div("two-col", vec![email_card, channels_card])
}
