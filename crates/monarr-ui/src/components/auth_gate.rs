use crate::api::{api_get, api_post, b_field, s_field, set_token};
use crate::components::icons::{Icon, IconKind};
use crate::state::{AppState, AuthSession, Route};
use leptos::prelude::*;
use serde_json::json;
use wasm_bindgen_futures::spawn_local;

fn parse_invite_query() -> Option<String> {
    let search = crate::api::window().location().search().ok()?;
    for pair in search.trim_start_matches('?').split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k.eq_ignore_ascii_case("invite") {
                let decoded = js_sys::decode_uri_component(v)
                    .ok()
                    .and_then(|j| j.as_string())
                    .unwrap_or_else(|| v.to_string());
                let code = decoded.trim().to_string();
                if !code.is_empty() {
                    return Some(code);
                }
            }
        }
    }
    None
}

#[component]
pub fn AuthGate(on_unlocked: Callback<()>) -> impl IntoView {
    let app = expect_context::<AppState>();
    let initial_invite = parse_invite_query();
    let invite_prefilled = RwSignal::new(initial_invite.is_some());
    let mode = RwSignal::new(if initial_invite.is_some() {
        "invite".to_string()
    } else {
        "token".to_string()
    });
    let token_in = RwSignal::new(String::new());
    let reveal_tok = RwSignal::new(false);
    let remember = RwSignal::new(true);

    let user_in = RwSignal::new(String::new());
    let pass_in = RwSignal::new(String::new());

    let invite_code = RwSignal::new(initial_invite.unwrap_or_default());
    let invite_user = RwSignal::new(String::new());
    let invite_pass = RwSignal::new(String::new());

    let plex_status = RwSignal::new(String::new());
    let plex_code = RwSignal::new(String::new());
    let error_msg = RwSignal::new(String::new());
    let busy = RwSignal::new(false);

    let complete_unlock = move |me: serde_json::Value| {
        let is_admin = b_field(&me, &["is_admin"]);
        let role = s_field(&me, &["role"]).to_string();
        let username = s_field(&me, &["username"]).to_string();
        app.auth.set(AuthSession {
            checked: true,
            unlocked: true,
            auth_required: true,
            is_admin,
            role: if role.is_empty() {
                "admin".to_string()
            } else {
                role
            },
            username: if username.is_empty() {
                "user".to_string()
            } else {
                username
            },
            portal_preview: false,
        });
        if !is_admin {
            app.navigate(Route::Requests(crate::state::RequestsTab::Discover));
        }
        on_unlocked.run(());
    };

    let submit_token = move |_| {
        let tok = token_in.get_untracked().trim().to_string();
        if tok.is_empty() {
            error_msg.set("Enter an access token.".to_string());
            return;
        }
        busy.set(true);
        error_msg.set(String::new());
        set_token(&tok, remember.get_untracked());
        spawn_local(async move {
            let res = api_get("/api/v1/auth/me").await;
            busy.set(false);
            match res {
                Ok(v) if b_field(&v, &["authenticated"]) => complete_unlock(v),
                Ok(_) => error_msg.set("Invalid access token.".to_string()),
                Err(e) => error_msg.set(e.message),
            }
        });
    };

    let submit_password = move |_| {
        let u = user_in.get_untracked().trim().to_string();
        let p = pass_in.get_untracked();
        if u.is_empty() || p.is_empty() {
            error_msg.set("Enter username and password.".to_string());
            return;
        }
        busy.set(true);
        error_msg.set(String::new());
        spawn_local(async move {
            let res = api_post(
                "/api/v1/auth/login",
                json!({ "username": u, "password": p }),
            )
            .await;
            busy.set(false);
            match res {
                Ok(_) => match api_get("/api/v1/auth/me").await {
                    Ok(me) if b_field(&me, &["authenticated"]) => complete_unlock(me),
                    Ok(_) => {
                        error_msg.set("Sign-in succeeded, but session check failed.".to_string())
                    }
                    Err(e) => error_msg.set(e.message),
                },
                Err(e) => error_msg.set(e.message),
            }
        });
    };

    let start_plex = move |_| {
        busy.set(true);
        error_msg.set(String::new());
        plex_status.set("Creating Plex PIN...".to_string());
        spawn_local(async move {
            match api_post("/api/v1/auth/plex/pin", json!({})).await {
                Ok(v) => {
                    busy.set(false);
                    let id = crate::api::i_field(&v, &["id", "pin_id"]);
                    let code = s_field(&v, &["code"]).to_string();
                    let url = s_field(&v, &["auth_url", "url"]).to_string();
                    plex_code.set(code.clone());
                    plex_status.set(format!("Authorize PIN {code} at plex.tv/link — polling..."));
                    if !url.is_empty() {
                        let _ = crate::api::window().open_with_url_and_target(&url, "_blank");
                    }
                    // Poll up to 40 times
                    for _ in 0..40 {
                        gloo_wait_ms(2500).await;
                        if let Ok(chk) = api_get(&format!("/api/v1/auth/plex/pin/{id}")).await {
                            if b_field(&chk, &["authenticated", "authorized"]) {
                                if let Ok(me) = api_get("/api/v1/auth/me").await {
                                    if b_field(&me, &["authenticated"]) {
                                        complete_unlock(me);
                                        return;
                                    }
                                }
                            }
                        }
                    }
                    plex_status.set("Plex PIN timed out. Try again.".to_string());
                }
                Err(e) => {
                    busy.set(false);
                    error_msg.set(e.message);
                }
            }
        });
    };

    let submit_invite = move |_| {
        let code = invite_code.get_untracked().trim().to_string();
        let u = invite_user.get_untracked().trim().to_string();
        let p = invite_pass.get_untracked();
        if code.is_empty() || u.is_empty() || p.is_empty() {
            error_msg.set("Complete invite code, username, and password.".to_string());
            return;
        }
        busy.set(true);
        error_msg.set(String::new());
        spawn_local(async move {
            let res = api_post(
                "/api/v1/auth/invite/redeem",
                json!({ "code": code, "username": u, "password": p }),
            )
            .await;
            busy.set(false);
            match res {
                Ok(_) => match api_get("/api/v1/auth/me").await {
                    Ok(me) if b_field(&me, &["authenticated"]) => complete_unlock(me),
                    _ => {
                        error_msg.set("Invite redeemed; sign in with your new account.".to_string())
                    }
                },
                Err(e) => error_msg.set(e.message),
            }
        });
    };

    view! {
        <div class="auth-gate">
            <div class="auth-card">
                <div class="flex">
                    <span class="brand-badge">
                        <Icon kind=IconKind::Brand size=18 />
                    </span>
                    <div>
                        <div class="brand-title">"MONARR"</div>
                        <div class="field-hint">"Unified Media, Acquisition & HnR Control Plane"</div>
                    </div>
                </div>

                <div class="segmented" style="width:100%;justify-content:center;">
                    <button
                        class=move || if mode.get() == "token" { "seg-btn active" } else { "seg-btn" }
                        type="button"
                        on:click=move |_| mode.set("token".to_string())
                    >"Token"</button>
                    <button
                        class=move || if mode.get() == "password" { "seg-btn active" } else { "seg-btn" }
                        type="button"
                        on:click=move |_| mode.set("password".to_string())
                    >"Password"</button>
                    <button
                        class=move || if mode.get() == "plex" { "seg-btn active" } else { "seg-btn" }
                        type="button"
                        on:click=move |_| mode.set("plex".to_string())
                    >"Plex PIN"</button>
                    <button
                        class=move || if mode.get() == "invite" { "seg-btn active" } else { "seg-btn" }
                        type="button"
                        on:click=move |_| mode.set("invite".to_string())
                    >"Invite"</button>
                </div>

                <Show when=move || mode.get() == "token">
                    <div class="stack">
                        <div class="flex">
                            <input
                                type=move || if reveal_tok.get() { "text" } else { "password" }
                                placeholder="Access token from monarr.toml..."
                                style="flex:1;"
                                prop:value=move || token_in.get()
                                on:input=move |ev| token_in.set(event_target_value(&ev))
                                on:keydown=move |ev| {
                                    if ev.key() == "Enter" {
                                        submit_token(());
                                    }
                                }
                            />
                            <button class="btn" type="button" on:click=move |_| reveal_tok.update(|v| *v = !*v)>
                                {move || if reveal_tok.get() { "Hide" } else { "Show" }}
                            </button>
                            <button class="btn primary" type="button" disabled=move || busy.get() on:click=move |_| submit_token(())>
                                "Unlock"
                            </button>
                        </div>
                        <label class="check-row">
                            <input
                                type="checkbox"
                                prop:checked=move || remember.get()
                                on:change=move |ev| remember.set(event_target_checked(&ev))
                            />
                            <span>"Keep unlocked in this browser"</span>
                        </label>
                    </div>
                </Show>

                <Show when=move || mode.get() == "password">
                    <div class="stack">
                        <input
                            type="text"
                            placeholder="Username or email"
                            prop:value=move || user_in.get()
                            on:input=move |ev| user_in.set(event_target_value(&ev))
                        />
                        <input
                            type="password"
                            placeholder="Password"
                            prop:value=move || pass_in.get()
                            on:input=move |ev| pass_in.set(event_target_value(&ev))
                            on:keydown=move |ev| {
                                if ev.key() == "Enter" {
                                    submit_password(());
                                }
                            }
                        />
                        <button class="btn primary" type="button" disabled=move || busy.get() on:click=move |_| submit_password(())>
                            "Sign In"
                        </button>
                    </div>
                </Show>

                <Show when=move || mode.get() == "plex">
                    <div class="stack">
                        <button class="btn primary" type="button" disabled=move || busy.get() on:click=move |_| start_plex(())>
                            "Sign in with Plex"
                        </button>
                        {move || (!plex_code.get().is_empty()).then(|| view! {
                            <div class="subbox mono" style="text-align:center;font-size:18px;font-weight:700;">{plex_code.get()}</div>
                        })}
                        {move || (!plex_status.get().is_empty()).then(|| view! {
                            <div class="field-hint">{plex_status.get()}</div>
                        })}
                    </div>
                </Show>

                <Show when=move || mode.get() == "invite">
                    <div class="stack">
                        <Show when=move || invite_prefilled.get()>
                            <div class="banner info">"Invite code loaded — set a username & password to join"</div>
                        </Show>
                        <input
                            type="text"
                            placeholder="Invite code"
                            prop:value=move || invite_code.get()
                            on:input=move |ev| invite_code.set(event_target_value(&ev))
                        />
                        <input
                            type="text"
                            placeholder="Choose username"
                            prop:value=move || invite_user.get()
                            on:input=move |ev| invite_user.set(event_target_value(&ev))
                        />
                        <input
                            type="password"
                            placeholder="Choose password"
                            prop:value=move || invite_pass.get()
                            on:input=move |ev| invite_pass.set(event_target_value(&ev))
                            on:keydown=move |ev| {
                                if ev.key() == "Enter" {
                                    submit_invite(());
                                }
                            }
                        />
                        <button class="btn primary" type="button" disabled=move || busy.get() on:click=move |_| submit_invite(())>
                            "Redeem Invite & Sign In"
                        </button>
                    </div>
                </Show>

                <Show when=move || !error_msg.get().is_empty()>
                    <div class="banner danger">{move || error_msg.get()}</div>
                </Show>

                <div class="subbox field-hint">
                    "Admins: use your token from monarr.toml (web.auth_token). Household members: sign in with Plex, local account, or an invite link."
                </div>
            </div>
        </div>
    }
}

async fn gloo_wait_ms(ms: i32) {
    let p = js_sys::Promise::new(&mut |resolve, _| {
        let _ = crate::api::window()
            .set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms);
    });
    let _ = wasm_bindgen_futures::JsFuture::from(p).await;
}
