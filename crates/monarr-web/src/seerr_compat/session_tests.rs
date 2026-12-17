use crate::{build_router, WebAppState};
use async_trait::async_trait;
use axum::body::{to_bytes, Body};
use axum::http::{header, Request, StatusCode};
use monarr_core::config::WebConfig;
use monarr_core::{
    EventBus, MediaRequestRecord, ModuleDescriptor, ModuleId, ModuleState, MonarrError, Result,
    SecretString,
};
use monarr_kernel::ControlPlane;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

struct SessionCompatTestControl {
    global_rows: Mutex<Vec<Value>>,
    user_rows_override: Mutex<Option<Vec<Value>>>,
    global_calls: AtomicUsize,
    user_calls: AtomicUsize,
    submitted: Mutex<Vec<Value>>,
    requests_enabled: Mutex<bool>,
}

impl SessionCompatTestControl {
    fn new(rows: Vec<Value>) -> Self {
        Self {
            global_rows: Mutex::new(rows),
            user_rows_override: Mutex::new(None),
            global_calls: AtomicUsize::new(0),
            user_calls: AtomicUsize::new(0),
            submitted: Mutex::new(Vec::new()),
            requests_enabled: Mutex::new(true),
        }
    }
}

#[async_trait]
impl ControlPlane for SessionCompatTestControl {
    async fn status_json(&self) -> Result<Value> {
        Ok(json!({ "ok": true }))
    }

    async fn list_modules(&self) -> Vec<ModuleDescriptor> {
        vec![ModuleDescriptor {
            id: ModuleId::Requests,
            display_name: "Requests".to_string(),
            description: "Requests".to_string(),
            compiled: true,
            enabled: true,
            state: ModuleState::Running,
            last_error: None,
        }]
    }

    async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
        Ok(ModuleDescriptor {
            id,
            display_name: "Requests".to_string(),
            description: "Requests".to_string(),
            compiled: true,
            enabled,
            state: ModuleState::Running,
            last_error: None,
        })
    }

    async fn get_redacted_config(&self) -> Result<Value> {
        Ok(json!({}))
    }

    async fn patch_config(&self, patch: Value) -> Result<Value> {
        Ok(patch)
    }

    async fn require_module_enabled(&self, id: ModuleId) -> Result<()> {
        if id == ModuleId::Requests && !*self.requests_enabled.lock().unwrap() {
            return Err(MonarrError::ModuleDisabled(id));
        }
        Ok(())
    }

    async fn seerr_auth_check(&self) -> Result<Value> {
        Ok(json!({ "users_total": 2, "setup_required": false }))
    }

    async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
        match token {
            "sess-alice" => Ok(json!({
                "valid": true,
                "user": {
                    "id": "uid-alice-1",
                    "username": "SharedName",
                    "role": "requester"
                }
            })),
            "sess-bob" => Ok(json!({
                "valid": true,
                "user": {
                    "id": "uid-bob-2",
                    "username": "SharedName",
                    "role": "requester"
                }
            })),
            "sess-empty-uid" => Ok(json!({
                "valid": true,
                "user": {
                    "id": "",
                    "username": "SharedName",
                    "role": "requester"
                }
            })),
            _ => Ok(json!({ "valid": false })),
        }
    }

    async fn list_requests(&self) -> Result<Value> {
        self.global_calls.fetch_add(1, Ordering::SeqCst);
        Ok(Value::Array(self.global_rows.lock().unwrap().clone()))
    }

    async fn seerr_compat_user_request_snapshot(&self, user_id: &str) -> Result<Value> {
        self.user_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(overridden) = self.user_rows_override.lock().unwrap().clone() {
            return Ok(Value::Array(overridden));
        }
        let rows = self
            .global_rows
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.get("user_id").and_then(Value::as_str) == Some(user_id))
            .cloned()
            .collect();
        Ok(Value::Array(rows))
    }

    async fn submit_request(&self, req: Value) -> Result<Value> {
        self.submitted.lock().unwrap().push(req);
        Ok(json!({
            "id": "req-created-1",
            "kind": "movie",
            "tmdb_id": 550,
            "status": "approved",
            "media_status": "processing",
            "created_at": "2026-12-10T00:00:00Z"
        }))
    }
}

fn persisted_row(fields: Value) -> Value {
    let rec: MediaRequestRecord =
        serde_json::from_value(fields).expect("fixture matches MediaRequestRecord");
    serde_json::to_value(rec).unwrap()
}

