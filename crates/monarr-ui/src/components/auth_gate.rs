use crate::api::{api_get, api_post, b_field, s_field, set_token};
use crate::components::dom::{self, IconKind};
use crate::json_lite::json;
use crate::state::{AppState, AuthSession};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

#[inline(never)]
fn enter_input(
    ty: Box<dyn Fn() -> &'static str + Send + Sync>,
    cls: &'static str,
    ph: &'static str,
    sig: RwSignal<String>,
    on_enter: Box<dyn Fn()>,
) -> AnyView {
    dom::enter_input(ty, cls, ph, sig, on_enter)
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
                    let window = crate::api::window();
                    if let Ok(history) = window.history() {
                        let path = window.location().pathname().unwrap_or_default();
                        let _ = history.replace_state_with_url(
                            &wasm_bindgen::JsValue::NULL,
                            "",
                            Some(&path),
                        );
                    }
                    return Some(code);
                }
            }
        }
    }
    None
}

fn finish_unlock(
    app: AppState,
    on_unlocked: &std::sync::Arc<dyn Fn() + Send + Sync>,
    me: crate::json_lite::Value,
) {
    app.toasts.set(Vec::new());
    app.auth.set(AuthSession::verified(&me));
    on_unlocked();
}

pub const LOGOUT_PENDING: &str = "monarr_logout_pending";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LogoutOutcome {
    SignedOut,
    BypassOrOpen,
    Pending,
}

fn classify_logout_me(me: &crate::json_lite::Value) -> LogoutOutcome {
    use crate::json_lite::Value;
    let auth_req = me
        .get("auth_required")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let authed = me.get("authenticated").and_then(Value::as_bool);
    let kind = s_field(me, &["kind"]);
    if authed == Some(false) {
        LogoutOutcome::SignedOut
    } else if !auth_req || kind == "lan_bypass" || (authed == Some(true) && kind == "admin_token") {
        LogoutOutcome::BypassOrOpen
    } else {
        LogoutOutcome::Pending
    }
}

