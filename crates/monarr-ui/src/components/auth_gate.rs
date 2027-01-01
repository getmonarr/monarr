use crate::api::{api_get, api_post, b_field, s_field, set_token};
use crate::components::dom::{self, IconKind};
use crate::json_lite::json;
use crate::state::{AppState, AuthSession, Route, SettingsTab, SetupTarget};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

#[inline(never)]
fn credential(
    label: &'static str,
    placeholder: &'static str,
    autocomplete: &'static str,
    value: RwSignal<String>,
    reveal: Option<RwSignal<bool>>,
    on_enter: Option<Box<dyn Fn()>>,
) -> AnyView {
    let kind = move || {
        if autocomplete == "username" || reveal.is_some_and(|shown| shown.get()) {
            "text"
        } else {
            "password"
        }
    };
    view! {
        <label class="field auth-field">
            <span class="field-label">{label}</span>
            <input type=kind placeholder=placeholder autocomplete=autocomplete
                autocapitalize="off" spellcheck="false"
                prop:value=move || value.get()
                on:input=move |ev| value.set(event_target_value(&ev))
                on:keydown=move |ev: web_sys::KeyboardEvent| {
                    if ev.key()=="Enter" && !ev.is_composing() {
                        if let Some(submit) = &on_enter {
                            ev.prevent_default();
                            submit();
                        }
                    }
                } />
        </label>
    }
    .into_any()
}

/// Keep unrelated route parameters byte-for-byte. The fragment wins over a
/// legacy query code, but all copies must disappear from the history entry.
fn split_invite_url(path: &str, query: &str, hash: &str) -> Option<(String, String)> {
    let mut clean = path.to_owned();
    let mut invite = None;
    for (prefix, part) in [('?', query), ('#', hash)] {
        let Some(params) = part.strip_prefix(prefix) else {
            continue;
        };
        let mut kept = Vec::new();
        let mut first = None;
        for pair in params.split('&') {
            if let Some((key, raw)) = pair.split_once('=') {
                if key.eq_ignore_ascii_case("invite") {
                    first.get_or_insert(raw);
                    continue;
                }
            }
            kept.push(pair);
        }
        if !kept.is_empty() {
            clean.push(prefix);
            clean.push_str(&kept.join("&"));
        }
        if let Some(code) = first {
            invite = Some(code);
        }
    }
    invite.map(|code| (clean, code.to_owned()))
}

pub(crate) fn take_invite_from_url() -> Option<String> {
    let window = crate::api::window();
    let loc = window.location();
    let (clean, raw) = split_invite_url(
        &loc.pathname().ok()?,
        &loc.search().ok()?,
        &loc.hash().ok()?,
    )?;
    if let Ok(history) = window.history() {
        let state = history.state().unwrap_or(wasm_bindgen::JsValue::NULL);
        let _ = history.replace_state_with_url(&state, "", Some(&clean));
    }
    let decoded = js_sys::decode_uri_component(&raw)
        .ok()
        .and_then(|j| j.as_string())
        .unwrap_or(raw);
    let code = decoded.trim();
    (!code.is_empty()).then(|| code.to_owned())
}

// A link belongs to the gate or to the already-open session, never both.
// Listen for the next link without rerendering this one as we consume it.
fn take_pending_invite(pending: RwSignal<Option<String>>) -> Option<String> {
    pending.track();
    pending.update_untracked(Option::take)
}

pub(crate) fn with_invite_notice(
    pending: RwSignal<Option<String>>,
    auth: &AuthSession,
    body: AnyView,
) -> AnyView {
    let message = if auth.kind == "lan_bypass" || !auth.auth_required {
        "This connection signs in automatically. To use the invitation, open the original link where Monarr asks you to sign in."
    } else {
        "You’re already signed in. To create another account, open the original invitation in a private browser window."
    };
    let notice = dom::dyn_v(move || {
        if take_pending_invite(pending).is_none() {
            return dom::empty();
        }
        dom::el_role(
            "banner info private-notice",
            "status",
            String::new(),
            false,
            vec![
                dom::text(message),
                dom::btn("btn sm", "Dismiss", move || pending.set(None)),
            ],
        )
    });
    view! { {notice} {body} }.into_any()
}

