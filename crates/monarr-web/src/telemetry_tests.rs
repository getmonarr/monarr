use crate::{build_router, build_router_with_live_config, WebAppState};
use async_trait::async_trait;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, Request, StatusCode};
use monarr_core::config::WebConfig;
use monarr_core::{EventBus, ModuleDescriptor, ModuleId, MonarrError, Result, SecretString};
use monarr_kernel::ControlPlane;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tokio::sync::RwLock;
use tower::ServiceExt;

const FOREIGN_USER_SENTINEL: &str = "foreign-user-alice";
const FOREIGN_TITLE_SENTINEL: &str = "Foreign Secret Movie";

struct MockTelemetryControl {
    users_total: u64,
    session_user: Option<(String, String, bool)>,
    summary_calls: Mutex<usize>,
    record_calls: Mutex<Vec<Value>>,
    summary_error: Mutex<Option<MonarrError>>,
}

impl MockTelemetryControl {
    fn new(users_total: u64, session_user: Option<(&str, &str, bool)>) -> Self {
        Self {
            users_total,
            session_user: session_user
                .map(|(id, role, is_admin)| (id.to_string(), role.to_string(), is_admin)),
            summary_calls: Mutex::new(0),
            record_calls: Mutex::new(Vec::new()),
            summary_error: Mutex::new(None),
        }
    }

    fn summary_call_count(&self) -> usize {
        *self.summary_calls.lock().unwrap()
    }

    fn record_call_count(&self) -> usize {
        self.record_calls.lock().unwrap().len()
    }

    fn set_summary_error(&self, err: Option<MonarrError>) {
        *self.summary_error.lock().unwrap() = err;
    }
}

#[async_trait]
impl ControlPlane for MockTelemetryControl {
    async fn status_json(&self) -> Result<Value> {
        Ok(json!({ "ok": true }))
    }

    async fn list_modules(&self) -> Vec<ModuleDescriptor> {
        Vec::new()
    }

    async fn toggle_module(&self, id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
        Err(MonarrError::ModuleNotCompiled(id))
    }

    async fn get_redacted_config(&self) -> Result<Value> {
        Ok(json!({}))
    }

    async fn patch_config(&self, _patch: Value) -> Result<Value> {
        Ok(json!({}))
    }

    async fn seerr_auth_check(&self) -> Result<Value> {
        Ok(json!({
            "users_total": self.users_total,
            "setup_required": self.users_total == 0,
        }))
    }

    async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
        if token == "valid-session-token" {
            if let Some((ref id, ref role, is_admin)) = self.session_user {
                return Ok(json!({
                    "valid": true,
                    "user": {
                        "id": id,
                        "username": "tester",
                        "role": role,
                        "is_admin": is_admin,
                    }
                }));
            }
        }
        Ok(json!({ "valid": false }))
    }

    async fn telemetry_summary(&self) -> Result<Value> {
        *self.summary_calls.lock().unwrap() += 1;
        if let Some(err) = self.summary_error.lock().unwrap().take() {
            return Err(err);
        }
        Ok(json!({
            "total_plays": 42,
            "users": [
                {
                    "username": FOREIGN_USER_SENTINEL,
                    "recent_title": FOREIGN_TITLE_SENTINEL,
                }
            ]
        }))
    }

    async fn record_watch_event(&self, event: Value) -> Result<Value> {
        self.record_calls.lock().unwrap().push(event);
        Ok(json!({ "recorded": true }))
    }
}

fn test_state(auth_token: Option<&str>, control: Arc<MockTelemetryControl>) -> WebAppState {
    let cfg = WebConfig {
        auth_token: auth_token.map(|t| SecretString::new(t.to_string())),
        auth_bypass_local_lan: false,
        ..Default::default()
    };
    WebAppState {
        cfg,
        control,
        mcp: None,
        events: EventBus::new(16),
    }
}

