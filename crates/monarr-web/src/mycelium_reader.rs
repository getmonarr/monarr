//! Opt-in, same-origin standalone reader. This route has no embedded dispatch,
//! operator credential, cache, or authority to approve its own installation.
use crate::{
    auth::{extract_session_cookie, parse_principal_from_validation, AuthPrincipal},
    middleware::{self, EffectiveWebConfig},
    WebAppState,
};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use monarr_kernel::control::{MyceliumWebError as Error, MyceliumWebRead};
use serde_json::{json, Value};
use std::net::SocketAddr;

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let first = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(first)
}

fn session(principal: &AuthPrincipal) -> Option<&str> {
    if principal.kind != "session" || !principal.is_admin {
        return None;
    }
    principal.user_id.as_deref().filter(|id| !id.is_empty())
}

async fn dispatch(st: &WebAppState, req: Request) -> Result<Value, Error> {
    let cfg = req
        .extensions()
        .get::<EffectiveWebConfig>()
        .map(|cfg| cfg.0.as_ref())
        .unwrap_or(&st.cfg);
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .ok_or(Error::Denied)?
        .0
        .ip();
    let headers = req.headers();
    let host = header(headers, "host").ok_or(Error::Denied)?;
    let origin = header(headers, "origin").ok_or(Error::Denied)?;
    let scheme = middleware::expected_origin_scheme(cfg, headers, Some(peer));
    if !monarr_core::net::canonicalize_ip(peer).is_loopback()
        || !middleware::is_loopback_bind_addr(&cfg.bind_addr)
        || !middleware::is_loopback_bind_addr(host)
        || cfg.trusted_proxy_hops != 0
        || middleware::has_proxy_forwarding_header(headers)
        || !middleware::is_same_origin_header(origin, host, scheme)
        || (headers.contains_key("sec-fetch-site")
            && header(headers, "sec-fetch-site") != Some("same-origin"))
        || headers.contains_key(header::AUTHORIZATION)
        || headers.contains_key("x-api-key")
    {
        return Err(Error::Denied);
    }
    let user_id = req
        .extensions()
        .get::<Option<AuthPrincipal>>()
        .and_then(Option::as_ref)
        .and_then(session)
        .ok_or(Error::Denied)?
        .to_owned();
    let cookie = extract_session_cookie(headers).ok_or(Error::Denied)?;
    if req.uri().query().is_some()
        || !header(headers, "content-type")
            .and_then(|v| v.split(';').next())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
    {
        return Err(Error::InvalidRequest);
    }
    let body = axum::body::to_bytes(req.into_body(), 8192)
        .await
        .map_err(|_| Error::InvalidRequest)?;
    let request: MyceliumWebRead =
        serde_json::from_slice(&body).map_err(|_| Error::InvalidRequest)?;
    let value = st.control.mycelium_web_read(&user_id, request).await?;
    // A session may have been revoked or lost its administrator role while
    // the owner checked storage. Never deliver across that boundary.
    let check = st
        .control
        .seerr_validate_session(&cookie)
        .await
        .map_err(|_| Error::Denied)?;
    let current = parse_principal_from_validation(&check).ok_or(Error::Denied)?;
    if session(&current) != Some(user_id.as_str()) {
        return Err(Error::Denied);
    }
    Ok(value)
}

pub(crate) async fn read(State(st): State<WebAppState>, req: Request) -> Response {
    let mut response = match dispatch(&st, req).await {
        Ok(value) => Json(value).into_response(),
        Err(error) => {
            let (code, reason) = match error {
                Error::Denied => (StatusCode::FORBIDDEN, "reader_denied"),
                Error::InvalidRequest => (StatusCode::BAD_REQUEST, "invalid_request"),
                Error::StaleCursor => (StatusCode::CONFLICT, "stale_cursor"),
                Error::Unavailable => (StatusCode::SERVICE_UNAVAILABLE, "reader_unavailable"),
            };
            (code, Json(json!({"error":reason}))).into_response()
        }
    };
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}