// Match Seerr’s new-password rules. Login still accepts legacy passwords.
pub(crate) fn new_password_error(password: &str) -> Option<&'static str> {
    if password.len() > 1024 {
        Some(
            "Shorten the password to 1,024 bytes or fewer. Some characters use more than one byte.",
        )
    } else if password.chars().count() < 8 {
        Some("Choose a password with at least 8 characters.")
    } else {
        None
    }
}

fn invite_error(status: u16, message: &str, code: &str) -> String {
    let detail = message.to_ascii_lowercase();
    if status == 429 {
        "Too many attempts. Wait a few minutes before trying again.".into()
    } else if detail.contains("expired") || detail.contains("uses exhausted") {
        "This invite has expired or has no uses left. Ask the server owner for a new link.".into()
    } else if status == 404 || detail.contains("invite code") && detail.contains("not found") {
        "This invite wasn’t found. Check the code or ask the server owner for a new link.".into()
    } else if detail.contains("verified external identity") {
        "This invite requires a linked media account. Ask the server owner for a local sign-in invite.".into()
    } else if status == 0 || status >= 500 {
        "We couldn’t confirm account creation. Try signing in with Password before using the invite again.".into()
    } else {
        // Server messages can include the private code verbatim.
        message.replace(code, "[invite code]")
    }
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
pub fn auth_gate(
    on_unlocked: std::sync::Arc<dyn Fn() + Send + Sync>,
    pending: RwSignal<Option<String>>,
) -> AnyView {
    let app = expect_context::<AppState>();
    if app.auth.get_untracked().logout_pending {
        return sign_out_gate(app, on_unlocked);
    }
    let initial_invite = take_pending_invite(pending);
    let invite_prefilled = RwSignal::new(initial_invite.is_some());
    let initial_setup =
        initial_invite.is_none() && app.auth.with_untracked(|auth| auth.setup_required);
    let mode = RwSignal::new(
        if initial_invite.is_some() {
            "invite"
        } else if initial_setup {
            "setup"
        } else {
            "token"
        }
        .to_string(),
    );
    let setup_user = RwSignal::new("admin".to_string());
    let setup_pass = RwSignal::new(String::new());
    let setup_tok = RwSignal::new(String::new());
    let reveal_setup_tok = RwSignal::new(false);
    let setup_next = RwSignal::new("transition".to_string());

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
                Ok(_)
                | Err(crate::api::ApiError {
                    status: 401 | 403, ..
                }) => error_msg.set(
                    "That token didn’t work. Check “Where do I find my token?” or sign in with your account."
                        .into(),
                ),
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
                Err(e) if e.status == 401 => error_msg.set("Check your username and password. Use Invite if you haven’t created an account yet.".into()),
                Err(e) => error_msg.set(e.message),
            }
        });
    };

    let on_plex = on_unlocked.clone();
    let start_plex = move || {
        if busy.get_untracked() || !plex_code.get_untracked().is_empty() {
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
                    if id <= 0 || code.is_empty() {
                        plex_status.set(String::new());
                        error_msg.set("Plex didn’t provide a code. Try again.".into());
                        return;
                    }
                    plex_code.set(code.clone());
                    plex_status.set("Approve sign-in in the Plex window. If it didn’t open, enter this code at plex.tv/link.".into());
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
                                        _ if mode.try_get_untracked().as_deref()
                                            != Some("plex")
                                            || plex_code.try_get_untracked().as_ref()
                                                != Some(&code) =>
                                        {
                                            return
                                        }
                                        Ok(me) if b_field(&me, &["authenticated"]) => {
                                            finish_unlock(app, &cb, me);
                                            return;
                                        }
                                        Ok(_) => {
                                            let _ = plex_code.try_set(String::new());
                                            let _ = plex_status.try_set(String::new());
                                            let _ = error_msg.try_set(
                                                "Plex authorized, but session check failed."
                                                    .to_string(),
                                            );
                                            return;
                                        }
                                        Err(e) => {
                                            let _ = plex_code.try_set(String::new());
                                            let _ = plex_status.try_set(String::new());
                                            let _ = error_msg.try_set(e.message);
                                            return;
                                        }
                                    }
                                }
                            }
                            Err(e) if e.status == 429 => {
                                let _ = plex_code.try_set(String::new());
                                let _ = plex_status.try_set(String::new());
                                let _ = error_msg.try_set(
                                    "Plex paused sign-in attempts. Wait a moment and request a new code."
                                        .to_string(),
                                );
                                return;
                            }
                            Err(e) if (400..500).contains(&e.status) => {
                                let _ = plex_code.try_set(String::new());
                                let _ = plex_status.try_set(String::new());
                                let _ = error_msg.try_set(e.message);
                                return;
                            }
                            Err(e) => {
                                transient_errs = transient_errs.saturating_add(1);
                                if transient_errs >= 3 {
                                    let _ = plex_code.try_set(String::new());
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
                    let _ = plex_code.try_set(String::new());
                    let _ = plex_status
                        .try_set("The code expired. Sign in with Plex to get another one.".into());
                }
                Err(e) => {
                    busy.set(false);
                    plex_status.set(String::new());
                    error_msg.set(e.message);
                }
            }
        });
    };

    let on_setup = on_unlocked.clone();
    let submit_setup = move || {
        if busy.get_untracked() {
            return;
        }
        crate::api::clear_token();
        let u = setup_user.get_untracked().trim().to_string();
        let p = setup_pass.get_untracked();
        let tok = setup_tok.get_untracked().trim().to_string();
        let loopback = app.auth.with_untracked(|a| a.loopback_onboarding);
        if u.is_empty() || p.is_empty() {
            error_msg.set("Choose an administrator username and password.".into());
            return;
        }
        if u.starts_with("__") {
            error_msg.set(
                "Choose a username that doesn’t start with __ so you can sign in again.".into(),
            );
            return;
        }
        if let Some(err) = new_password_error(&p) {
            error_msg.set(err.into());
            return;
        }
        if !loopback && tok.is_empty() {
            error_msg.set(
                "Enter the one-time bootstrap token from bootstrap.token for network setup.".into(),
            );
            return;
        }
        busy.set(true);
        error_msg.set(String::new());
        let next_dest = setup_next.get_untracked();
        let cb = on_setup.clone();
        spawn_local(async move {
            let mut payload = json!({
                "username": u.clone(),
                "password": p,
            });
            if !tok.is_empty() {
                payload["bootstrap_token"] = json!(tok);
            }
            let res = api_post("/api/v1/auth/bootstrap", payload).await;
            if let Err(e) = res {
                busy.set(false);
                if e.status == 409 {
                    user_in.set(u);
                    mode.set("password".into());
                }
                error_msg.set(e.message);
                return;
            }
            let _ = setup_pass.try_set(String::new());
            let _ = setup_tok.try_set(String::new());
            let _ = reveal_setup_tok.try_set(false);
            let me = api_get("/api/v1/auth/me").await;
            busy.set(false);
            match me {
                Ok(me) if b_field(&me, &["authenticated"]) => {
                    match next_dest.as_str() {
                        "folders" => app.open_setup(SetupTarget::Folders),
                        "transition" => app.navigate(Route::Settings(SettingsTab::Transition)),
                        _ => app.navigate(Route::Overview),
                    }
                    finish_unlock(app, &cb, me);
                }
                _ => {
                    user_in.set(u);
                    mode.set("password".into());
                    error_msg.set(
                        "Administrator account created. Sign in with your new password.".into(),
                    );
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
        if u.starts_with("__") {
            error_msg.set(
                "Choose a username that doesn’t start with __ so you can sign in again.".into(),
            );
            return;
        }
        if let Some(error) = new_password_error(&p) {
            error_msg.set(error.into());
            return;
        }
        busy.set(true);
        error_msg.set(String::new());
        let cb = on_inv.clone();
        spawn_local(async move {
            let result = api_post(
                "/api/v1/auth/invite/redeem",
                json!({ "code": code.clone(), "username": u.clone(), "password": p }),
            )
            .await;
            if let Err(e) = result {
                busy.set(false);
                error_msg.set(invite_error(e.status, &e.message, &code));
                return;
            }
            invite_code.set(String::new());
            invite_pass.set(String::new());
            invite_prefilled.set(false);
            let me = api_get("/api/v1/auth/me").await;
            busy.set(false);
            match me {
                Ok(me)
                    if b_field(&me, &["authenticated"]) && s_field(&me, &["kind"]) == "session" =>
                {
                    finish_unlock(app, &cb, me)
                }
                _ => {
                    // Redemption consumed the invite even if the session check failed.
                    user_in.set(u);
                    pass_in.set(String::new());
                    mode.set("password".into());
                    error_msg.set(
                        "Your account was created. Enter your new password to sign in.".into(),
                    );
                }
            }
        });
    };

    let mut methods = Vec::with_capacity(5);
    if app.auth.with_untracked(|a| a.setup_required) {
        methods.push(("setup", "First-run setup"));
    }
    methods.extend([
        ("token", "Admin token"),
        ("password", "Password"),
        ("plex", "Plex"),
        ("invite", "Invite"),
    ]);
    let mode_tabs = dom::el_role(
        "segmented w-full jc-c",
        "group",
        "Sign-in method".into(),
        false,
        methods
            .into_iter()
            .map(|(key, label)| {
                let current = move || mode.with(|v| v == key);
                view! {
                    <button type="button" class="seg-btn" class:active=current
                        aria-pressed=move || current().to_string() disabled=move || busy.get()
                        on:click=move |_| {
                            if mode.get_untracked() == key { return; }
                            error_msg.set(String::new());
                            reveal_tok.set(false);
                            reveal_setup_tok.set(false);
                            plex_code.set(String::new());
                            plex_status.set(String::new());
                            pass_in.set(String::new());
                            setup_pass.set(String::new());
                            invite_pass.set(String::new());
                            mode.set(key.to_string());
                        }>{label}</button>
                }
                .into_any()
            })
            .collect(),
    );
    let panel = dom::dyn_v(move || {
        match mode.get().as_str() {
        "setup" => {
            let loopback = app.auth.with(|a| a.loopback_onboarding);
            let mut fields = vec![
                if loopback {
                    dom::div_s(
                        "banner info",
                        "Local loopback connection verified (127.0.0.1 / ::1). Create your administrator account and launch right in — no bootstrap token required.",
                    )
                } else {
                    dom::el(
                        "stack",
                        vec![
                            dom::div_s(
                                "banner warn",
                                "Network first-run access detected. Enter the one-time token from bootstrap.token to create your administrator account.",
                            ),
                            dom::el(
                                "auth-token-row",
                                vec![
                                    credential(
                                        "One-time bootstrap token",
                                        ADMIN_TOKEN_PLACEHOLDER,
                                        "off",
                                        setup_tok,
                                        Some(reveal_setup_tok),
                                        None,
                                    ),
                                    dom::btn_dyn(
                                        || "btn",
                                        || false,
                                        move || {
                                            if reveal_setup_tok.get() {
                                                "Hide token"
                                            } else {
                                                "Show token"
                                            }
                                            .to_string()
                                        },
                                        move || reveal_setup_tok.update(|v| *v = !*v),
                                    ),
                                ],
                            ),
                            dom::details_box(
                                "auth-help",
                                "",
                                dom::text("Where do I find bootstrap.token?"),
                                vec![
                                    dom::p_s("field-hint", DOCKER_AUTH_HINT),
                                    dom::p_s("field-hint", NATIVE_AUTH_HINT),
                                ],
                            ),
                        ],
                    )
                },
                credential(
                    "Administrator username",
                    "admin",
                    "username",
                    setup_user,
                    None,
                    None,
                ),
                credential(
                    "Create password",
                    "At least 8 characters",
                    "new-password",
                    setup_pass,
                    None,
                    Some(Box::new(submit_setup.clone())),
                ),
                dom::field_select(
                    "After creating your account",
                    setup_next,
                    &[
                        (
                            "transition",
                            "Launch 1-click *arr Transition Studio (migrate Sonarr/Radarr/Prowlarr)",
                        ),
                        ("folders", "Add media folders & browse existing library"),
                        ("overview", "Open Monarr dashboard"),
                    ],
                ),
                dom::btn_dyn(
                    || "btn primary",
                    move || busy.get(),
                    move || {
                        if busy.get() {
                            "Setting up Monarr…".to_string()
                        } else {
                            match setup_next.get().as_str() {
                                "folders" => "Create admin & add media folders".to_string(),
                                "transition" => "Create admin & open Transition Studio".to_string(),
                                _ => "Create admin & open Monarr".to_string(),
                            }
                        }
                    },
                    submit_setup.clone(),
                ),
            ];
            fields.push(dom::p_s(
                "field-hint",
                "Already have an account or invite link? Choose Password or Invite above.",
            ));
            dom::el("stack", fields)
        }
        "password" => dom::el("stack",vec![
            dom::p_s("field-hint", "Use the account you created on this server."),
            credential("Username or email", "Username or email", "username", user_in, None, None),
            credential("Password", "Password", "current-password", pass_in, None, Some(Box::new(submit_password.clone()))),
            dom::btn_busy("btn primary", "Sign In", busy, submit_password.clone()),
        ]),
        "plex" => {
            let start = start_plex.clone();
            dom::el("stack",vec![
                dom::p_s("field-hint", "Use your Plex account if the server owner has enabled Plex sign-in."),
                dom::dyn_v(move || {
                    let code = plex_code.get();
                    if code.is_empty(){
                        dom::btn_busy("btn primary", "Sign in with Plex", busy, start.clone())
                    } else {
                        dom::el("stack",vec![
                            dom::div_t("subbox mono ta-c fs-18 fw-700", code),
                            dom::btn("btn","Stop waiting", move ||{
                                plex_code.set(String::new());
                                plex_status.set(String::new());
                            })
                        ])
                    }
                }),
                dom::el_role("field-hint","status",String::new(),false,vec![dom::dyn_v(move || dom::text_s(plex_status.get()))]),
            ])
        }
        "invite" => dom::el("stack",vec![
            dom::dyn_v(move || dom::p_s("field-hint", if invite_prefilled.get() {
                "Your invite code is filled in. If you refresh, reopen the original link."
            } else { "Use the code from the server owner to create an account." })),
            credential("Invite code","Paste your code","off",invite_code,None,None),
            credential("Choose a username","Username","username",invite_user,None,None),
            credential("Choose a password","At least 8 characters","new-password",invite_pass,None,Some(Box::new(submit_invite.clone()))),
            dom::btn_busy("btn primary","Create account and sign in",busy,submit_invite.clone()),
        ]),
        _ => dom::el("stack",vec![
            dom::p_s("field-hint","Use the admin token for setup. Already have an account? Choose Password or Plex. If you have an invite code, choose Invite."),
            dom::el("auth-token-row",vec![
                credential("Administrator token", ADMIN_TOKEN_PLACEHOLDER,"off",token_in,Some(reveal_tok),Some(Box::new(submit_token.clone()))),
                dom::btn_dyn(||"btn",||false,move||if reveal_tok.get() {"Hide token"} else {"Show token"}.to_string(),move||reveal_tok.update(|v| *v = !*v)),
            ]),
            dom::details_box("auth-help","",dom::text("Where do I find my token?"),vec![
                dom::p_s("field-hint",DOCKER_AUTH_HINT),
                dom::p_s("field-hint",NATIVE_AUTH_HINT),
                dom::p_s("field-hint",CONFIGURED_AUTH_HINT),
                dom::p_s("field-hint","Keep this token private. It gives full access to the server."),
            ]),
            dom::checkbox_row("check-row","Stay signed in on this trusted browser",remember),
            dom::btn_busy("btn primary","Sign in as administrator",busy,submit_token.clone()),
        ]),
    }
    });

    dom::el("auth-gate",vec![dom::el_role("auth-card","main","Sign in".into(), false,vec![
        view! {
            <h1 class="auth-title">
                {dom::icon(IconKind::Brand, 26)}
                {move || if mode.with(|m| m == "setup") { "Welcome to Monarr" } else { "Sign in to Monarr" }}
            </h1>
        }.into_any(),
        mode_tabs,
        panel,
        dom::dyn_v(move || {
            let e=error_msg.get();
            if e.is_empty() {dom::empty()} else {
                dom::el_role("banner danger","alert",String::new(),false,vec![dom::text_s(e)])
            }
        }),
    ])])
}

const ADMIN_TOKEN_PLACEHOLDER: &str = "Paste your token";
const DOCKER_AUTH_HINT: &str = "For first sign-in with Docker Compose, open ./config/bootstrap.token on the host or /config/bootstrap.token in the container.";
const NATIVE_AUTH_HINT: &str = "For first sign-in on a native install, open <data_dir>/bootstrap.token. This setup token expires when Monarr restarts with an admin who can sign in.";
const CONFIGURED_AUTH_HINT: &str = "Changed the token in the Vault? Use your saved replacement. A token written directly in monarr.toml (web.auth_token) takes priority on restart. Docker only reads MONARR_AUTH_TOKEN when creating that file.";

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
    fn invitation_codes_leave_the_url_without_rewriting_other_navigation() {
        use super::split_invite_url;
        for (search, hash, path, selected) in [
            ("", "#invite=new", "/requests", "new"),
            ("?invite=old", "", "/requests", "old"),
            ("?invite=old", "#invite=new", "/requests", "new"),
            (
                "?x=a%26b&Invite=one&invite=two",
                "#main-content",
                "/requests?x=a%26b#main-content",
                "one",
            ),
            (
                "?tab=tv",
                "#invite=a%2Bb&invite=two&more",
                "/requests?tab=tv#more",
                "a%2Bb",
            ),
        ] {
            let (clean, code) = split_invite_url("/requests", search, hash).unwrap();
            assert_eq!(clean, path);
            assert_eq!(code, selected);
        }
        assert!(split_invite_url("/", "?label=invite=here", "#requests").is_none());
    }

    #[test]
    fn new_password_bounds_count_characters_and_cap_bytes() {
        assert!(super::new_password_error("caféété").is_some());
        assert!(super::new_password_error("caféétés").is_none());
        assert!(super::new_password_error(&"é".repeat(512)).is_none());
        assert!(super::new_password_error(&"é".repeat(513)).is_some());
    }

    #[test]
    fn invite_recovery_distinguishes_exhausted_and_unconfirmed_without_echoing_codes() {
        for (status, raw, next) in [
            (404, "invite code 'private' not found", "Check the code"),
            (403, "invite code max uses exhausted", "new link"),
            (503, "private", "Password"),
            (400, "unexpected value private", "[invite code]"),
        ] {
            let message = super::invite_error(status, raw, "private");
            assert!(message.contains(next));
            assert!(!message.contains("private"));
        }
    }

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
    fn admin_auth_copy_distinguishes_first_sign_in_from_token_recovery() {
        use super::{
            ADMIN_TOKEN_PLACEHOLDER, CONFIGURED_AUTH_HINT, DOCKER_AUTH_HINT, NATIVE_AUTH_HINT,
        };
        assert_eq!(ADMIN_TOKEN_PLACEHOLDER, "Paste your token");
        assert!(DOCKER_AUTH_HINT.contains("./config/bootstrap.token"));
        assert!(DOCKER_AUTH_HINT.contains("/config/bootstrap.token"));
        assert!(NATIVE_AUTH_HINT.contains("<data_dir>/bootstrap.token"));
        assert!(NATIVE_AUTH_HINT.contains("restarts with an admin who can sign in"));
        assert!(CONFIGURED_AUTH_HINT.contains("MONARR_AUTH_TOKEN"));
        assert!(CONFIGURED_AUTH_HINT.contains("monarr.toml (web.auth_token)"));
        assert!(CONFIGURED_AUTH_HINT.contains("Vault"));
    }
}
