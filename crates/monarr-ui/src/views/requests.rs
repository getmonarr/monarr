use crate::api::{
    api_delete, api_get, api_patch, api_post, arr_field, b_field, copy_to_clipboard, i_field,
    s_field, url_encode,
};
use crate::components::primitives::{EmptyState, SensitiveText, StatusBadge};
use crate::state::{AppState, RequestsTab, Route};
use leptos::prelude::*;
use serde_json::{json, Value};
use wasm_bindgen_futures::spawn_local;

#[component]
pub fn RequestsView(tab: Signal<RequestsTab>) -> impl IntoView {
    let app = expect_context::<AppState>();
    let is_admin = move || app.auth.get().is_admin;
    let quota = RwSignal::new(Value::Null);
    let discover_q = RwSignal::new(String::new());
    let discover_items = RwSignal::new(Vec::<Value>::new());
    let req_items = RwSignal::new(Vec::<Value>::new());
    let issues = RwSignal::new(Vec::<Value>::new());
    let users = RwSignal::new(Vec::<Value>::new());
    let invites = RwSignal::new(Vec::<Value>::new());
    let notifs = RwSignal::new(Vec::<Value>::new());
    let selected_item = RwSignal::new(Value::Null);
    let issue_title = RwSignal::new(String::new());
    let issue_msg = RwSignal::new(String::new());

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let admin = app.auth.get().is_admin;
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/requests/quota").await {
                quota.set(v);
            }
            if let Ok(v) = api_get("/api/v1/discover/trending").await {
                let arr = if let Some(a) = v.as_array() {
                    a.clone()
                } else {
                    arr_field(&v, &["results", "items"]).to_vec()
                };
                discover_items.set(arr);
            }
            if let Ok(v) = api_get("/api/v1/request").await {
                req_items.set(arr_field(&v, &["requests", "results", "items"]).to_vec());
            }
            if let Ok(v) = api_get("/api/v1/issues").await {
                issues.set(arr_field(&v, &["issues", "items"]).to_vec());
            }
            if admin {
                if let Ok(v) = api_get("/api/v1/auth/users").await {
                    users.set(arr_field(&v, &["users", "items"]).to_vec());
                }
            }
        });
    });

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let admin = app.auth.get().is_admin;
        let inv_ok = app.is_module_compiled("requests");
        let notif_ok = app.is_module_running("notifications");
        spawn_local(async move {
            if admin && inv_ok {
                if let Ok(v) = api_get("/api/v1/auth/invites").await {
                    invites.set(arr_field(&v, &["invites", "items"]).to_vec());
                }
            } else {
                invites.set(Vec::new());
            }
            if admin && notif_ok {
                if let Ok(v) = api_get("/api/v1/notifications/channels").await {
                    notifs.set(arr_field(&v, &["channels", "items"]).to_vec());
                }
            } else {
                notifs.set(Vec::new());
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
            if let Ok(v) = api_get(&ep).await {
                let arr = if let Some(a) = v.as_array() {
                    a.clone()
                } else {
                    arr_field(&v, &["results", "items"]).to_vec()
                };
                discover_items.set(arr);
            }
        });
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
                                    let poster = s_field(&it, &["poster_url", "poster_path"]).to_string();
                                    let poster_src = if poster.starts_with('/') { format!("https://image.tmdb.org/t/p/w342{poster}") } else { poster };
                                    let status = s_field(&it, &["monarr_status", "availability"]).to_string();
                                    let it_c = it.clone();
                                    view! {
                                        <div class="poster-card" on:click=move |_| selected_item.set(it_c.clone())>
                                            <div class="poster-art">
                                                {if poster_src.is_empty() {
                                                    view! { <div class="poster-fallback">{title.clone()}</div> }.into_any()
                                                } else {
                                                    view! { <img src=poster_src alt=title.clone() loading="lazy" /> }.into_any()
                                                }}
                                                <div class="poster-corner">
                                                    <span class="badge info">{if kind.is_empty() { "media".to_string() } else { kind }}</span>
                                                    {(!status.is_empty()).then(|| view! { <span class="badge ok">{status}</span> })}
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
                                <button class="btn sm" type="button" on:click=move |_| { spawn_local(async move { let _ = api_post("/api/v1/requests/sync-availability", json!({})).await; app.toast("ok", "Synced availability"); app.trigger_refresh(); }); }>"Sync Availability"</button>
                            </Show>
                        </div>
                        {move || {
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
                                                let id_a = StoredValue::new(id.clone());
                                                let id_d = StoredValue::new(id.clone());
                                                let id_x = id.clone();
                                                view! {
                                                    <tr>
                                                        <td><SensitiveText text=title /></td>
                                                        <td><span class="badge">{kind}</span></td>
                                                        <td class="sensitive-text">{user}</td>
                                                        <td><StatusBadge tone={if status == "approved" || status == "available" { "ok" } else { "info" }} label=status /></td>
                                                        <td>
                                                            <div class="flex">
                                                                <Show when=is_admin>
                                                                    <button class="btn xs primary" type="button" on:click=move |_| { let i = id_a.get_value(); spawn_local(async move { let _ = api_post(&format!("/api/v1/request/{}/approve", url_encode(&i)), json!({})).await; app.trigger_refresh(); }); }>"Approve"</button>
                                                                    <button class="btn xs warning" type="button" on:click=move |_| { let i = id_d.get_value(); spawn_local(async move { let _ = api_post(&format!("/api/v1/request/{}/decline", url_encode(&i)), json!({})).await; app.trigger_refresh(); }); }>"Decline"</button>
                                                                </Show>
                                                                <button class="btn xs danger" type="button" on:click=move |_| { let i = id_x.clone(); spawn_local(async move { let _ = api_delete(&format!("/api/v1/request/{}", url_encode(&i))).await; app.trigger_refresh(); }); }>"Remove"</button>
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
                            <button class="btn primary" type="button" on:click=move |_| {
                                let t = issue_title.get_untracked();
                                let m = issue_msg.get_untracked();
                                spawn_local(async move {
                                    match api_post("/api/v1/issues", json!({ "title": t, "message": m })).await {
                                        Ok(_) => { issue_title.set(String::new()); issue_msg.set(String::new()); app.toast("ok", "Issue submitted"); app.trigger_refresh(); }
                                        Err(e) => app.toast("danger", e.to_string()),
                                    }
                                });
                            }>"Submit Issue"</button>
                        </div>
                        <div class="card">
                            <div class="card-title">"Open & Resolved Issues"</div>
                            {move || issues.get().into_iter().map(|is| {
                                let id = s_field(&is, &["id"]).to_string();
                                let t = s_field(&is, &["title"]).to_string();
                                let st = s_field(&is, &["status"]).to_string();
                                let id_r = StoredValue::new(id.clone());
                                view! {
                                    <div class="subbox row">
                                        <div><strong>{t}</strong><div class="field-hint">{st}</div></div>
                                        <Show when=is_admin>
                                            <button class="btn xs primary" type="button" on:click=move |_| { let i = id_r.get_value(); spawn_local(async move { let _ = api_post(&format!("/api/v1/issues/{}/resolve", url_encode(&i)), json!({})).await; app.trigger_refresh(); }); }>"Resolve"</button>
                                        </Show>
                                    </div>
                                }
                            }).collect_view()}
                        </div>
                    </div>
                </Show>

                <Show when=move || tab.get() == RequestsTab::Users && is_admin()>
                    <div class="two-col">
                        <div class="card">
                            <div class="card-head">
                                <div class="card-title">"Users & Quotas"</div>
                                <button class="btn sm" type="button" on:click=move |_| { spawn_local(async move { let _ = api_post("/api/v1/auth/plex/import-friends", json!({})).await; app.toast("ok", "Imported Plex friends"); app.trigger_refresh(); }); }>"Import Plex Friends"</button>
                            </div>
                            {move || users.get().into_iter().map(|u| {
                                let id = s_field(&u, &["id"]).to_string();
                                let name = s_field(&u, &["username", "email"]).to_string();
                                let role = s_field(&u, &["role"]).to_string();
                                let id_u = id.clone();
                                view! {
                                    <div class="subbox row">
                                        <div><strong class="sensitive-text">{name}</strong><div class="field-hint">{role.clone()}</div></div>
                                        <button class="btn xs" type="button" on:click=move |_| {
                                            let i = id_u.clone();
                                            let next = if role == "auto_approve" { "requester" } else { "auto_approve" };
                                            spawn_local(async move { let _ = api_patch(&format!("/api/v1/auth/users/{}", url_encode(&i)), json!({ "role": next })).await; app.trigger_refresh(); });
                                        }>"Toggle Auto-Approve"</button>
                                    </div>
                                }
                            }).collect_view()}
                        </div>
                        <div class="card">
                            <div class="card-head">
                                <div class="card-title">"Invite Links"</div>
                                <button
                                    class="btn sm primary"
                                    type="button"
                                    disabled=move || !app.is_module_compiled("requests")
                                    title=move || if app.is_module_compiled("requests") { "Create invite link" } else { "Disabled: requests/auth invites not compiled in this build" }
                                    on:click=move |_| {
                                        spawn_local(async move {
                                            match api_post("/api/v1/auth/invites", json!({ "assigned_role": "requester", "max_uses": 5 })).await {
                                                Ok(_) => {
                                                    app.toast("ok", "Created invite");
                                                    app.trigger_refresh();
                                                }
                                                Err(e) => app.toast("danger", e.to_string()),
                                            }
                                        });
                                    }
                                >"+ Create Invite"</button>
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
                                list.into_iter().map(|inv| {
                                    let code = s_field(&inv, &["code", "token"]).to_string();
                                    let id = s_field(&inv, &["id"]).to_string();
                                    let role = s_field(&inv, &["assigned_role", "role"]).to_string();
                                    let uses = i_field(&inv, &["uses", "used_count", "use_count"]);
                                    let max_uses = i_field(&inv, &["max_uses"]);
                                    let code_copy = code.clone();
                                    let id_d = id.clone();
                                    let meta = if max_uses > 0 {
                                        if role.is_empty() {
                                            format!("{uses}/{max_uses} uses")
                                        } else {
                                            format!("{role} · {uses}/{max_uses} uses")
                                        }
                                    } else if !role.is_empty() {
                                        role
                                    } else {
                                        String::new()
                                    };
                                    view! {
                                        <div class="subbox row">
                                            <div style="min-width:0;">
                                                <span class="mono sensitive-text">{code}</span>
                                                {(!meta.is_empty()).then(|| view! { <div class="field-hint">{meta}</div> })}
                                            </div>
                                            <div class="flex">
                                                <button class="btn xs" type="button" on:click=move |_| {
                                                    copy_to_clipboard(&code_copy);
                                                    app.toast("ok", "Invite code copied");
                                                }>"Copy Code"</button>
                                                <button class="btn xs danger" type="button" on:click=move |_| {
                                                    let i = id_d.clone();
                                                    spawn_local(async move {
                                                        match api_delete(&format!("/api/v1/auth/invites/{}", url_encode(&i))).await {
                                                            Ok(_) => {
                                                                app.toast("ok", "Invite revoked");
                                                                app.trigger_refresh();
                                                            }
                                                            Err(e) => app.toast("danger", e.to_string()),
                                                        }
                                                    });
                                                }>"Revoke"</button>
                                            </div>
                                        </div>
                                    }
                                }).collect_view().into_any()
                            }}
                        </div>
                    </div>
                </Show>

                <Show when=move || tab.get() == RequestsTab::Notifications && is_admin()>
                    <div class="card">
                        <div class="card-title">"Request Notification Channels"</div>
                        {move || {
                            if !app.is_module_running("notifications") {
                                return view! {
                                    <EmptyState
                                        title="Notifications module disabled in this build".to_string()
                                        detail="Enable notifications in monarr.toml or build features to configure channels.".to_string()
                                    />
                                }.into_any();
                            }
                            let list = notifs.get();
                            if list.is_empty() {
                                return view! { <EmptyState title="No notification channels configured".to_string() /> }.into_any();
                            }
                            list.into_iter().map(|n| {
                                view! { <div class="subbox row"><strong>{s_field(&n, &["name", "kind"]).to_string()}</strong><span class="badge">{s_field(&n, &["provider", "channel"]).to_string()}</span></div> }
                            }).collect_view().into_any()
                        }}
                    </div>
                </Show>
            </div>

            // Request Confirm Modal
            <Show when=move || !selected_item.get().is_null()>
                {move || {
                    let it = selected_item.get();
                    let title = s_field(&it, &["title", "name"]).to_string();
                    let kind = s_field(&it, &["media_type", "kind"]).to_string();
                    let tmdb_id = i_field(&it, &["tmdb_id", "id"]);
                    let overview = s_field(&it, &["overview", "description"]).to_string();
                    view! {
                        <div class="backdrop" on:click=move |_| selected_item.set(Value::Null)>
                            <div class="modal-card narrow" role="dialog" aria-modal="true" on:click=move |ev| ev.stop_propagation()>
                                <div class="modal-head"><h3>{title.clone()}</h3><button class="btn sm" type="button" on:click=move |_| selected_item.set(Value::Null)>"Close"</button></div>
                                <div class="modal-body">
                                    <p>{overview}</p>
                                    <button
                                        class="btn primary"
                                        type="button"
                                        on:click=move |_| {
                                            let t = title.clone();
                                            let k = if kind.is_empty() { "movie".to_string() } else { kind.clone() };
                                            spawn_local(async move {
                                                match api_post("/api/v1/requests", json!({ "title": t, "kind": k, "tmdb_id": tmdb_id })).await {
                                                    Ok(_) => { selected_item.set(Value::Null); app.toast("ok", "Request submitted"); app.trigger_refresh(); }
                                                    Err(e) => app.toast("danger", e.to_string()),
                                                }
                                            });
                                        }
                                    >"Submit Request"</button>
                                </div>
                            </div>
                        </div>
                    }
                }}
            </Show>
        </div>
    }
}
