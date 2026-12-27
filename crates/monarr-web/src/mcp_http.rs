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
    connect_info: Option<Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<auth::AuthPrincipal>>>,
    headers: HeaderMap,
    body: axum::body::Body,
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
        .and_then(|v| {
            let trimmed = v.trim();
            trimmed
                .get(..7)
                .is_some_and(|p| p.eq_ignore_ascii_case("bearer "))
                .then(|| trimmed[7..].trim())
        })
        .filter(|s| !s.is_empty());
    let api_key = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let supplied_tok = bearer.or(api_key);
    // Strict cross-plane token separation: swarm standing leases (`scap1.`) and
    // unlinkable billing vouchers (`svch1.`) MUST fail closed on `/mcp` even if a
    // static token or cookie session is also configured.
    if supplied_tok.is_some_and(|tok| tok.starts_with("scap1.") || tok.starts_with("svch1.")) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let explicit_auth = match &st.mcp {
        Some(bridge) => bridge.requires_mcp_credentials().await,
        None => false,
    };
    let has_dedicated_mcp_tok =
        explicit_auth || st.mcp.as_ref().and_then(|m| m.auth_token()).is_some();
    let static_matched = if explicit_auth {
        false
    } else if let Some(mcp_tok) = st.mcp.as_ref().and_then(|m| m.auth_token()) {
        supplied_tok.is_some_and(|tok| SecretString::new(tok.to_string()) == *mcp_tok)
    } else if supplied_tok.is_some_and(|tok| tok.starts_with("cap1.")) {
        false
    } else if let Some(ref p) = principal {
        if !p.is_admin {
            return json_err(
                StatusCode::FORBIDDEN,
                "forbidden: admin role required for MCP",
            );
        }
        let has_web_tok = eff_cfg.auth_token.as_ref().is_some_and(|t| !t.is_empty());
        let peer_ip = connect_info.map(|Extension(axum::extract::ConnectInfo(sa))| sa.ip());
        if p.kind == "admin_token"
            && !has_web_tok
            && !crate::middleware::allows_zero_user_direct_loopback(eff_cfg, &headers, peer_ip)
        {
            return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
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
    let max_bytes = st
        .mcp
        .as_ref()
        .map_or(24 * 1024 * 1024, |m| m.max_message_bytes());
    if let Some(cl) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<usize>().ok())
    {
        if cl > max_bytes {
            return json_err(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("MCP JSON-RPC payload exceeds {max_bytes} byte limit"),
            );
        }
    }
    let body = match axum::body::to_bytes(body, max_bytes).await {
        Ok(b) => b,
        Err(_) => {
            return json_err(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("MCP JSON-RPC payload exceeds {max_bytes} byte limit"),
            );
        }
    };
    if let Err(e) = st.control.require_module_enabled(ModuleId::Mcp).await {
        return mcp_unavailable_response(&e, &body);
    }
    let Some(ref mcp) = st.mcp else {
        return mcp_unavailable_response(&MonarrError::ModuleNotCompiled(ModuleId::Mcp), &body);
    };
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

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::Request;
    use monarr_core::config::WebConfig;
    use monarr_core::EventBus;
    use monarr_kernel::{ControlPlane, McpHttpBridge};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::task::Poll;

    struct MinimalControl;

    #[async_trait]
    impl ControlPlane for MinimalControl {
        async fn require_module_enabled(&self, _id: ModuleId) -> monarr_core::Result<()> {
            Ok(())
        }
        async fn status_json(&self) -> monarr_core::Result<Value> {
            Ok(json!({}))
        }
        async fn list_modules(&self) -> Vec<monarr_core::ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(
            &self,
            _id: ModuleId,
            _enabled: bool,
        ) -> monarr_core::Result<monarr_core::ModuleDescriptor> {
            Err(MonarrError::Policy("not implemented in test stub".into()))
        }
        async fn get_redacted_config(&self) -> monarr_core::Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> monarr_core::Result<Value> {
            Err(MonarrError::Policy("not implemented in test stub".into()))
        }
    }

    struct StubMcpBridge {
        max_bytes: usize,
        auth_token: Option<SecretString>,
    }

    #[async_trait]
    impl McpHttpBridge for StubMcpBridge {
        fn http_path(&self) -> &str {
            "/mcp"
        }

        async fn http_enabled(&self) -> bool {
            true
        }

        fn auth_token(&self) -> Option<&SecretString> {
            self.auth_token.as_ref()
        }

        fn max_message_bytes(&self) -> usize {
            self.max_bytes
        }

        async fn handle_jsonrpc_bytes(&self, _body: &[u8]) -> Option<Value> {
            Some(json!({ "jsonrpc": "2.0", "id": 1, "result": {} }))
        }
    }

    fn stalled_counting_body(polled: Arc<AtomicBool>) -> Body {
        Body::from_stream(futures::stream::poll_fn(move |_cx| {
            polled.store(true, Ordering::SeqCst);
            Poll::<Option<Result<axum::body::Bytes, std::io::Error>>>::Pending
        }))
    }

    fn chunked_body(chunk_len: usize, chunks: usize, count: Arc<AtomicUsize>) -> Body {
        let mut remaining = chunks;
        Body::from_stream(futures::stream::poll_fn(move |_cx| {
            if remaining == 0 {
                return Poll::Ready(None);
            }
            remaining -= 1;
            count.fetch_add(chunk_len, Ordering::SeqCst);
            Poll::Ready(Some(Ok::<axum::body::Bytes, std::io::Error>(
                axum::body::Bytes::from(vec![b' '; chunk_len]),
            )))
        }))
    }

    fn make_state(enable_mcp_http: bool, max_bytes: usize) -> WebAppState {
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("web-secret")),
                enable_ui: false,
                enable_mcp_http,
                ..Default::default()
            },
            control: Arc::new(MinimalControl),
            mcp: Some(Arc::new(StubMcpBridge {
                max_bytes,
                auth_token: Some(SecretString::new("mcp-secret")),
            })),
            events: EventBus::default(),
        }
    }

    #[tokio::test]
    async fn mcp_http_rejects_disabled_unauth_bad_ct_and_oversize_before_reading_body() {
        // 1. Disabled -> 404 without polling stalled body.
        let polled = Arc::new(AtomicBool::new(false));
        let st_disabled = make_state(false, 1024);
        let resp = mcp_http_handler(
            State(st_disabled),
            None,
            None,
            None,
            HeaderMap::new(),
            stalled_counting_body(polled.clone()),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert!(!polled.load(Ordering::SeqCst));

        // 2. Unauthenticated -> 401 without polling stalled body.
        let polled = Arc::new(AtomicBool::new(false));
        let st = make_state(true, 1024);
        let resp = mcp_http_handler(
            State(st.clone()),
            None,
            None,
            None,
            HeaderMap::new(),
            stalled_counting_body(polled.clone()),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert!(!polled.load(Ordering::SeqCst));

        // 3. Wrong Content-Type -> 415 without polling stalled body.
        let polled = Arc::new(AtomicBool::new(false));
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer mcp-secret"),
        );
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        let resp = mcp_http_handler(
            State(st.clone()),
            None,
            None,
            None,
            headers,
            stalled_counting_body(polled.clone()),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert!(!polled.load(Ordering::SeqCst));

        // 4. Oversize Content-Length -> 413 without polling stalled body.
        let polled = Arc::new(AtomicBool::new(false));
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer mcp-secret"),
        );
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("2048"));
        let resp = mcp_http_handler(
            State(st.clone()),
            None,
            None,
            None,
            headers,
            stalled_counting_body(polled.clone()),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(!polled.load(Ordering::SeqCst));

        // 5. Streaming body without Content-Length exceeding max_bytes stops early with 413.
        let read_bytes = Arc::new(AtomicUsize::new(0));
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer mcp-secret"),
        );
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        let resp = mcp_http_handler(
            State(st.clone()),
            None,
            None,
            None,
            headers.clone(),
            chunked_body(512, 10, read_bytes.clone()),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(
            read_bytes.load(Ordering::SeqCst) <= 1536,
            "stream cap must stop reading shortly after max_bytes, read={}",
            read_bytes.load(Ordering::SeqCst)
        );

        // 6. Valid authenticated JSON request succeeds with 200 OK.
        let req = Request::builder()
            .header(header::AUTHORIZATION, "Bearer mcp-secret")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
            .unwrap();
        let (parts, body) = req.into_parts();
        let ok = mcp_http_handler(State(st), None, None, None, parts.headers, body).await;
        assert_eq!(ok.status(), StatusCode::OK);
    }
}
