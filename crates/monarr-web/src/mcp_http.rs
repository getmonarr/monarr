//! Streamable HTTP `/mcp` bridge, JSON-RPC module-unavailable envelopes, and MCP audit/event handlers.

use crate::auth;
use crate::middleware::{check_auth, json_control_result, json_err, EffectiveWebConfig};
use crate::WebAppState;
use axum::extract::Extension;
use axum::extract::Query;
use axum::extract::State;
use axum::http::header;
use axum::http::HeaderMap;
use axum::http::HeaderValue;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::Json;
use monarr_core::ModuleId;
use monarr_core::MonarrError;
use monarr_core::SecretString;
use monarr_kernel::McpHttpAuthContext;
use monarr_kernel::McpHttpAuthError;
use serde::Deserialize;
use serde_json::json;
use serde_json::Value;

#[derive(Debug, Deserialize)]
pub(crate) struct RecentEventsParams {
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct McpAuditParams {
    limit: Option<usize>,
}

fn mcp_unavailable_response(e: &MonarrError, raw_body: &[u8]) -> Response {
    let (module_opt, reason) = e.module_unavailable_info().unwrap_or((
        Some(ModuleId::Mcp),
        monarr_core::ModuleUnavailableReason::Disabled,
    ));
    let rpc_code: i64 = match reason {
        monarr_core::ModuleUnavailableReason::Disabled => -32010,
        monarr_core::ModuleUnavailableReason::NotCompiled => -32011,
    };
    let module_str = module_opt
        .map(|m| m.as_str().to_string())
        .unwrap_or_else(|| ModuleId::Mcp.as_str().to_string());
    let req_id = serde_json::from_slice::<Value>(raw_body)
        .ok()
        .and_then(|v| v.get("id").cloned())
        .unwrap_or(Value::Null);
    let state = reason.as_str();
    let body = json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "error": {
            "code": rpc_code,
            "message": e.to_string(),
            "data": {
                "code": reason.error_code(),
                "module": module_str,
                "state": state,
            }
        }
    });
    let mut resp = (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response();
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-monarr-module-unavailable"),
        HeaderValue::from_static("1"),
    );
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-monarr-module-state"),
        HeaderValue::from_static(state),
    );
    resp
}

pub(crate) async fn mcp_http_handler(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<auth::AuthPrincipal>>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !eff_cfg.enable_mcp_http
        || match &st.mcp {
            Some(bridge) => !bridge.http_enabled().await,
            None => false,
        }
    {
        return json_err(StatusCode::NOT_FOUND, "MCP over HTTP is disabled");
    }
    let principal = maybe_principal.and_then(|Extension(p)| p);
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let api_key = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let supplied_tok = bearer.or(api_key);
    let explicit_auth = match &st.mcp {
        Some(bridge) => bridge.requires_mcp_credentials().await,
        None => false,
    };
    let has_dedicated_mcp_tok =
        explicit_auth || st.mcp.as_ref().and_then(|m| m.auth_token()).is_some();
    let static_matched = if explicit_auth && supplied_tok.is_some_and(|t| t.starts_with("cap1.")) {
        false
    } else if let Some(mcp_tok) = st.mcp.as_ref().and_then(|m| m.auth_token()) {
        supplied_tok.is_some_and(|tok| SecretString::new(tok.to_string()) == *mcp_tok)
    } else if explicit_auth || supplied_tok.is_some_and(|tok| tok.starts_with("cap1.")) {
        false
    } else if let Some(ref p) = principal {
        if !p.is_admin {
            return json_err(
                StatusCode::FORBIDDEN,
                "forbidden: admin role required for MCP",
            );
        }
        true
    } else {
        eff_cfg.auth_token.as_ref().is_some_and(|t| !t.is_empty()) && check_auth(eff_cfg, &headers)
    };
    let auth_ctx: Option<McpHttpAuthContext> = if static_matched {
        None
    } else if let (Some(ref mcp), Some(tok)) = (&st.mcp, supplied_tok) {
        match mcp.authorize_http_token(tok).await {
            Ok(Some(ctx)) => Some(ctx),
            Ok(None) => return json_err(StatusCode::UNAUTHORIZED, "unauthorized"),
            Err(McpHttpAuthError::ScopeDenied(msg)) => {
                return json_err(StatusCode::FORBIDDEN, msg);
            }
            Err(McpHttpAuthError::Unauthorized(msg)) => {
                return json_err(StatusCode::UNAUTHORIZED, msg);
            }
        }
    } else if !has_dedicated_mcp_tok && principal.is_some() {
        return json_err(
            StatusCode::FORBIDDEN,
            "forbidden: admin role required for MCP",
        );
    } else {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    if let Err(e) = st.control.require_module_enabled(ModuleId::Mcp).await {
        return mcp_unavailable_response(&e, &body);
    }
    let Some(ref mcp) = st.mcp else {
        return mcp_unavailable_response(&MonarrError::ModuleNotCompiled(ModuleId::Mcp), &body);
    };
    let is_json_ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .map(str::trim)
        .is_some_and(|ct| ct.eq_ignore_ascii_case("application/json"));
    if !is_json_ct {
        return json_err(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Content-Type must be application/json",
        );
    }
    let max_bytes = mcp.max_message_bytes();
    if body.len() > max_bytes {
        return json_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("MCP JSON-RPC payload exceeds {max_bytes} byte limit"),
        );
    }
    match mcp.handle_jsonrpc_bytes_with_auth(&body, auth_ctx).await {
        Some(resp) => Json(resp).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

pub(crate) async fn api_mcp_audit_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(params): Query<McpAuditParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let limit = params.limit.unwrap_or(50).clamp(1, 200);
    json_control_result(st.control.mcp_audit_list(limit).await)
}

pub(crate) async fn api_events_recent(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(params): Query<RecentEventsParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let limit = params.limit.unwrap_or(40).clamp(1, 64);
    Json(json!({ "events": st.events.recent(limit) })).into_response()
}