fn is_safe_plex_auth_url(raw: &str) -> bool {
    let t = raw.trim();
    let Some(rest) = t.strip_prefix("https://") else {
        return false;
    };
    !rest.is_empty() && !t.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn plex_poll_delay_ms(attempt: u32) -> i32 {
    const DELAYS: [i32; 5] = [3000, 3500, 4000, 4500, 5000];
    DELAYS[(attempt as usize).min(DELAYS.len() - 1)]
}

fn sign_out_gate(app: AppState, on_unlocked: std::sync::Arc<dyn Fn() + Send + Sync>) -> AnyView {
    let busy = RwSignal::new(false);
    let retry = move || {
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        let cb = on_unlocked.clone();
        spawn_local(async move {
            let outcome = if api_post("/api/v1/auth/logout", json!({})).await.is_ok() {
                match api_get("/api/v1/auth/me").await {
                    Ok(me) => (classify_logout_me(&me), Some(me)),
                    Err(_) => (LogoutOutcome::Pending, None),
                }
            } else {
                (LogoutOutcome::Pending, None)
            };
            match outcome {
                (LogoutOutcome::SignedOut, _) => {
                    crate::api::remove_stored(LOGOUT_PENDING);
                    app.auth.update(|auth| auth.logout_pending = false);
                }
                (LogoutOutcome::BypassOrOpen, Some(me)) => {
                    crate::api::remove_stored(LOGOUT_PENDING);
                    finish_unlock(app, &cb, me);
                    app.for_session().toast(
                        "info",
                        "Session lock is unavailable in LAN-bypass or open-auth mode.",
                    );
                }
                _ => {
                    let _ = busy.try_set(false);
                }
            }
        });
    };
    retry();
    dom::el(
        "auth-gate",
        vec![dom::el(
            "auth-card",
            vec![
                dom::div_t("brand-title", "Session locked".into()),
                dom::dyn_v(move || {
                    if busy.get() {
                        dom::div_t("field-hint", "Confirming sign-out…".into())
                    } else {
                        dom::el(
                            "stack",
                            vec![
                                dom::div_t(
                                    "banner danger",
                                    "Sign-out was not confirmed. Retry before leaving this device."
                                        .into(),
                                ),
                                dom::btn("btn primary", "Retry sign-out", retry.clone()),
                            ],
                        )
                    }
                }),
            ],
        )],
    )
}

#[inline(never)]
pub fn auth_gate(on_unlocked: std::sync::Arc<dyn Fn() + Send + Sync>) -> AnyView {
    let app = expect_context::<AppState>();
    if app.auth.get_untracked().logout_pending {
        return sign_out_gate(app, on_unlocked);
    }
    let initial_invite = parse_invite_query();
    let invite_prefilled = RwSignal::new(initial_invite.is_some());
    let mode = RwSignal::new(
        if initial_invite.is_some() {
            "invite"
        } else {
            "token"
        }
        .to_string(),
    );
    let token_in = RwSignal::new(String::new());
    let reveal_tok = RwSignal::new(false);
    let remember = RwSignal::new(false);

    let user_in = RwSignal::new(String::new());
    let pass_in = RwSignal::new(String::new());

    let invite_code = RwSignal::new(initial_invite.unwrap_or_default());
    let invite_user = RwSignal::new(String::new());
    let invite_pass = RwSignal::new(String::new());

    let plex_status = RwSignal::new(String::new());
    let plex_code = RwSignal::new(String::new());
    let error_msg = RwSignal::new(String::new());
    let busy = RwSignal::new(false);

    let on_tok = on_unlocked.clone();
    let submit_token = move || {
        if busy.get_untracked() {
            return;
        }
        crate::api::clear_token();
        let tok = token_in.get_untracked().trim().to_string();
        if tok.is_empty() {
            error_msg.set("Enter an access token.".to_string());
            return;
        }
        busy.set(true);
        error_msg.set(String::new());
        let persist = remember.get_untracked();
        let cb = on_tok.clone();
        spawn_local(async move {
            let res = crate::api::verify_access_token(&tok).await;
            busy.set(false);
            match res {
                Ok(v)
                    if b_field(&v, &["authenticated"])
                        && s_field(&v, &["kind"]) == "admin_token" =>
                {
                    set_token(&tok, persist);
                    let _ = token_in.try_set(String::new());
                    let _ = reveal_tok.try_set(false);
                    finish_unlock(app, &cb, v);
                }
                Ok(_) => error_msg.set("Invalid access token.".to_string()),
                Err(e) => error_msg.set(e.message),
            }
        });
    };

    let on_pwd = on_unlocked.clone();
    let submit_password = move || {
        if busy.get_untracked() {
            return;
        }
        crate::api::clear_token();
        let u = user_in.get_untracked().trim().to_string();
        let p = pass_in.get_untracked();
        if u.is_empty() || p.is_empty() {
            error_msg.set("Enter username and password.".to_string());
            return;
        }
        busy.set(true);
        error_msg.set(String::new());
        let cb = on_pwd.clone();
        spawn_local(async move {
            let res = api_post(
                "/api/v1/auth/login",
                json!({ "username": u, "password": p }),
            )
            .await;
            let me = match res {
                Ok(_) => api_get("/api/v1/auth/me").await,
                Err(e) => Err(e),
            };
            busy.set(false);
            match me {
                Ok(me)
                    if b_field(&me, &["authenticated"]) && s_field(&me, &["kind"]) == "session" =>
                {
                    let _ = pass_in.try_set(String::new());
                    finish_unlock(app, &cb, me)
                }
                Ok(_) => error_msg.set("Sign-in succeeded, but session check failed.".to_string()),
                Err(e) => error_msg.set(e.message),
            }
        });
    };

    let on_plex = on_unlocked.clone();
    let start_plex = move || {
        if busy.get_untracked() {
            return;
        }
        crate::api::clear_token();
        busy.set(true);
        error_msg.set(String::new());
        plex_status.set("Creating Plex PIN...".to_string());
        let cb = on_plex.clone();
        spawn_local(async move {
            match api_post("/api/v1/auth/plex/pin", json!({})).await {
                Ok(v) => {
                    busy.set(false);
                    let id = crate::api::i_field(&v, &["id", "pin_id"]);
                    let code = s_field(&v, &["code"]).to_string();
                    let url = s_field(&v, &["auth_url", "url"]).to_string();
                    plex_code.set(code.clone());
                    plex_status.set(crate::api::fmt_wrap(
                        "Authorize PIN ",
                        &(code),
                        " at plex.tv/link — polling...",
                    ));
                    if !url.is_empty() && is_safe_plex_auth_url(&url) {
                        let _ = crate::api::window().open_with_url_and_target_and_features(
                            &url,
                            "_blank",
                            "noopener,noreferrer",
                        );
                    }
                    let mut transient_errs = 0u8;
                    for attempt in 0..30u32 {
                        gloo_wait_ms(plex_poll_delay_ms(attempt)).await;
                        if mode.try_get_untracked().as_deref() != Some("plex")
                            || plex_code.try_get_untracked().as_ref() != Some(&code)
                        {
                            return;
                        }
                        let poll =
                            api_get(&crate::api::fmt_pre("/api/v1/auth/plex/pin/", &(id))).await;
                        if mode.try_get_untracked().as_deref() != Some("plex")
                            || plex_code.try_get_untracked().as_ref() != Some(&code)
                        {
                            return;
                        }
                        match poll {
                            Ok(chk) => {
                                transient_errs = 0;
                                if b_field(&chk, &["authenticated", "authorized"]) {
                                    match api_get("/api/v1/auth/me").await {
                                        Ok(me) if b_field(&me, &["authenticated"]) => {
                                            finish_unlock(app, &cb, me);
                                            return;
                                        }
                                        Ok(_) => {
                                            let _ = plex_status.try_set(String::new());
                                            let _ = error_msg.try_set(
                                                "Plex authorized, but session check failed."
                                                    .to_string(),
                                            );
                                            return;
                                        }
                                        Err(e) => {
                                            let _ = plex_status.try_set(String::new());
                                            let _ = error_msg.try_set(e.message);
                                            return;
                                        }
                                    }
                                }
                            }
                            Err(e) if e.status == 429 => {
                                let _ = plex_status.try_set(String::new());
                                let _ = error_msg.try_set(
                                    "Too many Plex PIN checks (HTTP 429). Wait briefly and try again."
                                        .to_string(),
                                );
                                return;
                            }
                            Err(e) if (400..500).contains(&e.status) => {
                                let _ = plex_status.try_set(String::new());
                                let _ = error_msg.try_set(e.message);
                                return;
                            }
                            Err(e) => {
                                transient_errs = transient_errs.saturating_add(1);
                                if transient_errs >= 3 {
                                    let _ = plex_status.try_set(String::new());
                                    let _ = error_msg.try_set(e.message);
                                    return;
                                }
                                let _ = plex_status.try_set(
                                    "Temporary connection issue checking Plex PIN — retrying..."
                                        .to_string(),
                                );
                            }
                        }
                    }
                    let _ = plex_status.try_set("Plex PIN timed out. Try again.".to_string());
                }
                Err(e) => {
                    busy.set(false);
                    error_msg.set(e.message);
                }
            }
        });
    };

    let on_inv = on_unlocked;
    let submit_invite = move || {
        if busy.get_untracked() {
            return;
        }
        crate::api::clear_token();
        let code = invite_code.get_untracked().trim().to_string();
        let u = invite_user.get_untracked().trim().to_string();
        let p = invite_pass.get_untracked();
        if code.is_empty() || u.is_empty() || p.is_empty() {
            error_msg.set("Complete invite code, username, and password.".to_string());
            return;
        }
        busy.set(true);
        error_msg.set(String::new());
        let cb = on_inv.clone();
        spawn_local(async move {
            let res = api_post(
                "/api/v1/auth/invite/redeem",
                json!({ "code": code, "username": u, "password": p }),
            )
            .await;
            let me = match res {
                Ok(_) => {
                    invite_code.set(String::new());
                    invite_pass.set(String::new());
                    invite_prefilled.set(false);
                    api_get("/api/v1/auth/me").await
                }
                Err(e) => Err(e),
            };
            busy.set(false);
            match me {
                Ok(me)
                    if b_field(&me, &["authenticated"]) && s_field(&me, &["kind"]) == "session" =>
                {
                    finish_unlock(app, &cb, me)
                }
                Ok(_) => {
                    error_msg.set("Invite redeemed. Sign in with your new account.".to_string())
                }
                Err(e) => error_msg.set(e.message),
            }
        });
    };

    let mode_tabs = dom::el(
        "segmented w-full jc-c",
        [
            ("token", "Token"),
            ("password", "Password"),
            ("plex", "Plex PIN"),
            ("invite", "Invite"),
        ]
        .into_iter()
        .map(|(m, lbl)| {
            dom::btn_dyn(
                move || {
                    if mode.get() == m {
                        "seg-btn active"
                    } else {
                        "seg-btn"
                    }
                },
                move || busy.get(),
                move || lbl.to_string(),
                move || {
                    error_msg.set(String::new());
                    if m != "invite" && mode.get_untracked() == "invite" {
                        invite_code.set(String::new());
                        invite_prefilled.set(false);
                        invite_user.set(String::new());
                        invite_pass.set(String::new());
                    }
                    mode.set(m.to_string());
                },
            )
        })
        .collect(),
    );

    let panel = dom::dyn_v(move || match mode.get().as_str() {
        "password" => dom::el(
            "stack",
            vec![
                dom::input_sig("text", "", "Username or email", user_in),
                enter_input(
                    Box::new(|| "password"),
                    "",
                    "Password",
                    pass_in,
                    Box::new(submit_password.clone()),
                ),
                dom::btn_busy("btn primary", "Sign In", busy, submit_password.clone()),
            ],
        ),
        "plex" => dom::el(
            "stack",
            vec![
                dom::btn_busy("btn primary", "Sign in with Plex", busy, start_plex.clone()),
                dom::dyn_v(move || {
                    let c = plex_code.get();
                    if c.is_empty() {
                        dom::empty()
                    } else {
                        dom::div_t("subbox mono ta-c fs-18 fw-700", c)
                    }
                }),
                dom::dyn_v(move || {
                    let s = plex_status.get();
                    if s.is_empty() {
                        dom::empty()
                    } else {
                        dom::div_t("field-hint", s)
                    }
                }),
            ],
        ),
        "invite" => dom::el(
            "stack",
            vec![
                dom::show_if(
                    move || invite_prefilled.get(),
                    || {
                        dom::div_t(
                            "banner info",
                            "Invite code loaded — set a username & password to join".to_string(),
                        )
                    },
                ),
                dom::input_sig("text", "", "Invite code", invite_code),
                dom::input_sig("text", "", "Choose username", invite_user),
                enter_input(
                    Box::new(|| "password"),
                    "",
                    "Choose password",
                    invite_pass,
                    Box::new(submit_invite.clone()),
                ),
                dom::btn_busy(
                    "btn primary",
                    "Redeem Invite & Sign In",
                    busy,
                    submit_invite.clone(),
                ),
            ],
        ),
        _ => dom::el(
            "stack",
            vec![
                dom::el(
                    "flex",
                    vec![
                        enter_input(
                            Box::new(move || if reveal_tok.get() { "text" } else { "password" }),
                            "f-1",
                            ADMIN_TOKEN_PLACEHOLDER,
                            token_in,
                            Box::new(submit_token.clone()),
                        ),
                        dom::btn_dyn(
                            || "btn",
                            || false,
                            move || if reveal_tok.get() { "Hide" } else { "Show" }.to_string(),
                            move || reveal_tok.update(|v| *v = !*v),
                        ),
                        dom::btn_busy("btn primary", "Unlock", busy, submit_token.clone()),
                    ],
                ),
                dom::checkbox_row("check-row", "Keep unlocked in this browser", remember),
            ],
        ),
    });

    dom::el(
        "auth-gate",
        vec![dom::el(
            "auth-card",
            vec![
                dom::el(
                    "flex",
                    vec![
                        dom::span_kids("brand-badge", vec![dom::icon(IconKind::Brand, 18)]),
                        dom::el(
                            "",
                            vec![
                                dom::div_t("brand-title", "MONARR".to_string()),
                                dom::div_t(
                                    "field-hint",
                                    "Unified Media, Acquisition & HnR Control Plane".to_string(),
                                ),
                            ],
                        ),
                    ],
                ),
                mode_tabs,
                panel,
                dom::dyn_v(move || {
                    let e = error_msg.get();
                    if e.is_empty() {
                        dom::empty()
                    } else {
                        dom::div_t("banner danger", e)
                    }
                }),
                dom::div_t("subbox field-hint", ADMIN_AUTH_HINT.to_string()),
            ],
        )],
    )
}

const ADMIN_TOKEN_PLACEHOLDER: &str = "Token from /config/bootstrap.token or monarr.toml...";
const ADMIN_AUTH_HINT: &str = "Admins: paste your first-boot token from /config/bootstrap.token (Docker), <data_dir>/bootstrap.token, MONARR_AUTH_TOKEN, or monarr.toml (web.auth_token). Household members: sign in with Plex, local account, or an invite link.";

async fn gloo_wait_ms(ms: i32) {
    let p = js_sys::Promise::new(&mut |resolve, _| {
        let _ = crate::api::window()
            .set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms);
    });
    let _ = wasm_bindgen_futures::JsFuture::from(p).await;
}

