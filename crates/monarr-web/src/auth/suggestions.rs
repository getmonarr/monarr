//! Session-only local opt-in suggestions handlers (`/api/v1/requests/suggestions`).

use super::AuthPrincipal;
use crate::{json_err, monarr_err_response, WebAppState};
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

const MAX_SUGGESTIONS_RESULTS: usize = 12;
const SUGGESTIONS_REASON: &str = "Matches your watched genres";

fn with_no_store_private(mut resp: Response) -> Response {
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    resp
}

fn require_session_user_id(
    headers: &HeaderMap,
    principal: Option<&AuthPrincipal>,
) -> std::result::Result<String, Response> {
    if headers.contains_key("x-api-key") {
        return Err(with_no_store_private(json_err(
            StatusCode::FORBIDDEN,
            "forbidden: API key authentication not permitted",
        )));
    }
    let Some(p) = principal else {
        return Err(with_no_store_private(json_err(
            StatusCode::UNAUTHORIZED,
            "unauthorized: session authentication required",
        )));
    };
    if p.kind != "session" {
        return Err(with_no_store_private(json_err(
            StatusCode::FORBIDDEN,
            "forbidden: session authentication required",
        )));
    }
    let Some(uid) = p
        .user_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
    else {
        return Err(with_no_store_private(json_err(
            StatusCode::UNAUTHORIZED,
            "unauthorized: session has no verified user id",
        )));
    };
    Ok(uid.to_string())
}

fn reject_query(uri: &Uri) -> std::result::Result<(), Response> {
    if uri.query().is_some() {
        return Err(with_no_store_private(json_err(
            StatusCode::BAD_REQUEST,
            "query parameters are not permitted on suggestions endpoint",
        )));
    }
    Ok(())
}

fn parse_strict_suggestion_action(body: &[u8]) -> std::result::Result<Value, Response> {
    if body.is_empty() {
        return Err(with_no_store_private(json_err(
            StatusCode::BAD_REQUEST,
            "request body must be a JSON object",
        )));
    }
    let val: Value = serde_json::from_slice(body).map_err(|_| {
        with_no_store_private(json_err(StatusCode::BAD_REQUEST, "invalid JSON body"))
    })?;
    let Some(obj) = val.as_object() else {
        return Err(with_no_store_private(json_err(
            StatusCode::BAD_REQUEST,
            "request body must be a JSON object",
        )));
    };
    let Some(op) = obj.get("op").and_then(Value::as_str) else {
        return Err(with_no_store_private(json_err(
            StatusCode::BAD_REQUEST,
            "missing or invalid 'op' field",
        )));
    };
    match op {
        "consent" => {
            if obj.len() != 2 {
                return Err(with_no_store_private(json_err(
                    StatusCode::BAD_REQUEST,
                    "unexpected fields for 'consent' action",
                )));
            }
            let Some(enabled) = obj.get("enabled").and_then(Value::as_bool) else {
                return Err(with_no_store_private(json_err(
                    StatusCode::BAD_REQUEST,
                    "'enabled' must be a boolean",
                )));
            };
            Ok(json!({ "op": "consent", "enabled": enabled }))
        }
        "watched" => {
            if obj.len() != 2 {
                return Err(with_no_store_private(json_err(
                    StatusCode::BAD_REQUEST,
                    "unexpected fields for 'watched' action",
                )));
            }
            let Some(raw_id) = obj.get("request_id").and_then(Value::as_str) else {
                return Err(with_no_store_private(json_err(
                    StatusCode::BAD_REQUEST,
                    "'request_id' must be a non-empty string",
                )));
            };
            let request_id = raw_id.trim();
            if request_id.is_empty()
                || request_id.len() > 128
                || request_id.chars().any(char::is_control)
            {
                return Err(with_no_store_private(json_err(
                    StatusCode::BAD_REQUEST,
                    "'request_id' must be a valid non-empty string",
                )));
            }
            Ok(json!({ "op": "watched", "request_id": request_id }))
        }
        "dismiss" => {
            if obj.len() != 3 {
                return Err(with_no_store_private(json_err(
                    StatusCode::BAD_REQUEST,
                    "unexpected fields for 'dismiss' action",
                )));
            }
            let Some(kind) = obj.get("kind").and_then(Value::as_str) else {
                return Err(with_no_store_private(json_err(
                    StatusCode::BAD_REQUEST,
                    "'kind' must be 'movie' or 'tv'",
                )));
            };
            if !matches!(kind, "movie" | "tv") {
                return Err(with_no_store_private(json_err(
                    StatusCode::BAD_REQUEST,
                    "'kind' must be 'movie' or 'tv'",
                )));
            }
            let Some(provider_id) = obj
                .get("provider_id")
                .and_then(Value::as_u64)
                .filter(|&id| id > 0 && i64::try_from(id).is_ok())
            else {
                return Err(with_no_store_private(json_err(
                    StatusCode::BAD_REQUEST,
                    "'provider_id' must be a positive integer",
                )));
            };
            Ok(json!({
                "op": "dismiss",
                "kind": kind,
                "provider_id": provider_id,
            }))
        }
        _ => Err(with_no_store_private(json_err(
            StatusCode::BAD_REQUEST,
            "unsupported suggestions 'op'",
        ))),
    }
}