async fn read_body_string(resp: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn assert_no_foreign_activity(body: &str) {
    assert!(!body.contains(FOREIGN_USER_SENTINEL));
    assert!(!body.contains(FOREIGN_TITLE_SENTINEL));
}

#[tokio::test]
async fn telemetry_summary_denies_missing_and_unconfigured_admin() {
    let ctrl = Arc::new(MockTelemetryControl::new(1, None));
    let app = build_router(test_state(Some("secret-token"), ctrl.clone()), None);
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/telemetry")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        resp.headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let body = read_body_string(resp).await;
    assert_no_foreign_activity(&body);
    assert_eq!(ctrl.summary_call_count(), 0);

    // No auth_token and no users configured: must still deny (no unsafe bypass).
    let unconfigured_ctrl = Arc::new(MockTelemetryControl::new(0, None));
    let unconfigured_app = build_router(test_state(None, unconfigured_ctrl.clone()), None);
    let resp = unconfigured_app
        .oneshot(
            Request::builder()
                .uri("/api/v1/telemetry")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        resp.headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let body = read_body_string(resp).await;
    assert_no_foreign_activity(&body);
    assert_eq!(unconfigured_ctrl.summary_call_count(), 0);
}

#[tokio::test]
async fn telemetry_summary_denies_viewer_and_stale_sessions() {
    let viewer_ctrl = Arc::new(MockTelemetryControl::new(
        1,
        Some(("user-42", "requester", false)),
    ));
    let viewer_app = build_router(test_state(Some("secret-token"), viewer_ctrl.clone()), None);

    // Viewer session cookie
    let resp = viewer_app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/telemetry")
                .header(header::COOKIE, "monarr_session=valid-session-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_no_foreign_activity(&read_body_string(resp).await);

    // Viewer session bearer token
    let resp = viewer_app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/telemetry")
                .header(header::AUTHORIZATION, "Bearer valid-session-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_no_foreign_activity(&read_body_string(resp).await);

    // Stale/invalid session cookie
    let resp = viewer_app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/telemetry")
                .header(header::COOKIE, "monarr_session=stale-session-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_no_foreign_activity(&read_body_string(resp).await);

    // Stale/invalid session bearer token
    let resp = viewer_app
        .oneshot(
            Request::builder()
                .uri("/api/v1/telemetry")
                .header(header::AUTHORIZATION, "Bearer stale-session-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_no_foreign_activity(&read_body_string(resp).await);

    assert_eq!(viewer_ctrl.summary_call_count(), 0);
}

#[tokio::test]
async fn telemetry_summary_denies_forged_headers_and_local_lan_bypass() {
    let ctrl = Arc::new(MockTelemetryControl::new(1, None));
    let app = build_router(test_state(Some("secret-token"), ctrl.clone()), None);

    let forged_resp = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/telemetry")
                .header("x-monarr-internal-session-ok", "spoofed")
                .header("x-monarr-internal-lan-bypass", "spoofed")
                .header("x-principal-id", "admin-1")
                .header("x-admin", "true")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(forged_resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        forged_resp
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert_no_foreign_activity(&read_body_string(forged_resp).await);

    let mut lan_st = test_state(Some("secret-token"), ctrl.clone());
    lan_st.cfg.auth_bypass_local_lan = true;
    let lan_app = build_router(lan_st, None);
    let mut lan_req = Request::builder()
        .uri("/api/v1/telemetry")
        .body(Body::empty())
        .unwrap();
    lan_req
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))));
    let lan_resp = lan_app.oneshot(lan_req).await.unwrap();
    assert_eq!(lan_resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        lan_resp
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert_no_foreign_activity(&read_body_string(lan_resp).await);

    assert_eq!(ctrl.summary_call_count(), 0);
}

#[tokio::test]
async fn telemetry_summary_permits_valid_admin_token_and_session_with_no_store() {
    let ctrl = Arc::new(MockTelemetryControl::new(
        1,
        Some(("admin-77", "admin", true)),
    ));
    let app = build_router(test_state(Some("secret-token"), ctrl.clone()), None);

    let sess_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/telemetry")
                .header(header::COOKIE, "monarr_session=valid-session-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sess_resp.status(), StatusCode::OK);
    assert_eq!(
        sess_resp
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let sess_body: Value = serde_json::from_str(&read_body_string(sess_resp).await).unwrap();
    assert_eq!(sess_body["total_plays"], 42);

    let token_resp = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/telemetry")
                .header(header::AUTHORIZATION, "Bearer secret-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(token_resp.status(), StatusCode::OK);
    assert_eq!(
        token_resp
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let token_body: Value = serde_json::from_str(&read_body_string(token_resp).await).unwrap();
    assert_eq!(token_body["total_plays"], 42);

    assert_eq!(ctrl.summary_call_count(), 2);
}

#[tokio::test]
async fn telemetry_summary_uses_effective_live_config() {
    let ctrl = Arc::new(MockTelemetryControl::new(1, None));
    let boot_state = test_state(Some("old-token"), ctrl.clone());
    let mut live_cfg = boot_state.cfg.clone();
    live_cfg.auth_token = Some(SecretString::new("rotated-token".to_string()));
    let app = build_router_with_live_config(boot_state, None, Arc::new(RwLock::new(live_cfg)));

    let stale_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/telemetry")
                .header(header::AUTHORIZATION, "Bearer old-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stale_resp.status(), StatusCode::UNAUTHORIZED);
    assert_no_foreign_activity(&read_body_string(stale_resp).await);
    assert_eq!(ctrl.summary_call_count(), 0);

    let rotated_resp = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/telemetry")
                .header(header::AUTHORIZATION, "Bearer rotated-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rotated_resp.status(), StatusCode::OK);
    assert_eq!(
        rotated_resp
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert_eq!(ctrl.summary_call_count(), 1);
}

#[tokio::test]
async fn telemetry_record_requires_verified_admin_principal_and_no_store() {
    let viewer_ctrl = Arc::new(MockTelemetryControl::new(
        1,
        Some(("user-42", "requester", false)),
    ));
    let viewer_app = build_router(test_state(Some("secret-token"), viewer_ctrl.clone()), None);

    let payload = json!({ "rating_key": "101", "state": "stopped" }).to_string();

    // Missing credentials
    let missing_resp = viewer_app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/telemetry/events")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_resp.status(), StatusCode::UNAUTHORIZED);

    // Viewer session
    let viewer_resp = viewer_app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/telemetry/events")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::COOKIE, "monarr_session=valid-session-token")
                .body(Body::from(payload.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(viewer_resp.status(), StatusCode::FORBIDDEN);

    // Stale session
    let stale_resp = viewer_app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/telemetry/events")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::COOKIE, "monarr_session=stale-session-token")
                .body(Body::from(payload.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stale_resp.status(), StatusCode::UNAUTHORIZED);

    // Forged headers
    let forged_resp = viewer_app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/telemetry/events")
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-monarr-internal-session-ok", "spoofed")
                .header("x-monarr-internal-lan-bypass", "spoofed")
                .body(Body::from(payload.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(forged_resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        forged_resp
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert_eq!(viewer_ctrl.record_call_count(), 0);

    // Local LAN bypass must also be denied
    let mut lan_st = test_state(Some("secret-token"), viewer_ctrl.clone());
    lan_st.cfg.auth_bypass_local_lan = true;
    let lan_app = build_router(lan_st, None);
    let mut lan_req = Request::builder()
        .method("POST")
        .uri("/api/v1/telemetry/events")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(payload.clone()))
        .unwrap();
    lan_req
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))));
    let lan_resp = lan_app.oneshot(lan_req).await.unwrap();
    assert_eq!(lan_resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        lan_resp
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert_eq!(viewer_ctrl.record_call_count(), 0);

    // Valid admin token and admin session are permitted
    let admin_ctrl = Arc::new(MockTelemetryControl::new(
        1,
        Some(("admin-77", "admin", true)),
    ));
    let admin_app = build_router(test_state(Some("secret-token"), admin_ctrl.clone()), None);

    let token_ok = admin_app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/telemetry/events")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, "Bearer secret-token")
                .body(Body::from(payload.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(token_ok.status(), StatusCode::CREATED);
    assert_eq!(
        token_ok
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );

    let sess_ok = admin_app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/telemetry/events")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::COOKIE, "monarr_session=valid-session-token")
                .body(Body::from(payload))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sess_ok.status(), StatusCode::CREATED);
    assert_eq!(
        sess_ok
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert_eq!(admin_ctrl.record_call_count(), 2);
}

#[tokio::test]
async fn telemetry_summary_preserves_meaningful_errors_with_no_store() {
    let ctrl = Arc::new(MockTelemetryControl::new(1, None));
    ctrl.set_summary_error(Some(MonarrError::ModuleDisabled(ModuleId::MediaServer)));
    let app = build_router(test_state(Some("secret-token"), ctrl.clone()), None);

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/telemetry")
                .header(header::AUTHORIZATION, "Bearer secret-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        resp.headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert_eq!(ctrl.summary_call_count(), 1);
}
