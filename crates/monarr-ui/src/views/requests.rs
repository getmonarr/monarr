use crate::api::{
    api_delete, api_get, api_patch, api_post, api_put, arr_field, b_field, copy_to_clipboard,
    i_field, s_field, spawn_mutation, url_encode,
};
use crate::components::modals::ui_kit as k;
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
    let selected_item = RwSignal::new(Value::Null);
    let issue_title = RwSignal::new(String::new());
    let issue_msg = RwSignal::new(String::new());

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let discover_ok = app.module_active("media-movies") || app.module_active("horizon");
        spawn_local(async move {
            if let Ok(v) = api_get("/api/v1/requests/quota").await {
                let _ = quota.try_set(v);
            }
            if discover_ok {
                if let Ok(v) = api_get("/api/v1/discover/trending").await {
                    let arr = if let Some(a) = v.as_array() {
                        a.clone()
                    } else {
                        arr_field(&v, &["results", "items"]).to_vec()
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
                            <button class="btn primary" type="button" disabled=move || !app.module_active("requests") on:click=move |_| {
                                let t = issue_title.get_untracked();
                                let m = issue_msg.get_untracked();
                                spawn_local(async move {
                                    match api_post("/api/v1/issues", json!({ "title": t, "message": m })).await {
                                        Ok(_) => { let _ = issue_title.try_set(String::new()); let _ = issue_msg.try_set(String::new()); app.toast("ok", "Issue submitted"); app.trigger_refresh(); }
                                        Err(e) => app.toast("danger", e.to_string()),
                                    }
                                });
                            }>"Submit Issue"</button>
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
                                    let id_r = StoredValue::new(id.clone());
                                    view! {
                                        <div class="subbox row">
                                            <div><strong>{t}</strong><div class="field-hint">{st}</div></div>
                                            <Show when=is_admin>
                                                <button class="btn xs primary" type="button" on:click=move |_| { let i = id_r.get_value(); spawn_local(async move { let _ = api_post(&format!("/api/v1/issues/{}/resolve", url_encode(&i)), json!({})).await; app.trigger_refresh(); }); }>"Resolve"</button>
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
                                                    copy_to_clipboard(app, &code_copy, "Invite code copied");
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

                {k::show_if(
                    Box::new(move || tab.get() == RequestsTab::Notifications && is_admin()),
                    Box::new(move || render_notifications_workspace(app)),
                )}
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

fn split_csv(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn render_notifications_workspace(app: AppState) -> AnyView {
    let email_st = RwSignal::new(Value::Null);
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
                    Ok(v) => channels.set(arr_field(&v, &["channels", "items"]).to_vec()),
                    Err(e) => app.toast("danger", format!("Channels load failed: {e}")),
                }
            } else {
                channels.set(Vec::new());
            }
        });
    });

    let save_email = move || {
        let proto = em_in_proto.get_untracked();
        let in_port: u16 = em_in_port
            .get_untracked()
            .trim()
            .parse()
            .unwrap_or(if proto == "pop3" { 995 } else { 993 });
        let smtp_port: u16 = em_smtp_port.get_untracked().trim().parse().unwrap_or(587);
        let mut body = json!({
            "enabled": em_enabled.get_untracked(),
            "notify_on_events": em_notify.get_untracked(),
            "mode": em_mode.get_untracked(),
            "address": em_addr.get_untracked().trim(),
            "display_name": em_name.get_untracked().trim(),
            "notify_to": split_csv(&em_to.get_untracked()),
            "username": em_user.get_untracked().trim(),
            "smtp_host": em_smtp_host.get_untracked().trim(),
            "smtp_port": smtp_port,
            "smtp_tls": em_smtp_tls.get_untracked(),
            "incoming_protocol": proto,
            "muddlemail_url": em_mm_url.get_untracked().trim(),
            "muddlemail_domain": em_mm_domain.get_untracked().trim(),
        });
        if let Some(obj) = body.as_object_mut() {
            if proto == "pop3" {
                obj.insert("pop3_host".into(), json!(em_in_host.get_untracked().trim()));
                obj.insert("pop3_port".into(), json!(in_port));
                obj.insert("pop3_tls".into(), json!(em_in_tls.get_untracked()));
            } else {
                obj.insert("imap_host".into(), json!(em_in_host.get_untracked().trim()));
                obj.insert("imap_port".into(), json!(in_port));
                obj.insert("imap_tls".into(), json!(em_in_tls.get_untracked()));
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
        spawn_local(async move {
            match api_put("/api/v1/email/config", body).await {
                Ok(v) => {
                    em_pass.set(String::new());
                    em_mm_tok.set(String::new());
                    hydrate_email(&v);
                    app.toast("ok", "Email configuration saved");
                }
                Err(e) => app.toast("danger", e.to_string()),
            }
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
                    k::btn(
                        "btn sm",
                        "Provision MuddleMail",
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
                            em_mm_tok.set(String::new());
                            spawn_mutation(
                                app,
                                "POST",
                                "/api/v1/email/provision".to_string(),
                                Some(payload),
                                "MuddleMail mailbox provisioned",
                                Some(local_tick),
                            );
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
                    k::btn("btn sm primary", "Save Email Config", Box::new(save_email)),
                    k::btn(
                        "btn sm",
                        "Test Connection",
                        Box::new(move || {
                            spawn_local(async move {
                                match api_post("/api/v1/email/test", json!({})).await {
                                    Ok(v)
                                        if v.get("ok").and_then(Value::as_bool) == Some(false) =>
                                    {
                                        let err = s_field(&v, &["error", "message", "detail"]);
                                        app.toast(
                                            "danger",
                                            if err.is_empty() {
                                                "Email connection test failed"
                                            } else {
                                                err
                                            },
                                        );
                                    }
                                    Ok(_) => app.toast("ok", "Email connection test passed"),
                                    Err(e) => app.toast("danger", e.to_string()),
                                }
                            });
                        }),
                    ),
                ],
            ),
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
                    k::btn(
                        "btn sm",
                        "Send Email",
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
                            spawn_mutation(
                                app,
                                "POST",
                                "/api/v1/email/send".to_string(),
                                Some(payload),
                                "Test email sent",
                                Some(local_tick),
                            );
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