fn sanitize_suggestions_response(val: Value) -> Value {
    let enabled = val.get("enabled").and_then(Value::as_bool).unwrap_or(false);
    if !enabled {
        return json!({
            "enabled": false,
            "results": [],
        });
    }
    let mut results = Vec::new();
    if let Some(items) = val.get("results").and_then(Value::as_array) {
        for item in items {
            if results.len() >= MAX_SUGGESTIONS_RESULTS {
                break;
            }
            let Some(obj) = item.as_object() else {
                continue;
            };
            let Some(kind) = obj
                .get("kind")
                .and_then(Value::as_str)
                .filter(|k| matches!(*k, "movie" | "tv"))
            else {
                continue;
            };
            let Some(provider_id) = obj
                .get("provider_id")
                .and_then(Value::as_u64)
                .filter(|&id| id > 0 && i64::try_from(id).is_ok())
            else {
                continue;
            };
            let Some(title) = obj
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
            else {
                continue;
            };
            let year = match obj.get("year") {
                None | Some(Value::Null) => Value::Null,
                Some(v) => match v.as_i64() {
                    Some(y) if (1800..=2200).contains(&y) => json!(y),
                    _ => Value::Null,
                },
            };
            results.push(json!({
                "kind": kind,
                "provider_id": provider_id,
                "title": title,
                "year": year,
                "reason": SUGGESTIONS_REASON,
            }));
        }
    }
    json!({
        "enabled": true,
        "results": results,
    })
}

pub(crate) async fn api_requests_suggestions_get(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(resp) = reject_query(&uri) {
        return resp;
    }
    let uid = match require_session_user_id(&headers, principal.as_ref()) {
        Ok(uid) => uid,
        Err(resp) => return resp,
    };
    match st.control.requester_suggestions(&uid, None).await {
        Ok(v) => with_no_store_private(Json(sanitize_suggestions_response(v)).into_response()),
        Err(e) => with_no_store_private(monarr_err_response(&e)),
    }
}

pub(crate) async fn api_requests_suggestions_put(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    if let Err(resp) = reject_query(&uri) {
        return resp;
    }
    let uid = match require_session_user_id(&headers, principal.as_ref()) {
        Ok(uid) => uid,
        Err(resp) => return resp,
    };
    let action = match parse_strict_suggestion_action(&body) {
        Ok(action) => action,
        Err(resp) => return resp,
    };
    // Only consent actions carry an enabled flag. Check the original reply
    // before sanitization can turn a missing or invalid flag into false.
    let consent = action.get("enabled").and_then(Value::as_bool);
    match st.control.requester_suggestions(&uid, Some(action)).await {
        Ok(v)
            if consent.is_some_and(|requested| {
                v["enabled"].as_bool() != Some(requested)
                    || !v["results"]
                        .as_array()
                        .is_some_and(|items| requested || items.is_empty())
            }) =>
        {
            with_no_store_private(json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not confirm the change to personal suggestions.",
            ))
        }
        Ok(v) => with_no_store_private(Json(sanitize_suggestions_response(v)).into_response()),
        Err(e) => with_no_store_private(monarr_err_response(&e)),
    }
}

