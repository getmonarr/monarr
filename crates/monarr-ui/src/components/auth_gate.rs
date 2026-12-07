use crate::api::{api_get, api_post, b_field, s_field, set_token};
use crate::components::icons::IconKind;
use crate::state::{AppState, AuthSession, Route};
use crate::views::schedule::kit as sk;
use crate::views::settings_setup::set_kit as hk;
use leptos::prelude::*;
use serde_json::json;
use wasm_bindgen_futures::spawn_local;

#[inline(never)]
fn enter_input(
    ty: Box<dyn Fn() -> &'static str + Send + Sync>,
    style: &'static str,
    ph: &'static str,
    sig: RwSignal<String>,
    on_enter: Box<dyn Fn()>,
) -> AnyView {
    view! {
        <input
            type=ty
            style=style
            placeholder=ph
            prop:value=move || sig.get()
            on:input=move |ev| sig.set(event_target_value(&ev))
            on:keydown=move |ev| {
                if ev.key() == "Enter" {
                    on_enter();
                }
            }
        />
    }
    .into_any()
}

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
    let invite_prefilled = hk::sig_bool(initial_invite.is_some());
    let mode = hk::sig_str(if initial_invite.is_some() {
        "invite"
    } else {
        "token"
    });
    let token_in = hk::sig_str("");
    let reveal_tok = hk::sig_bool(false);
    let remember = hk::sig_bool(true);

    let user_in = hk::sig_str("");
    let pass_in = hk::sig_str("");

    let invite_code = RwSignal::new(initial_invite.unwrap_or_default());
    let invite_user = hk::sig_str("");
    let invite_pass = hk::sig_str("");

    let plex_status = hk::sig_str("");
    let plex_code = hk::sig_str("");
    let error_msg = hk::sig_str("");
    let busy = hk::sig_bool(false);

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

    let submit_token = move || {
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

    let submit_password = move || {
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

    let start_plex = move || {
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

    let submit_invite = move || {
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

    let mode_tabs = sk::el_s(
        "segmented",
        "width:100%;justify-content:center;",
        [
            ("token", "Token"),
            ("password", "Password"),
            ("plex", "Plex PIN"),
            ("invite", "Invite"),
        ]
        .into_iter()
        .map(|(m, lbl)| {
            sk::btn_dyn(
                move || {
                    if mode.get() == m {
                        "seg-btn active"
                    } else {
                        "seg-btn"
                    }
                },
                || false,
                move || lbl.to_string(),
                move || mode.set(m.to_string()),
            )
        })
        .collect(),
    );

    let panel = sk::dyn_v(move || match mode.get().as_str() {
        "password" => sk::el(
            "stack",
            vec![
                sk::input_sig("text", "", "", "Username or email", user_in),
                enter_input(
                    Box::new(|| "password"),
                    "",
                    "Password",
                    pass_in,
                    Box::new(submit_password),
                ),
                sk::btn_busy("btn primary", "Sign In", busy, submit_password),
            ],
        ),
        "plex" => sk::el(
            "stack",
            vec![
                sk::btn_busy("btn primary", "Sign in with Plex", busy, start_plex),
                sk::dyn_v(move || {
                    let c = plex_code.get();
                    if c.is_empty() {
                        sk::empty()
                    } else {
                        sk::div_ts(
                            "subbox mono",
                            "text-align:center;font-size:18px;font-weight:700;",
                            c,
                        )
                    }
                }),
                sk::dyn_v(move || {
                    let s = plex_status.get();
                    if s.is_empty() {
                        sk::empty()
                    } else {
                        sk::div_t("field-hint", s)
                    }
                }),
            ],
        ),
        "invite" => sk::el(
            "stack",
            vec![
                sk::show_if(
                    move || invite_prefilled.get(),
                    || {
                        sk::div_t(
                            "banner info",
                            "Invite code loaded — set a username & password to join".to_string(),
                        )
                    },
                ),
                sk::input_sig("text", "", "", "Invite code", invite_code),
                sk::input_sig("text", "", "", "Choose username", invite_user),
                enter_input(
                    Box::new(|| "password"),
                    "",
                    "Choose password",
                    invite_pass,
                    Box::new(submit_invite),
                ),
                sk::btn_busy(
                    "btn primary",
                    "Redeem Invite & Sign In",
                    busy,
                    submit_invite,
                ),
            ],
        ),
        _ => sk::el(
            "stack",
            vec![
                sk::el(
                    "flex",
                    vec![
                        enter_input(
                            Box::new(move || if reveal_tok.get() { "text" } else { "password" }),
                            "flex:1;",
                            "Access token from monarr.toml...",
                            token_in,
                            Box::new(submit_token),
                        ),
                        sk::btn_dyn(
                            || "btn",
                            || false,
                            move || if reveal_tok.get() { "Hide" } else { "Show" }.to_string(),
                            move || reveal_tok.update(|v| *v = !*v),
                        ),
                        sk::btn_busy("btn primary", "Unlock", busy, submit_token),
                    ],
                ),
                sk::checkbox_row("check-row", "Keep unlocked in this browser", remember),
            ],
        ),
    });

    sk::el(
        "auth-gate",
        vec![sk::el(
            "auth-card",
            vec![
                sk::el(
                    "flex",
                    vec![
                        sk::span_kids("brand-badge", vec![sk::icon(IconKind::Brand, 18)]),
                        sk::el(
                            "",
                            vec![
                                sk::div_t("brand-title", "MONARR".to_string()),
                                sk::div_t(
                                    "field-hint",
                                    "Unified Media, Acquisition & HnR Control Plane".to_string(),
                                ),
                            ],
                        ),
                    ],
                ),
                mode_tabs,
                panel,
                sk::dyn_v(move || {
                    let e = error_msg.get();
                    if e.is_empty() {
                        sk::empty()
                    } else {
                        sk::div_t("banner danger", e)
                    }
                }),
                sk::div_t(
                    "subbox field-hint",
                    "Admins: use your token from monarr.toml (web.auth_token). Household members: sign in with Plex, local account, or an invite link.".to_string(),
                ),
            ],
        )],
    )
}

async fn gloo_wait_ms(ms: i32) {
    let p = js_sys::Promise::new(&mut |resolve, _| {
        let _ = crate::api::window()
            .set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms);
    });
    let _ = wasm_bindgen_futures::JsFuture::from(p).await;
}