fn fixture_rows() -> Vec<Value> {
    vec![
        persisted_row(json!({
            "id": "req-alice-1",
            "kind": "movie",
            "title": "Alice Film",
            "tmdb_id": 550,
            "user_id": "uid-alice-1",
            "requested_by": "SharedName",
            "status": "approved",
            "media_status": "available",
            "created_at": "2026-12-10T01:00:00Z",
            "updated_at": "2026-12-10T01:00:00Z"
        })),
        persisted_row(json!({
            "id": "req-bob-2",
            "kind": "tv",
            "title": "Bob Show",
            "tmdb_id": 95396,
            "user_id": "uid-bob-2",
            "requested_by": "SharedName",
            "status": "pending",
            "media_status": "pending",
            "season_numbers": [1],
            "created_at": "2026-12-10T02:00:00Z",
            "updated_at": "2026-12-10T02:00:00Z"
        })),
        persisted_row(json!({
            "id": "req-legacy-3",
            "kind": "movie",
            "title": "Legacy Film",
            "tmdb_id": 603,
            "requested_by": "SharedName",
            "status": "approved",
            "media_status": "processing",
            "created_at": "2026-12-10T03:00:00Z",
            "updated_at": "2026-12-10T03:00:00Z"
        })),
    ]
}

fn full_app(
    ctrl: Arc<SessionCompatTestControl>,
    enable_requests_portal: bool,
    enable_seerr_compat: bool,
) -> axum::Router {
    build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("admin-tok")),
                seerr_compat_api_key: Some(SecretString::new("seerr-key-123")),
                enable_requests_portal,
                enable_seerr_compat,
                ..Default::default()
            },
            control: ctrl,
            mcp: None,
            events: EventBus::new(8),
        },
        None,
    )
}

async fn send(
    app: &axum::Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    let req = if let Some(b) = body {
        builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(b.to_string()))
            .unwrap()
    } else {
        builder.body(Body::empty()).unwrap()
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let json_val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json_val)
}