#[cfg(test)]
mod p16_suggestions_router_tests {
    use super::*;
    use crate::auth::{is_portal_allowed_route, router, session_rbac_middleware};
    use crate::middleware::local_lan_auth_middleware;
    use crate::{WebAppState, WebConfig};
    use async_trait::async_trait;
    use axum::body::{to_bytes, Body};
    use axum::http::{header, Method, Request, StatusCode};
    use axum::routing::delete;
    use axum::Router;
    use monarr_core::{EventBus, ModuleDescriptor, ModuleId, ModuleState, Result, SecretString};
    use monarr_kernel::ControlPlane;
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    #[derive(Default)]
    struct MockSuggestionsControl {
        calls: Mutex<Vec<(String, Option<Value>)>>,
        response_override: Mutex<Option<Value>>,
    }

    impl MockSuggestionsControl {
        fn take_calls(&self) -> Vec<(String, Option<Value>)> {
            std::mem::take(&mut *self.calls.lock().unwrap())
        }
    }

    #[async_trait]
    impl ControlPlane for MockSuggestionsControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: id.as_str().into(),
                description: String::new(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn seerr_auth_check(&self) -> Result<Value> {
            Ok(json!({ "users_total": 1, "setup_required": false }))
        }
        async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
            match token {
                "valid-requester" => Ok(json!({
                    "valid": true,
                    "user": { "id": "u-alice", "username": "alice", "role": "requester" }
                })),
                "valid-admin" => Ok(json!({
                    "valid": true,
                    "user": { "id": "u-admin", "username": "root", "role": "admin" }
                })),
                _ => Ok(json!({ "valid": false })),
            }
        }
        async fn requester_suggestions(
            &self,
            user_id: &str,
            action: Option<Value>,
        ) -> Result<Value> {
            self.calls
                .lock()
                .unwrap()
                .push((user_id.to_string(), action));
            if let Some(v) = self.response_override.lock().unwrap().clone() {
                return Ok(v);
            }
            Ok(json!({
                "enabled": true,
                "results": [{
                    "kind": "movie",
                    "provider_id": 438631,
                    "title": "Dune",
                    "year": 2021,
                    "reason": "Matches your watched genres"
                }]
            }))
        }
    }

    fn suggestions_test_app(ctrl: Arc<MockSuggestionsControl>, auth_token: Option<&str>) -> Router {
        let cfg = WebConfig {
            auth_token: auth_token.map(|t| SecretString::new(t.to_string())),
            ..Default::default()
        };
        let st = WebAppState {
            cfg,
            control: ctrl,
            mcp: None,
            events: EventBus::default(),
        };
        router()
            .route(
                "/api/v1/requests/{id}",
                delete(|| async { StatusCode::IM_A_TEAPOT }),
            )
            .with_state(st.clone())
            .layer(axum::middleware::from_fn_with_state(
                st.clone(),
                session_rbac_middleware,
            ))
            .layer(axum::middleware::from_fn_with_state(
                (st, None),
                local_lan_auth_middleware,
            ))
    }

    #[test]
    fn portal_allowlist_permits_only_get_put_suggestions_and_blocks_catch_all_delete() {
        assert!(is_portal_allowed_route(
            &Method::GET,
            "/api/v1/requests/suggestions"
        ));
        assert!(is_portal_allowed_route(
            &Method::PUT,
            "/api/v1/requests/suggestions"
        ));
        for method in [
            Method::DELETE,
            Method::POST,
            Method::PATCH,
            Method::HEAD,
            Method::OPTIONS,
        ] {
            assert!(
                !is_portal_allowed_route(&method, "/api/v1/requests/suggestions"),
                "{method} must not be allowed on suggestions"
            );
        }
        assert!(is_portal_allowed_route(
            &Method::DELETE,
            "/api/v1/requests/req-123"
        ));
    }

    #[tokio::test]
    async fn suggestions_router_enforces_session_only_auth_and_blocks_delete_catch_all() {
        let ctrl = Arc::new(MockSuggestionsControl::default());
        let app = suggestions_test_app(Arc::clone(&ctrl), Some("admin-secret"));

        // Unauthenticated request is rejected.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/requests/suggestions")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert!(ctrl.take_calls().is_empty());

        // Admin API token is rejected (session-only).
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/requests/suggestions")
                    .header(header::AUTHORIZATION, "Bearer admin-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert!(ctrl.take_calls().is_empty());

        // Non-admin requester session can GET and PUT, with private no-store cache headers.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/requests/suggestions")
                    .header(header::COOKIE, "monarr_session=valid-requester")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
        let calls = ctrl.take_calls();
        assert_eq!(calls, vec![("u-alice".to_string(), None)]);

        // Catch-all DELETE /api/v1/requests/{id} must never handle /api/v1/requests/suggestions.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/v1/requests/suggestions")
                    .header(header::COOKIE, "monarr_session=valid-requester")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert!(ctrl.take_calls().is_empty());

        let resp = app
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/v1/requests/suggestions")
                    .header(header::COOKIE, "monarr_session=valid-admin")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_ne!(resp.status(), StatusCode::IM_A_TEAPOT);
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert!(ctrl.take_calls().is_empty());
    }

    #[tokio::test]
    async fn suggestions_router_denies_queries_forged_keys_invalid_actions_and_csrf() {
        let ctrl = Arc::new(MockSuggestionsControl::default());
        let app = suggestions_test_app(Arc::clone(&ctrl), Some("admin-secret"));

        // Query parameters denied on both GET and PUT.
        for (method, uri) in [
            (Method::GET, "/api/v1/requests/suggestions?user_id=u-victim"),
            (Method::GET, "/api/v1/requests/suggestions?"),
            (Method::PUT, "/api/v1/requests/suggestions?x=1"),
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header(header::COOKIE, "monarr_session=valid-requester")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{uri}");
            assert!(ctrl.take_calls().is_empty());
        }

        // Cross-origin PUT is blocked by CSRF Origin guard.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/api/v1/requests/suggestions")
                    .header(header::HOST, "localhost:8989")
                    .header(header::ORIGIN, "https://evil.example")
                    .header(header::COOKIE, "monarr_session=valid-requester")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"op":"consent","enabled":true}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert!(ctrl.take_calls().is_empty());

        // Forged identity keys and malformed/unknown actions are rejected.
        for bad_body in [
            r#"{"op":"consent","enabled":true,"user_id":"u-victim"}"#,
            r#"{"op":"watched","request_id":"req-1","requested_by":"victim"}"#,
            r#"{"op":"dismiss","kind":"movie","provider_id":123,"role":"admin"}"#,
            r#"{"op":"dismiss","kind":"movie","provider_id":0}"#,
            r#"{"op":"dismiss","kind":"movie","provider_id":-5}"#,
            r#"{"op":"dismiss","kind":"anime","provider_id":123}"#,
            r#"{"op":"watched","request_id":"   "}"#,
            r#"{"op":"consent","enabled":"true"}"#,
            r#"{"op":"export_history"}"#,
            r#"{"__action":"delete_as"}"#,
            r#"[]"#,
            r#""#,
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::PUT)
                        .uri("/api/v1/requests/suggestions")
                        .header(header::HOST, "localhost:8989")
                        .header(header::ORIGIN, "http://localhost:8989")
                        .header(header::COOKIE, "monarr_session=valid-requester")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(bad_body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "body={bad_body}");
            assert!(ctrl.take_calls().is_empty());
        }

        let put = |body: &'static str| {
            app.clone().oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/api/v1/requests/suggestions")
                    .header(header::HOST, "localhost:8989")
                    .header(header::ORIGIN, "http://localhost:8989")
                    .header(header::COOKIE, "monarr_session=valid-requester")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
        };
        // Valid strict PUT actions succeed and bind only to session user_id.
        for (body, expected) in [
            (
                r#"{"op":"consent","enabled":false}"#,
                json!({"op": "consent", "enabled": false}),
            ),
            (
                r#"{"op":"watched","request_id":"  req-42  "}"#,
                json!({"op": "watched", "request_id": "req-42"}),
            ),
            (
                r#"{"op":"dismiss","kind":"tv","provider_id":98765}"#,
                json!({"op": "dismiss", "kind": "tv", "provider_id": 98765}),
            ),
        ] {
            *ctrl.response_override.lock().unwrap() = expected
                .get("enabled")
                .map(|enabled| json!({"enabled":enabled,"results":[]}));
            let resp = put(body).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "body={body}");
            let calls = ctrl.take_calls();
            assert_eq!(calls, vec![("u-alice".to_string(), Some(expected))]);
        }

        let opt_out = r#"{"op":"consent","enabled":false}"#;
        let opt_in = r#"{"op":"consent","enabled":true}"#;
        for (body, reply) in [
            (opt_out, json!({"results":[]})),
            (opt_out, json!({"enabled":"false","results":[]})),
            (opt_out, json!({"enabled":true,"results":[]})),
            (opt_out, json!({"enabled":false,"results":[{}]})),
            (opt_in, json!({"enabled":true})),
            (opt_in, json!({"enabled":false,"results":[]})),
        ] {
            *ctrl.response_override.lock().unwrap() = Some(reply);
            let resp = put(body).await.unwrap();
            assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(resp.headers()[header::CACHE_CONTROL], "private, no-store");
        }
    }

    #[tokio::test]
    async fn suggestions_response_sanitizes_extra_fields_caps_12_and_clears_when_disabled() {
        let ctrl = Arc::new(MockSuggestionsControl::default());
        let mut many = Vec::new();
        for idx in 1..=15u64 {
            many.push(json!({
                "kind": if idx % 2 == 0 { "tv" } else { "movie" },
                "provider_id": idx,
                "title": format!("Title {idx}"),
                "year": 2020,
                "reason": "Watched Secret Movie",
                "user_id": "u-other",
                "file_path": "/secret/path",
                "request_id": "req-secret"
            }));
        }
        *ctrl.response_override.lock().unwrap() = Some(json!({
            "enabled": true,
            "user_id": "u-other",
            "history": ["secret"],
            "results": many
        }));
        let app = suggestions_test_app(Arc::clone(&ctrl), Some("admin-secret"));

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/requests/suggestions")
                    .header(header::COOKIE, "monarr_session=valid-requester")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let obj = body.as_object().unwrap();
        assert_eq!(obj.len(), 2);
        assert_eq!(obj["enabled"], json!(true));
        let results = obj["results"].as_array().unwrap();
        assert_eq!(results.len(), 12);
        for item in results {
            let item_obj = item.as_object().unwrap();
            assert_eq!(item_obj.len(), 5);
            assert_eq!(item_obj["reason"], json!("Matches your watched genres"));
            assert!(item_obj.get("user_id").is_none());
            assert!(item_obj.get("file_path").is_none());
            assert!(item_obj.get("request_id").is_none());
        }

        // When enabled=false, results are always cleared even if backend returned items.
        *ctrl.response_override.lock().unwrap() = Some(json!({
            "enabled": false,
            "results": [{
                "kind": "movie",
                "provider_id": 1,
                "title": "Leak",
                "year": 2021,
                "reason": "Matches your watched genres"
            }]
        }));
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/requests/suggestions")
                    .header(header::COOKIE, "monarr_session=valid-requester")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body, json!({ "enabled": false, "results": [] }));
    }
}
