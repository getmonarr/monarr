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
    user_submissions: Mutex<Vec<(String, Value)>>,
    user_submit_reply: Mutex<Option<Result<Value>>>,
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
            user_submissions: Mutex::new(Vec::new()),
            user_submit_reply: Mutex::new(None),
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
            "sess-manager" => Ok(json!({
                "valid": true,
                "user": {
                    "id": "uid-manager",
                    "username": "manager",
                    "role": "manager",
                    "permissions": super::v1_extended::PERM_MANAGE_REQUESTS_BIT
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

    async fn seerr_submit_compat_user_request(&self, user_id: &str, req: Value) -> Result<Value> {
        self.user_submissions
            .lock()
            .unwrap()
            .push((user_id.to_string(), req));
        self.user_submit_reply
            .lock()
            .unwrap()
            .take()
            .expect("unexpected account-scoped submission")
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

const ALICE_WRITE_HEADERS: [(&str, &str); 3] = [
    ("Host", "localhost:8989"),
    ("Origin", "http://localhost:8989"),
    ("Cookie", "monarr_session=sess-alice"),
];

#[tokio::test]
async fn p08e_session_create_uses_verified_user_and_separates_service_key() {
    let ctrl = Arc::new(SessionCompatTestControl::new(fixture_rows()));
    let app = full_app(ctrl.clone(), true, true);
    let uri = "/seerr/api/v1/request";
    let mut headers = ALICE_WRITE_HEADERS.to_vec();
    headers.push(("Idempotency-Key", "alice-movie-550"));
    // Both accounts have the same display name. Only Alice's session can select the owner.
    *ctrl.user_submit_reply.lock().unwrap() = Some(Ok(fixture_rows().remove(0)));
    let (status, created) = send(
        &app,
        "POST",
        uri,
        &headers,
        Some(json!({
            "mediaType": "movie", "mediaId": 550,
            "userId": "uid-bob-2", "user_id": "uid-bob-2",
            "requested_by_user_id": "uid-bob-2", "requested_by": "other-user"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["id"], "req-alice-1");
    assert_eq!(created["media"]["tmdbId"], 550);
    assert!(ctrl.submitted.lock().unwrap().is_empty());
    {
        let calls = ctrl.user_submissions.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let (owner, payload) = &calls[0];
        assert_eq!(owner, "uid-alice-1");
        assert_eq!(payload["idempotency_key"], "alice-movie-550");
        assert!(!payload.to_string().contains("uid-bob-2"));
        assert!(!payload.to_string().contains("other-user"));
    }

    let key = ("X-Api-Key", "seerr-key-123");
    let movie = json!({"mediaType": "movie", "mediaId": 550});
    let mut mixed = ALICE_WRITE_HEADERS.to_vec();
    mixed.push(key);
    let (status, _) = send(&app, "POST", uri, &mixed, Some(movie.clone())).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(ctrl.submitted.lock().unwrap().is_empty());

    let (status, service) = send(&app, "POST", uri, &[key], Some(movie)).await;
    assert_eq!(status, StatusCode::CREATED, "{service}");
    assert_eq!(service["id"], "req-created-1");
    assert_eq!(ctrl.submitted.lock().unwrap().len(), 1);
    assert_eq!(ctrl.user_submissions.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn p08e_session_create_accepts_default_server_and_empty_tags() {
    let ctrl = Arc::new(SessionCompatTestControl::new(fixture_rows()));
    let app = full_app(ctrl.clone(), true, true);
    let uri = "/seerr/api/v1/request";
    let mut defaults = json!({
        "mediaType": "movie", "mediaId": 550,
        "serverId": 0, "tags": [], "profileId": null, "rootFolder": null
    });
    let mut expected = json!({
        "mediaType": "movie", "mediaId": 550, "is4k": false, "seasons": null
    });
    *ctrl.user_submit_reply.lock().unwrap() = Some(Ok(fixture_rows().remove(0)));
    let (status, created) = send(
        &app,
        "POST",
        uri,
        &ALICE_WRITE_HEADERS,
        Some(defaults.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(ctrl.user_submissions.lock().unwrap()[0].1, expected);

    defaults["serverId"] = Value::Null;
    defaults["server_id"] = json!(0);
    defaults["tags"] = Value::Null;
    let (status, created) = send(
        &app,
        "POST",
        uri,
        &[("X-Api-Key", "seerr-key-123")],
        Some(defaults),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    expected["__action"] = json!("seerr_compat_request");
    assert_eq!(ctrl.submitted.lock().unwrap()[0], expected);
}

#[tokio::test]
async fn p08e_session_create_rejects_unsupported_overrides_before_submission() {
    let ctrl = Arc::new(SessionCompatTestControl::new(fixture_rows()));
    let app = full_app(ctrl.clone(), true, true);
    let uri = "/seerr/api/v1/request";
    let manager = [
        ("Host", "localhost:8989"),
        ("Origin", "http://localhost:8989"),
        ("Cookie", "monarr_session=sess-manager"),
    ];
    for mut body in [
        json!({"rootFolder": "/media/custom"}),
        json!({"profileId": 4}),
        json!({"serverId": 2}),
        json!({"tags": [11]}),
        json!({"rootFolder": null, "root_path": "/media/custom"}),
        json!({"profileId": null, "profile_id": 4}),
        json!({"serverId": 0, "server_id": 2}),
    ] {
        body["mediaType"] = json!("movie");
        body["mediaId"] = json!(550);
        let (status, error) =
            send(&app, "POST", uri, &ALICE_WRITE_HEADERS, Some(body.clone())).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}: {error}");
        let (status, error) = send(&app, "POST", uri, &manager, Some(body.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {error}");
        assert_eq!(error["message"], error["error"]);
        assert!(error["message"].as_str().unwrap().contains("Remove custom"));
        assert!(!error.to_string().contains("/media/custom"));
    }
    let (status, error) = send(
        &app,
        "POST",
        uri,
        &[("X-Api-Key", "seerr-key-123")],
        Some(json!({"mediaType": "movie", "mediaId": 550, "serverId": 1})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{error}");
    assert!(ctrl.user_submissions.lock().unwrap().is_empty());
    assert!(ctrl.submitted.lock().unwrap().is_empty());
}

#[tokio::test]
async fn p08e_session_create_checks_malformed_overrides_even_behind_defaults() {
    let ctrl = Arc::new(SessionCompatTestControl::new(fixture_rows()));
    let app = full_app(ctrl.clone(), true, true);
    for mut body in [
        json!({"rootFolder": null, "root_path": "/media/../escape"}),
        json!({"profileId": null, "profile_id": 0}),
        json!({"serverId": 0, "server_id": -1}),
        json!({"tags": [0]}),
    ] {
        body["mediaType"] = json!("movie");
        body["mediaId"] = json!(550);
        let (status, error) = send(
            &app,
            "POST",
            "/seerr/api/v1/request",
            &ALICE_WRITE_HEADERS,
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {error}");
    }
    assert!(ctrl.user_submissions.lock().unwrap().is_empty());
    assert!(ctrl.submitted.lock().unwrap().is_empty());
}

#[tokio::test]
async fn p08e_session_create_refuses_denial_and_unowned_replies_without_fallback() {
    let ctrl = Arc::new(SessionCompatTestControl::new(fixture_rows()));
    let app = full_app(ctrl.clone(), true, true);
    let submit = || {
        send(
            &app,
            "POST",
            "/seerr/api/v1/request",
            &ALICE_WRITE_HEADERS,
            Some(json!({"mediaType": "movie", "mediaId": 550})),
        )
    };
    *ctrl.user_submit_reply.lock().unwrap() =
        Some(Err(MonarrError::Policy("quota reached".into())));
    let (status, denied) = submit().await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{denied}");
    assert_eq!(ctrl.user_submissions.lock().unwrap()[0].0, "uid-alice-1");

    // The movie and display name still match. Missing or contradictory ownership
    // must not expose another account's receipt or produce a second write.
    for (owner, alternate) in [
        (Value::Null, Value::Null),
        (json!("uid-bob-2"), Value::Null),
        (json!("uid-alice-1"), json!("uid-bob-2")),
    ] {
        let mut row = fixture_rows().remove(0);
        row["id"] = json!("private-receipt");
        row["user_id"] = owner;
        row["requested_by_user_id"] = alternate;
        *ctrl.user_submit_reply.lock().unwrap() = Some(Ok(row));
        let (status, body) = submit().await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert!(body.get("id").is_none());
        assert!(!body.to_string().contains("private-receipt"));
        assert!(!body.to_string().contains("uid-bob-2"));
    }
    assert_eq!(ctrl.user_submissions.lock().unwrap().len(), 4);
    assert!(ctrl.submitted.lock().unwrap().is_empty());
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

    // Enabled service + portal: self-scoped POST /request is allowed for sessions, while admin approve stays denied.
    let app = full_app(ctrl.clone(), true, true);
    let (s, _) = send(
        &app,
        "POST",
        "/seerr/api/v1/request/req-1/approve",
        &[("Cookie", "monarr_session=sess-alice")],
        None,
    )
    .await;
    assert!(
        matches!(s, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
        "session approve POST must be denied, got {s}"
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

struct SecurityFixTestControl {
    auth_local_calls: AtomicUsize,
    list_users_calls: AtomicUsize,
    logout_tokens: Mutex<Vec<String>>,
    plex_response: Mutex<Value>,
    blocklist: Mutex<Vec<Value>>,
    issues: Mutex<Vec<Value>>,
}

impl SecurityFixTestControl {
    fn new() -> Self {
        Self {
            auth_local_calls: AtomicUsize::new(0),
            list_users_calls: AtomicUsize::new(0),
            logout_tokens: Mutex::new(Vec::new()),
            plex_response: Mutex::new(
                json!({ "user": { "id": "uid-alice", "username": "alice" } }),
            ),
            blocklist: Mutex::new(vec![
                json!({ "tmdbId": 10, "mediaType": "movie", "title": "Standalone Ten" }),
                json!({ "tmdbId": 10, "mediaType": "movie", "title": "collection:10" }),
                json!({ "tmdbId": 11, "mediaType": "movie", "title": "collection:10:Part Two" }),
            ]),
            issues: Mutex::new(vec![
                json!({
                    "id": "iss-alice",
                    "kind": "movie",
                    "tmdb_id": 550,
                    "issue_type": "video",
                    "status": "open",
                    "message": "alice issue",
                    "reported_by_user_id": "uid-alice",
                    "created_at": "2026-12-10T00:00:00Z",
                    "updated_at": "2026-12-10T00:00:00Z"
                }),
                json!({
                    "id": "iss-bob",
                    "kind": "movie",
                    "tmdb_id": 603,
                    "issue_type": "audio",
                    "status": "resolved",
                    "message": "bob issue",
                    "reported_by_user_id": "uid-bob",
                    "created_at": "2026-12-10T01:00:00Z",
                    "updated_at": "2026-12-10T01:00:00Z"
                }),
            ]),
        }
    }
}

#[async_trait]
impl ControlPlane for SecurityFixTestControl {
    async fn status_json(&self) -> Result<Value> {
        Ok(json!({ "ok": true }))
    }

    async fn list_modules(&self) -> Vec<ModuleDescriptor> {
        vec![]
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

    async fn seerr_authenticate_local(&self, username: &str, password: &str) -> Result<Value> {
        self.auth_local_calls.fetch_add(1, Ordering::SeqCst);
        if (username == "alice" || username == "alice@example.test") && password == "ValidPass123!"
        {
            Ok(json!({
                "token": "sess-temp-1",
                "user": {
                    "id": "uid-alice",
                    "username": "alice",
                    "email": "alice@example.test",
                    "permissions": 1,
                    "created_at": "2026-12-10T00:00:00Z",
                    "updated_at": "2026-12-10T00:00:00Z"
                }
            }))
        } else {
            Err(MonarrError::Policy("invalid credentials".into()))
        }
    }

    async fn seerr_authenticate_plex(&self, _req: Value) -> Result<Value> {
        Ok(self.plex_response.lock().unwrap().clone())
    }

    async fn seerr_logout_session(&self, token: &str) -> Result<Value> {
        self.logout_tokens.lock().unwrap().push(token.to_string());
        Ok(json!({ "revoked": true }))
    }

    async fn seerr_compat_user_id(&self, user_id: &str) -> Result<u64> {
        match user_id {
            "uid-alice" => Ok(42),
            "uid-bob" => Ok(99),
            _ => Err(MonarrError::NotFound("user not found".into())),
        }
    }

    async fn seerr_list_users(&self) -> Result<Value> {
        self.list_users_calls.fetch_add(1, Ordering::SeqCst);
        Ok(json!([
            {
                "id": "uid-alice",
                "username": "alice",
                "email": "alice@example.test",
                "permissions": 1,
                "created_at": "2026-12-10T00:00:00Z",
                "updated_at": "2026-12-10T00:00:00Z"
            },
            {
                "id": "uid-bob",
                "username": "bob",
                "email": "bob@example.test",
                "permissions": 1,
                "created_at": "2026-12-10T00:00:00Z",
                "updated_at": "2026-12-10T00:00:00Z"
            }
        ]))
    }

    async fn seerr_user_quota(&self, user_id: &str) -> Result<Value> {
        Ok(json!({
            "user_id": user_id,
            "movie_used": 1,
            "movie_limit": 5,
            "movie_days": 7,
            "movie_remaining": 4,
            "tv_used": 0,
            "tv_limit": 3,
            "tv_days": 7,
            "tv_remaining": 3
        }))
    }

    async fn seerr_user_settings_update(
        &self,
        _user_id: &str,
        _section: &str,
        _patch: Value,
        _is_privileged: bool,
    ) -> Result<Value> {
        Ok(json!({ "updated": true }))
    }

    async fn seerr_blocklist_list(&self) -> Result<Value> {
        Ok(Value::Array(self.blocklist.lock().unwrap().clone()))
    }

    async fn seerr_blocklist_collection_remove(&self, collection_id: u64) -> Result<bool> {
        let mut bl = self.blocklist.lock().unwrap();
        let before = bl.len();
        let exact = format!("collection:{collection_id}");
        let prefix = format!("collection:{collection_id}:");
        bl.retain(|e| {
            !e["title"]
                .as_str()
                .is_some_and(|t| t == exact || t.starts_with(&prefix))
        });
        Ok(bl.len() < before)
    }

    async fn seerr_blocklist_remove(
        &self,
        tmdb_id: u64,
        _kind: Option<monarr_core::MediaKind>,
    ) -> Result<bool> {
        let mut bl = self.blocklist.lock().unwrap();
        let before = bl.len();
        if let Some(pos) = bl.iter().position(|e| {
            e["tmdbId"].as_u64() == Some(tmdb_id)
                && e["title"]
                    .as_str()
                    .is_some_and(|t| t.starts_with("collection:"))
        }) {
            bl.remove(pos);
        }
        Ok(bl.len() < before)
    }

    async fn seerr_list_issues(&self, _filter: Value) -> Result<Value> {
        Ok(Value::Array(self.issues.lock().unwrap().clone()))
    }

    async fn seerr_reopen_issue(&self, issue_id: &str) -> Result<Value> {
        Ok(json!({
            "id": issue_id,
            "kind": "movie",
            "tmdb_id": 603,
            "issue_type": "audio",
            "status": "open",
            "message": "bob issue",
            "created_at": "2026-12-10T01:00:00Z",
            "updated_at": "2026-12-11T00:00:00Z"
        }))
    }

    async fn seerr_media_list(&self) -> Result<Value> {
        Ok(json!([{ "id": "m1", "mediaType": "movie", "tmdbId": 550, "status": 5 }]))
    }

    async fn seerr_override_rules_list(&self) -> Result<Value> {
        Ok(json!([]))
    }
}

fn direct_security_app(
    ctrl: Arc<SecurityFixTestControl>,
    cfg: WebConfig,
    principal: Option<crate::auth::AuthPrincipal>,
) -> axum::Router {
    let st = WebAppState {
        cfg: cfg.clone(),
        control: ctrl,
        mcp: None,
        events: EventBus::new(8),
    };
    super::router()
        .merge(super::native_requests_extensions_router())
        .with_state(st)
        .layer(axum::Extension(principal))
        .layer(axum::Extension(crate::EffectiveWebConfig(Arc::new(cfg))))
        .layer(axum::Extension(Arc::new(crate::auth::AuthIpLimiter::new())))
}

#[tokio::test]
async fn seerr_security_fixes_sentinel_cookie_rbac_numeric_id_and_issues() {
    let ctrl = Arc::new(SecurityFixTestControl::new());
    let cfg_db_only = WebConfig {
        auth_token: None,
        seerr_compat_api_key: Some(SecretString::new("seerr-key-123")),
        enable_seerr_compat: true,
        enable_requests_portal: true,
        ..Default::default()
    };

    // WEB-P0-01: "__plex_pin__" sentinel rejected before hitting ControlPlane.
    let anon_app = direct_security_app(ctrl.clone(), cfg_db_only.clone(), None);
    let (s, _) = send(
        &anon_app,
        "POST",
        "/api/v1/auth/local",
        &[],
        Some(json!({ "username": "__plex_pin__", "password": "{\"auth_token\":\"evil\"}" })),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(ctrl.auth_local_calls.load(Ordering::SeqCst), 0);

    // COMPAT-P1-06: authToken with ';' rejected (400); missing/unsafe server token fails closed (500) with no Set-Cookie.
    let (s, _) = send(
        &anon_app,
        "POST",
        "/api/v1/auth/plex",
        &[],
        Some(json!({ "authToken": "tok;Path=/admin" })),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    for bad_resp in [
        json!({ "user": { "id": "uid-alice", "username": "alice" } }),
        json!({ "token": "bad;Secure", "user": { "id": "uid-alice", "username": "alice" } }),
    ] {
        *ctrl.plex_response.lock().unwrap() = bad_resp;
        let req = Request::builder()
            .method("POST")
            .uri("/api/v1/auth/plex")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "authToken": "validPlexToken" }).to_string(),
            ))
            .unwrap();
        let resp = anon_app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(resp.headers().get(header::SET_COOKIE).is_none());
    }

    // COMPAT-P1-07: Under auth_token = None, non-admin session principal is denied (403).
    let alice = crate::auth::AuthPrincipal {
        kind: "session".to_string(),
        user_id: Some("uid-alice".to_string()),
        username: "alice".to_string(),
        role: "requester".to_string(),
        is_admin: false,
        movie_quota_limit: Some(5),
        tv_quota_limit: Some(3),
        raw_user: Some(json!({
            "id": "uid-alice",
            "username": "alice",
            "email": "alice@example.test",
            "permissions": 1
        })),
    };
    let alice_app = direct_security_app(ctrl.clone(), cfg_db_only.clone(), Some(alice));
    let (s, _) = send(
        &alice_app,
        "GET",
        "/api/v1/requests/service-defaults",
        &[],
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = send(
        &alice_app,
        "DELETE",
        "/api/v1/requests/media/media-550/files",
        &[],
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // COMPAT-P1-16: Numeric compat_id resolves for self (200), denies cross-user (403) without listing users.
    let (s, quota) = send(&alice_app, "GET", "/api/v1/user/42/quota", &[], None).await;
    assert_eq!(s, StatusCode::OK, "{quota}");
    let (s, _) = send(&alice_app, "GET", "/api/v1/user/99/quota", &[], None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(ctrl.list_users_calls.load(Ordering::SeqCst), 0);

    // COMPAT-P1-05: Password change verifies currentPassword and revokes ephemeral + active tokens.
    let (s, _) = send(
        &alice_app,
        "POST",
        "/api/v1/user/42/settings/password",
        &[("Cookie", "monarr_session=active-alice-sess")],
        Some(json!({ "currentPassword": "ValidPass123!", "newPassword": "NewStrongPass!2026" })),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let revoked = ctrl.logout_tokens.lock().unwrap().clone();
    assert!(revoked.iter().any(|t| t == "sess-temp-1"));
    assert!(revoked.iter().any(|t| t == "active-alice-sess"));

    // AS-61: Alice sees only her own issue and gets 403 on Bob's issue.
    let (s, issues) = send(&alice_app, "GET", "/api/v1/issue", &[], None).await;
    assert_eq!(s, StatusCode::OK, "{issues}");
    assert_eq!(issues["pageInfo"]["results"], json!(1));
    let (s, _) = send(&alice_app, "GET", "/api/v1/issue/iss-bob", &[], None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // AS-61: Manager can reopen an issue; standalone movie tmdbId=10 survives collection 10 delete.
    let manager = crate::auth::AuthPrincipal {
        kind: "session".to_string(),
        user_id: Some("uid-mgr".to_string()),
        username: "mgr".to_string(),
        role: "manager".to_string(),
        is_admin: false,
        movie_quota_limit: None,
        tv_quota_limit: None,
        raw_user: Some(json!({
            "id": "uid-mgr",
            "username": "mgr",
            "permissions": 1 << 4
        })),
    };
    let mgr_app = direct_security_app(ctrl.clone(), cfg_db_only.clone(), Some(manager));
    let (s, reopened) = send(&mgr_app, "POST", "/api/v1/issue/iss-bob/open", &[], None).await;
    assert_eq!(s, StatusCode::OK, "{reopened}");
    assert_eq!(reopened["status"], json!(1));

    let admin_cfg = WebConfig {
        auth_token: Some(SecretString::new("admin-tok")),
        seerr_compat_api_key: Some(SecretString::new("seerr-key-123")),
        enable_seerr_compat: true,
        enable_requests_portal: true,
        ..Default::default()
    };
    let admin = crate::auth::AuthPrincipal {
        kind: "admin_token".to_string(),
        user_id: None,
        username: "admin".to_string(),
        role: "admin".to_string(),
        is_admin: true,
        movie_quota_limit: None,
        tv_quota_limit: None,
        raw_user: None,
    };
    let admin_app = direct_security_app(ctrl.clone(), admin_cfg, Some(admin));
    let (s, about) = send(
        &admin_app,
        "GET",
        "/api/v1/settings/about",
        &[("Authorization", "Bearer admin-tok")],
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{about}");
    assert_eq!(about["totalMediaItems"], json!(1));

    let (s, _) = send(
        &admin_app,
        "DELETE",
        "/api/v1/blocklist/collection/10",
        &[("Authorization", "Bearer admin-tok")],
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let remaining = ctrl.blocklist.lock().unwrap().clone();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0]["title"], json!("Standalone Ten"));

    // AS-61: enrich_discover_media_info does not panic on non-object array items.
    let st_enrich = WebAppState {
        cfg: WebConfig::default(),
        control: ctrl.clone(),
        mcp: None,
        events: EventBus::new(4),
    };
    let mut page = json!({ "results": ["not-an-object", 42, null] });
    super::v1_extended::enrich_discover_media_info(&st_enrich, &mut page).await;
    assert_eq!(page["results"].as_array().unwrap().len(), 3);
}