#[tokio::test]
async fn p08e_session_readback_is_user_scoped_and_ignores_same_display_name() {
    let ctrl = Arc::new(SessionCompatTestControl::new(fixture_rows()));
    let app = full_app(ctrl.clone(), true, true);

    let (s, list) = send(
        &app,
        "GET",
        "/seerr/api/v1/request?take=20&skip=0&filter=all",
        &[("Cookie", "monarr_session=sess-alice")],
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{list}");
    assert_eq!(list["pageInfo"]["results"], 1);
    assert_eq!(list["results"].as_array().unwrap().len(), 1);
    assert_eq!(list["results"][0]["id"], "req-alice-1");

    let (s, count) = send(
        &app,
        "GET",
        "/seerr/api/v1/request/count",
        &[("Cookie", "monarr_session=sess-alice")],
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{count}");
    assert_eq!(count["total"], 1);
    assert_eq!(count["movie"], 1);
    assert_eq!(count["tv"], 0);
    assert_eq!(count["available"], 1);

    let (s, own_detail) = send(
        &app,
        "GET",
        "/seerr/api/v1/request/req-alice-1",
        &[("Cookie", "monarr_session=sess-alice")],
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{own_detail}");
    assert_eq!(own_detail["id"], "req-alice-1");

    let (s_foreign, foreign_body) = send(
        &app,
        "GET",
        "/seerr/api/v1/request/req-bob-2",
        &[("Cookie", "monarr_session=sess-alice")],
        None,
    )
    .await;
    let (s_legacy, legacy_body) = send(
        &app,
        "GET",
        "/seerr/api/v1/request/req-legacy-3",
        &[("Cookie", "monarr_session=sess-alice")],
        None,
    )
    .await;
    let (s_missing, missing_body) = send(
        &app,
        "GET",
        "/seerr/api/v1/request/req-does-not-exist",
        &[("Cookie", "monarr_session=sess-alice")],
        None,
    )
    .await;
    assert_eq!(s_foreign, StatusCode::NOT_FOUND);
    assert_eq!(s_legacy, StatusCode::NOT_FOUND);
    assert_eq!(s_missing, StatusCode::NOT_FOUND);
    assert_eq!(foreign_body, missing_body);
    assert_eq!(legacy_body, missing_body);

    assert_eq!(ctrl.user_calls.load(Ordering::SeqCst), 6);
    assert_eq!(ctrl.global_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn p08e_session_rejects_unknown_expired_mixed_and_mismatched_owner_without_global_fallback() {
    let ctrl = Arc::new(SessionCompatTestControl::new(fixture_rows()));

    for tok in ["unknown-tok", "expired-tok", "sess-empty-uid", ""] {
        // Fresh app per credential so auth rate limiting does not mask 401 checks.
        let app = full_app(ctrl.clone(), true, true);
        let cookie = format!("monarr_session={tok}");
        for uri in [
            "/seerr/api/v1/request",
            "/seerr/api/v1/request/count",
            "/seerr/api/v1/request/req-alice-1",
        ] {
            let (s, _) = send(&app, "GET", uri, &[("Cookie", &cookie)], None).await;
            assert_eq!(s, StatusCode::UNAUTHORIZED, "{tok} {uri}");
        }
    }

    // Expired/invalid session (cookie or bearer) + static API key must fail 401 without falling through.
    for headers in [
        [
            ("Cookie", "monarr_session=expired-tok"),
            ("X-Api-Key", "seerr-key-123"),
        ],
        [
            ("Authorization", "Bearer expired-tok"),
            ("X-Api-Key", "seerr-key-123"),
        ],
    ] {
        let app = full_app(ctrl.clone(), true, true);
        let (s, _) = send(&app, "GET", "/seerr/api/v1/request", &headers, None).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "invalid session + key");
    }

    let app = full_app(ctrl.clone(), true, true);

    // Mixed credential (valid session cookie/bearer + static API key) must be denied 403 and never fall through to global snapshot.
    for uri in [
        "/seerr/api/v1/request",
        "/seerr/api/v1/request/count",
        "/seerr/api/v1/request/req-bob-2",
    ] {
        let (s, _) = send(
            &app,
            "GET",
            uri,
            &[
                ("Cookie", "monarr_session=sess-alice"),
                ("X-Api-Key", "seerr-key-123"),
            ],
            None,
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN, "mixed cred {uri}");
    }
    let (s, _) = send(
        &app,
        "GET",
        "/seerr/api/v1/request",
        &[
            ("Authorization", "Bearer sess-alice"),
            ("X-Api-Key", "seerr-key-123"),
        ],
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "mixed bearer session + key");
    assert_eq!(ctrl.global_calls.load(Ordering::SeqCst), 0);

    // If backend returns a foreign or unmapped row for a session, reject before mapping without leaking IDs.
    *ctrl.user_rows_override.lock().unwrap() = Some(vec![persisted_row(json!({
        "id": "req-bob-leaked",
        "kind": "movie",
        "title": "Leaked",
        "tmdb_id": 550,
        "user_id": "uid-bob-2",
        "requested_by": "SharedName",
        "status": "approved",
        "media_status": "available",
        "created_at": "2026-12-10T01:00:00Z",
        "updated_at": "2026-12-10T01:00:00Z"
    }))]);
    for uri in [
        "/seerr/api/v1/request",
        "/seerr/api/v1/request/count",
        "/seerr/api/v1/request/req-bob-leaked",
    ] {
        let (s, body) = send(
            &app,
            "GET",
            uri,
            &[("Cookie", "monarr_session=sess-alice")],
            None,
        )
        .await;
        assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR, "{uri}: {body}");
        assert!(!body.to_string().contains("uid-bob-2"), "{body}");
        assert!(!body.to_string().contains("uid-alice-1"), "{body}");
        assert!(body.get("results").is_none(), "{body}");
    }
    assert_eq!(ctrl.global_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn p08e_feature_gates_admin_static_key_and_post_denial() {
    let ctrl = Arc::new(SessionCompatTestControl::new(fixture_rows()));

    // Disabled portal denies session readback without falling through to global.
    let portal_off = full_app(ctrl.clone(), false, true);
    for uri in [
        "/seerr/api/v1/request",
        "/seerr/api/v1/request/count",
        "/seerr/api/v1/request/req-alice-1",
    ] {
        let (s, _) = send(
            &portal_off,
            "GET",
            uri,
            &[("Cookie", "monarr_session=sess-alice")],
            None,
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN, "portal disabled {uri}");
    }
    assert_eq!(ctrl.global_calls.load(Ordering::SeqCst), 0);

    // Disabled service returns 404 for both session and static key.
    let service_off = full_app(ctrl.clone(), true, false);
    let (s, _) = send(
        &service_off,
        "GET",
        "/seerr/api/v1/request",
        &[("Cookie", "monarr_session=sess-alice")],
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = send(
        &service_off,
        "GET",
        "/seerr/api/v1/request",
        &[("X-Api-Key", "seerr-key-123")],
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // Enabled service + portal: unsafe POST denied for session, admin static key still works globally.
    let app = full_app(ctrl.clone(), true, true);
    let (s, _) = send(
        &app,
        "POST",
        "/seerr/api/v1/request",
        &[("Cookie", "monarr_session=sess-alice")],
        Some(json!({ "mediaType": "movie", "mediaId": 550 })),
    )
    .await;
    assert!(
        matches!(s, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
        "session POST must be denied, got {s}"
    );
    assert!(ctrl.submitted.lock().unwrap().is_empty());

    let (s, admin_list) = send(
        &app,
        "GET",
        "/seerr/api/v1/request?take=20&skip=0&filter=all",
        &[("X-Api-Key", "seerr-key-123")],
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{admin_list}");
    assert_eq!(admin_list["pageInfo"]["results"], 3);

    let (s, admin_count) = send(
        &app,
        "GET",
        "/seerr/api/v1/request/count",
        &[("X-Api-Key", "seerr-key-123")],
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{admin_count}");
    assert_eq!(admin_count["total"], 3);
    assert_eq!(ctrl.global_calls.load(Ordering::SeqCst), 2);
}