#[cfg(test)]
mod tests {
    use super::{classify_logout_me, is_safe_plex_auth_url, plex_poll_delay_ms, LogoutOutcome};
    use crate::json_lite::json;

    #[test]
    fn classify_logout_me_avoids_lan_bypass_and_open_auth_lockout() {
        assert_eq!(
            classify_logout_me(&json!({ "authenticated": false, "auth_required": true })),
            LogoutOutcome::SignedOut
        );
        assert_eq!(
            classify_logout_me(&json!({
                "authenticated": true,
                "auth_required": true,
                "kind": "lan_bypass"
            })),
            LogoutOutcome::BypassOrOpen
        );
        assert_eq!(
            classify_logout_me(&json!({
                "authenticated": true,
                "auth_required": true,
                "kind": "admin_token"
            })),
            LogoutOutcome::BypassOrOpen
        );
        assert_eq!(
            classify_logout_me(&json!({
                "authenticated": true,
                "auth_required": false,
                "kind": "session"
            })),
            LogoutOutcome::BypassOrOpen
        );
        assert_eq!(
            classify_logout_me(&json!({
                "authenticated": true,
                "auth_required": true,
                "kind": "session"
            })),
            LogoutOutcome::Pending
        );
    }

    #[test]
    fn plex_auth_url_validation_and_backoff() {
        assert!(is_safe_plex_auth_url(
            "https://app.plex.tv/auth#!?code=ABCD"
        ));
        assert!(is_safe_plex_auth_url("https://plex.tv/link"));
        assert!(!is_safe_plex_auth_url("http://app.plex.tv/auth"));
        assert!(!is_safe_plex_auth_url("javascript:alert(1)"));
        assert!(!is_safe_plex_auth_url("https://"));
        assert!(!is_safe_plex_auth_url("https://plex.tv/link foo"));
        assert_eq!(plex_poll_delay_ms(0), 3000);
        assert_eq!(plex_poll_delay_ms(2), 4000);
        assert_eq!(plex_poll_delay_ms(20), 5000);
    }

    #[test]
    fn admin_auth_copy_cites_bootstrap_token_and_monarr_toml() {
        use super::{ADMIN_AUTH_HINT, ADMIN_TOKEN_PLACEHOLDER};
        assert!(ADMIN_TOKEN_PLACEHOLDER.contains("/config/bootstrap.token"));
        assert!(ADMIN_TOKEN_PLACEHOLDER.contains("monarr.toml"));
        assert!(ADMIN_AUTH_HINT.contains("/config/bootstrap.token"));
        assert!(ADMIN_AUTH_HINT.contains("<data_dir>/bootstrap.token"));
        assert!(ADMIN_AUTH_HINT.contains("MONARR_AUTH_TOKEN"));
        assert!(ADMIN_AUTH_HINT.contains("monarr.toml (web.auth_token)"));
    }
}
