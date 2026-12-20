use serde_json::{json, Value};

const MAX_FILES: usize = 4096;
const TELL_STATUS_FIELDS: [&str; 4] = ["gid", "status", "files", "totalLength"];

pub(super) async fn inspect(
    http: &reqwest::Client,
    endpoint: &url::Url,
    target: &super::Target,
) -> monarr_core::Result<super::Observation> {
    if target.account.is_some() || target.peer.is_some() {
        return Err(super::held());
    }

    let gid = target.job_id.as_str();
    if !is_valid_gid(gid) {
        return Err(super::held());
    }

    let secret = target.secret.expose_secret();
    if secret.is_empty() || secret.chars().any(char::is_control) {
        return Err(super::held());
    }
    let token = format!("token:{secret}");

    let session_result = rpc_call(
        http,
        endpoint,
        "monarr-aria2-session",
        "aria2.getSessionInfo",
        json!([token]),
    )
    .await?;

    let session_id = session_result
        .as_object()
        .and_then(|obj| obj.get("sessionId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.trim() == *s && !s.chars().any(char::is_control))
        .ok_or_else(super::held)?;

    let status_result = rpc_call(
        http,
        endpoint,
        "monarr-aria2-status",
        "aria2.tellStatus",
        json!([token, gid, TELL_STATUS_FIELDS]),
    )
    .await?;

    let status_obj = status_result.as_object().ok_or_else(super::held)?;

    let returned_gid = status_obj
        .get("gid")
        .and_then(Value::as_str)
        .ok_or_else(super::held)?;
    if returned_gid != gid {
        return Err(super::held());
    }

    let state = parse_state(
        status_obj
            .get("status")
            .and_then(Value::as_str)
            .ok_or_else(super::held)?,
    )?;

    let total_length_str = status_obj
        .get("totalLength")
        .and_then(Value::as_str)
        .ok_or_else(super::held)?;
    let total_length: u64 = parse_decimal(total_length_str)?;

    let raw_files = status_obj
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(super::held)?;
    if raw_files.is_empty() || raw_files.len() > MAX_FILES {
        return Err(super::held());
    }

    let mut files = Vec::with_capacity(raw_files.len());
    let mut sum_bytes: u64 = 0;
    for (pos, entry) in raw_files.iter().enumerate() {
        let obj = entry.as_object().ok_or_else(super::held)?;

        let index_str = obj
            .get("index")
            .and_then(Value::as_str)
            .ok_or_else(super::held)?;
        let index: usize = parse_decimal(index_str)?;
        if index != pos + 1 {
            return Err(super::held());
        }

        let path = obj
            .get("path")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
            .ok_or_else(super::held)?
            .to_string();

        let length_str = obj
            .get("length")
            .and_then(Value::as_str)
            .ok_or_else(super::held)?;
        let bytes: u64 = parse_decimal(length_str)?;
        sum_bytes = sum_bytes.checked_add(bytes).ok_or_else(super::held)?;

        let selected = match obj.get("selected").and_then(Value::as_str) {
            Some("true") => true,
            Some("false") => false,
            _ => return Err(super::held()),
        };

        files.push(super::Part {
            path,
            bytes,
            selected,
        });
    }

    if sum_bytes != total_length {
        return Err(super::held());
    }

    Ok(super::Observation {
        identity: format!("{session_id}:{gid}"),
        state,
        files,
    })
}

async fn rpc_call(
    http: &reqwest::Client,
    endpoint: &url::Url,
    correlation_id: &str,
    method: &str,
    params: Value,
) -> monarr_core::Result<Value> {
    let payload = json!({
        "jsonrpc": "2.0",
        "id": correlation_id,
        "method": method,
        "params": params,
    });

    let response = http
        .post(endpoint.as_str())
        .json(&payload)
        .send()
        .await
        .map_err(|_| super::held())?;

    let raw = super::body(response).await?;
    let parsed: Value = serde_json::from_slice(&raw).map_err(|_| super::held())?;
    let obj = parsed.as_object().ok_or_else(super::held)?;

    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(super::held());
    }
    if obj.get("id").and_then(Value::as_str) != Some(correlation_id) {
        return Err(super::held());
    }
    if obj.get("error").is_some_and(|e| !e.is_null()) {
        return Err(super::held());
    }

    obj.get("result")
        .filter(|r| !r.is_null())
        .cloned()
        .ok_or_else(super::held)
}

fn is_valid_gid(gid: &str) -> bool {
    gid.len() == 16 && gid.bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse_state(status: &str) -> monarr_core::Result<super::State> {
    match status {
        "active" => Ok(super::State::Active),
        "waiting" => Ok(super::State::Queued),
        "paused" => Ok(super::State::Paused),
        "error" => Ok(super::State::Failed),
        "complete" => Ok(super::State::Complete),
        "removed" => Ok(super::State::Stopped),
        _ => Err(super::held()),
    }
}

fn parse_decimal<T: std::str::FromStr>(raw: &str) -> monarr_core::Result<T> {
    if raw.is_empty()
        || (raw.len() > 1 && raw.starts_with('0'))
        || !raw.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(super::held());
    }
    raw.parse::<T>().map_err(|_| super::held())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::State,
        http::StatusCode,
        response::{IntoResponse, Response},
        routing::post,
        Json, Router,
    };
    use std::sync::{Arc, Mutex};

    const VALID_GID: &str = "2089b05ecca3d829";

    #[derive(Clone, Default)]
    struct MockAria2State {
        calls: Arc<Mutex<Vec<(String, Value)>>>,
        mode: MockMode,
    }

    #[derive(Clone, Copy, Default)]
    enum MockMode {
        #[default]
        Valid,
        Paused,
        BadCorrelationId,
        RpcError,
        WrongGid,
        AmbiguousDecimal,
        TotalLengthMismatch,
        DuplicateIndex,
        OutOfOrderIndex,
        BoolSelected,
        UnknownStatus,
        Http500,
    }

    async fn mock_rpc(State(state): State<MockAria2State>, Json(req): Json<Value>) -> Response {
        let method = req["method"].as_str().unwrap_or_default().to_string();
        let params = req["params"].clone();
        state.calls.lock().unwrap().push((method.clone(), params));

        if matches!(state.mode, MockMode::Http500) {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }

        let id = match state.mode {
            MockMode::BadCorrelationId => json!("wrong-id"),
            _ => req["id"].clone(),
        };

        if matches!(state.mode, MockMode::RpcError) && method == "aria2.tellStatus" {
            return Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": 1, "message": "secret-leak-check" }
            }))
            .into_response();
        }

        let result = match method.as_str() {
            "aria2.getSessionInfo" => json!({ "sessionId": "sess-abc123" }),
            "aria2.tellStatus" => {
                let gid = match state.mode {
                    MockMode::WrongGid => "0000000000000000",
                    _ => VALID_GID,
                };
                let status = match state.mode {
                    MockMode::Paused => "paused",
                    MockMode::UnknownStatus => "seeding",
                    _ => "complete",
                };
                let total_length = match state.mode {
                    MockMode::AmbiguousDecimal => json!("01024"),
                    MockMode::TotalLengthMismatch => json!("1499"),
                    _ => json!("1500"),
                };
                let idx2 = match state.mode {
                    MockMode::DuplicateIndex => "1",
                    MockMode::OutOfOrderIndex => "3",
                    _ => "2",
                };
                let selected1 = match state.mode {
                    MockMode::BoolSelected => json!(true),
                    _ => json!("true"),
                };
                json!({
                    "gid": gid,
                    "status": status,
                    "totalLength": total_length,
                    "files": [
                        {
                            "index": "1",
                            "path": "/downloads/Movie/Movie.mkv",
                            "length": "1000",
                            "selected": selected1
                        },
                        {
                            "index": idx2,
                            "path": "/downloads/Movie/Sample.mkv",
                            "length": "500",
                            "selected": "false"
                        }
                    ]
                })
            }
            other => panic!("unexpected aria2 RPC method: {other}"),
        };

        Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result
        }))
        .into_response()
    }

    async fn spawn_mock(mode: MockMode) -> (url::Url, Arc<Mutex<Vec<(String, Value)>>>) {
        let state = MockAria2State {
            calls: Arc::new(Mutex::new(Vec::new())),
            mode,
        };
        let calls = Arc::clone(&state.calls);
        let app = Router::new()
            .route("/jsonrpc", post(mock_rpc))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let url = url::Url::parse(&format!("http://{addr}/jsonrpc")).unwrap();
        (url, calls)
    }

    fn test_target(endpoint: &url::Url, job_id: &str) -> super::super::Target {
        super::super::Target {
            provider: "aria2".to_string(),
            instance: "aria2-loopback".to_string(),
            endpoint: endpoint.to_string(),
            job_id: job_id.to_string(),
            secret: monarr_core::SecretString::new("test-secret"),
            account: None,
            peer: None,
            expected_manifest_sha256: None,
        }
    }

    #[tokio::test]
    async fn aria2_inspect_reads_session_and_status_read_only() {
        let (endpoint, calls) = spawn_mock(MockMode::Valid).await;
        let http = reqwest::Client::new();
        let target = test_target(&endpoint, VALID_GID);

        let obs = inspect(&http, &endpoint, &target).await.unwrap();
        assert_eq!(obs.identity, format!("sess-abc123:{VALID_GID}"));
        assert_eq!(obs.state, super::super::State::Complete);
        assert_eq!(obs.files.len(), 2);
        assert_eq!(obs.files[0].path, "/downloads/Movie/Movie.mkv");
        assert_eq!(obs.files[0].bytes, 1000);
        assert!(obs.files[0].selected);
        assert_eq!(obs.files[1].path, "/downloads/Movie/Sample.mkv");
        assert_eq!(obs.files[1].bytes, 500);
        assert!(!obs.files[1].selected);

        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].0, "aria2.getSessionInfo");
        assert_eq!(recorded[0].1, json!(["token:test-secret"]));
        assert_eq!(recorded[1].0, "aria2.tellStatus");
        assert_eq!(
            recorded[1].1,
            json!([
                "token:test-secret",
                VALID_GID,
                ["gid", "status", "files", "totalLength"]
            ])
        );
    }

    #[tokio::test]
    async fn aria2_rejects_invalid_target_gid_or_unsupported_fields() {
        let (endpoint, calls) = spawn_mock(MockMode::Valid).await;
        let http = reqwest::Client::new();

        let bad_gid = test_target(&endpoint, "2089b05ecca3d82z");
        assert!(inspect(&http, &endpoint, &bad_gid).await.is_err());

        let short_gid = test_target(&endpoint, "2089b05e");
        assert!(inspect(&http, &endpoint, &short_gid).await.is_err());

        let mut with_account = test_target(&endpoint, VALID_GID);
        with_account.account = Some("alice".to_string());
        assert!(inspect(&http, &endpoint, &with_account).await.is_err());

        let mut with_peer = test_target(&endpoint, VALID_GID);
        with_peer.peer = Some("peer-1".to_string());
        assert!(inspect(&http, &endpoint, &with_peer).await.is_err());

        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn aria2_rejects_payload_drift_and_rpc_errors() {
        let http = reqwest::Client::new();
        for mode in [
            MockMode::BadCorrelationId,
            MockMode::RpcError,
            MockMode::WrongGid,
            MockMode::AmbiguousDecimal,
            MockMode::TotalLengthMismatch,
            MockMode::DuplicateIndex,
            MockMode::OutOfOrderIndex,
            MockMode::BoolSelected,
            MockMode::UnknownStatus,
            MockMode::Http500,
        ] {
            let (endpoint, _) = spawn_mock(mode).await;
            let target = test_target(&endpoint, VALID_GID);
            assert!(inspect(&http, &endpoint, &target).await.is_err());
        }
    }

    #[tokio::test]
    async fn aria2_preserves_paused_job_across_repeated_read_only_probes() {
        let (endpoint, calls) = spawn_mock(MockMode::Paused).await;
        let http = reqwest::Client::new();
        let target = test_target(&endpoint, VALID_GID);

        let first = inspect(&http, &endpoint, &target).await.unwrap();
        let second = inspect(&http, &endpoint, &target).await.unwrap();
        assert_eq!(first.state, super::super::State::Paused);
        assert_eq!(first.identity, second.identity);
        assert_eq!(first.files.len(), 2);
        assert_eq!(first.files[0].bytes, 1000);
        assert!(first.files[0].selected);
        assert!(!first.files[1].selected);

        let methods: Vec<String> = calls
            .lock()
            .unwrap()
            .iter()
            .map(|(m, _)| m.clone())
            .collect();
        assert_eq!(
            methods,
            vec![
                "aria2.getSessionInfo",
                "aria2.tellStatus",
                "aria2.getSessionInfo",
                "aria2.tellStatus",
            ]
        );
    }

    #[tokio::test]
    async fn aria2_scoped_contract_verifies_manifest_recovers_lost_add_and_rejects_unsupported_controls(
    ) {
        use axum::{extract::State, http::StatusCode, response::IntoResponse, routing::post, Json};
        use std::sync::{Arc, Mutex};

        const GID: &str = "0123456789abcdef";
        struct Aria2Mock {
            drop_add: bool,
            status: String,
            wrong_bytes: bool,
            removed: bool,
        }
        let st = Arc::new(Mutex::new(Aria2Mock {
            drop_add: true,
            status: "paused".into(),
            wrong_bytes: false,
            removed: false,
        }));
        let app = Router::new()
            .route(
                "/jsonrpc",
                post(move |State(st): State<Arc<Mutex<Aria2Mock>>>, Json(req): Json<Value>| async move {
                    let mut g = st.lock().unwrap();
                    let id = req["id"].clone();
                    let method = req["method"].as_str().unwrap();
                    match method {
                        "aria2.addUri" => {
                            if g.drop_add {
                                return (StatusCode::BAD_GATEWAY, "dropped").into_response();
                            }
                            Json(json!({"jsonrpc": "2.0", "id": id, "result": GID})).into_response()
                        }
                        "aria2.tellStatus" => {
                            let sz = if g.wrong_bytes { "9999" } else { "4096" };
                            Json(json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "gid": GID,
                                    "status": g.status,
                                    "totalLength": sz,
                                    "files": [
                                        {"index": "1", "path": "Show/ep01.mkv", "length": sz, "selected": "true"}
                                    ]
                                }
                            })).into_response()
                        }
                        "aria2.unpause" => {
                            g.status = "active".into();
                            Json(json!({"jsonrpc": "2.0", "id": id, "result": GID})).into_response()
                        }
                        "aria2.forceRemove" => {
                            g.removed = true;
                            g.status = "removed".into();
                            Json(json!({"jsonrpc": "2.0", "id": id, "result": GID})).into_response()
                        }
                        other => panic!("unexpected aria2 call: {other}"),
                    }
                }),
            )
            .with_state(Arc::clone(&st));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let req = super::super::ScopedHandoffRequest {
            instance: "aria2-main".into(),
            endpoint: format!("http://{addr}/jsonrpc"),
            secret: monarr_core::SecretString::new("aria2-secret"),
            account: None,
            job_id: GID.into(),
            marker: "marker-a2".into(),
            save_dir: "/downloads".into(),
            payload_uri_or_hex: "https://cdn.example/ep01.mkv".into(),
            expected_slots: vec![super::super::ScopedManifestSlot {
                path: "Show/ep01.mkv".into(),
                bytes: 4096,
                selected: true,
            }],
        };

        // 1. Explicit unsupported-control rejection.
        for ctrl in [
            Aria2UnsupportedControl::SetTags,
            Aria2UnsupportedControl::SetCategory,
            Aria2UnsupportedControl::Reannounce,
            Aria2UnsupportedControl::SeedRatioLimit,
            Aria2UnsupportedControl::StrictPrivateWhitelist,
            Aria2UnsupportedControl::PiecePriority,
        ] {
            assert!(reject_unsupported_control(ctrl).is_err());
        }

        // 2. Paused submit recovers lost add reply and validates exact manifest.
        let rec = scoped_submit_paused_and_verify(&req).await.unwrap();
        assert!(rec.paused && rec.files_verified);

        // 3. Manifest byte drift blocks unpause, and rollback forces removal without deleting disk data.
        st.lock().unwrap().wrong_bytes = true;
        assert!(scoped_unpause_verified(&req, &rec).await.is_err());
        assert_eq!(st.lock().unwrap().status, "paused");
        scoped_rollback_attempt(&req, &rec).await.unwrap();
        assert!(st.lock().unwrap().removed);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Aria2UnsupportedControl {
    SetTags,
    SetCategory,
    Reannounce,
    SeedRatioLimit,
    StrictPrivateWhitelist,
    PiecePriority,
}

impl Aria2UnsupportedControl {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SetTags => "set_tags",
            Self::SetCategory => "set_category",
            Self::Reannounce => "reannounce",
            Self::SeedRatioLimit => "seed_ratio_limit",
            Self::StrictPrivateWhitelist => "strict_private_whitelist",
            Self::PiecePriority => "piece_priority",
        }
    }
}

pub fn reject_unsupported_control(control: Aria2UnsupportedControl) -> monarr_core::Result<()> {
    Err(monarr_core::MonarrError::Policy(format!(
        "aria2 adapter explicitly refuses unsupported control '{}' instead of ignoring it",
        control.as_str()
    )))
}

fn aria2_token(req: &super::ScopedHandoffRequest) -> monarr_core::Result<String> {
    let secret = req.secret.expose_secret();
    if secret.is_empty() || secret.chars().any(char::is_control) {
        return Err(super::held());
    }
    Ok(format!("token:{secret}"))
}

fn validate_aria2_payload(raw: &str) -> monarr_core::Result<()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(super::held());
    }
    if trimmed
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("magnet:"))
    {
        let parsed = url::Url::parse(trimmed).map_err(|_| super::held())?;
        for (k, v) in parsed.query_pairs() {
            if k.eq_ignore_ascii_case("tr") {
                if let Some(host) = crate::extract_tracker_host(&v) {
                    if crate::is_strict_whitelist_tracker_domain(&host) {
                        return Err(monarr_core::MonarrError::Policy(format!(
                            "aria2 is banned on strict private tracker '{host}'"
                        )));
                    }
                }
            }
        }
        return Ok(());
    }
    let parsed = monarr_kernel::http::validate_http_url_with_policy(
        trimmed,
        monarr_kernel::http::IpScopePolicy::PublicOnly,
    )?;
    if let Some(host) = parsed.host_str().and_then(crate::extract_tracker_host) {
        if crate::is_strict_whitelist_tracker_domain(&host) {
            return Err(monarr_core::MonarrError::Policy(format!(
                "aria2 is banned on strict private tracker '{host}'"
            )));
        }
    }
    Ok(())
}

pub async fn scoped_submit_paused_and_verify(
    req: &super::ScopedHandoffRequest,
) -> monarr_core::Result<super::ScopedHandoffReceipt> {
    validate_aria2_payload(&req.payload_uri_or_hex)?;
    let (endpoint, http) = super::validate_scoped_request_common(super::Provider::Aria2, req)?;
    if !is_valid_gid(&req.job_id) {
        return Err(super::held());
    }
    let token = aria2_token(req)?;
    let selected_indices: Vec<String> = req
        .expected_slots
        .iter()
        .enumerate()
        .filter(|(_, s)| s.selected)
        .map(|(i, _)| (i + 1).to_string())
        .collect();
    let mut opts = json!({
        "gid": req.job_id,
        "dir": req.save_dir,
        "pause": "true",
    });
    if !selected_indices.is_empty() {
        opts["select-file"] = json!(selected_indices.join(","));
    }
    match rpc_call(
        &http,
        &endpoint,
        "monarr-aria2-add",
        "aria2.addUri",
        json!([token, [req.payload_uri_or_hex], opts]),
    )
    .await
    {
        Ok(_) => {}
        Err(add_err) => {
            // Only recover a lost transport reply when tellStatus confirms the exact paused manifest.
            // (BTN/PTP/SSRF rejections already fail closed in validate_aria2_payload before RPC.)
            if let Ok(rec) = verify_aria2_paused_manifest(&http, &endpoint, &token, req, true).await
            {
                return Ok(rec);
            }
            return Err(add_err);
        }
    }
    verify_aria2_paused_manifest(&http, &endpoint, &token, req, true).await
}

pub async fn scoped_recover_lost_response(
    req: &super::ScopedHandoffRequest,
) -> monarr_core::Result<super::ScopedHandoffReceipt> {
    let (endpoint, http) = super::validate_scoped_request_common(super::Provider::Aria2, req)?;
    if !is_valid_gid(&req.job_id) {
        return Err(super::held());
    }
    let token = aria2_token(req)?;
    verify_aria2_paused_manifest(&http, &endpoint, &token, req, true).await
}

pub async fn scoped_unpause_verified(
    req: &super::ScopedHandoffRequest,
    receipt: &super::ScopedHandoffReceipt,
) -> monarr_core::Result<()> {
    if receipt.workflow_key != "aria2.transfer" || !receipt.paused || !receipt.files_verified {
        return Err(super::held());
    }
    let (endpoint, http) = super::validate_scoped_request_common(super::Provider::Aria2, req)?;
    let token = aria2_token(req)?;
    let verified = verify_aria2_paused_manifest(&http, &endpoint, &token, req, false).await?;
    if verified.manifest_sha256 != receipt.manifest_sha256 {
        return Err(monarr_core::MonarrError::Policy(
            "aria2 payload manifest mismatch; refusing unpause".into(),
        ));
    }
    let _ = rpc_call(
        &http,
        &endpoint,
        "monarr-aria2-unpause",
        "aria2.unpause",
        json!([token, req.job_id]),
    )
    .await?;
    Ok(())
}

pub async fn scoped_rollback_attempt(
    req: &super::ScopedHandoffRequest,
    receipt: &super::ScopedHandoffReceipt,
) -> monarr_core::Result<()> {
    if receipt.workflow_key != "aria2.transfer"
        || !receipt.created_by_attempt
        || !receipt.instance.eq_ignore_ascii_case(&req.instance)
        || !is_valid_gid(&req.job_id)
    {
        return Err(super::held());
    }
    let (endpoint, http) = super::validate_scoped_request_common(super::Provider::Aria2, req)?;
    let token = aria2_token(req)?;
    // Re-verify GID, paused state, and slot path membership before forceRemove.
    let status = rpc_call(
        &http,
        &endpoint,
        "monarr-aria2-verify-rollback",
        "aria2.tellStatus",
        json!([token, req.job_id, ["gid", "status", "files"]]),
    )
    .await?;
    if status["gid"].as_str() != Some(req.job_id.as_str())
        || status["status"].as_str() != Some("paused")
    {
        return Err(monarr_core::MonarrError::Policy(
            "aria2 rollback refused: job identity or paused state mismatch".into(),
        ));
    }
    let files = status["files"].as_array().ok_or_else(super::held)?;
    if files.len() != req.expected_slots.len()
        || files.iter().zip(&req.expected_slots).any(|(obs, exp)| {
            obs["path"]
                .as_str()
                .and_then(|p| super::normalize_manifest_path(p).ok())
                != super::normalize_manifest_path(&exp.path).ok()
        })
    {
        return Err(monarr_core::MonarrError::Policy(
            "aria2 rollback refused: manifest slot paths changed".into(),
        ));
    }
    let _ = rpc_call(
        &http,
        &endpoint,
        "monarr-aria2-remove",
        "aria2.forceRemove",
        json!([token, req.job_id]),
    )
    .await?;
    Ok(())
}

async fn verify_aria2_paused_manifest(
    http: &reqwest::Client,
    endpoint: &url::Url,
    token: &str,
    req: &super::ScopedHandoffRequest,
    created: bool,
) -> monarr_core::Result<super::ScopedHandoffReceipt> {
    let status_result = rpc_call(
        http,
        endpoint,
        "monarr-aria2-verify",
        "aria2.tellStatus",
        json!([token, req.job_id, TELL_STATUS_FIELDS]),
    )
    .await?;
    let status_obj = status_result.as_object().ok_or_else(super::held)?;
    if status_obj.get("gid").and_then(Value::as_str) != Some(req.job_id.as_str()) {
        return Err(super::held());
    }
    let state = parse_state(
        status_obj
            .get("status")
            .and_then(Value::as_str)
            .ok_or_else(super::held)?,
    )?;
    if state != super::State::Paused {
        return Err(monarr_core::MonarrError::Policy(
            "aria2 transfer is not paused as required".into(),
        ));
    }
    let total_length: u64 = parse_decimal(
        status_obj
            .get("totalLength")
            .and_then(Value::as_str)
            .ok_or_else(super::held)?,
    )?;
    let raw_files = status_obj
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(super::held)?;
    let mut files = Vec::with_capacity(raw_files.len());
    let mut sum_bytes: u64 = 0;
    for (pos, entry) in raw_files.iter().enumerate() {
        let obj = entry.as_object().ok_or_else(super::held)?;
        let idx: usize = parse_decimal(
            obj.get("index")
                .and_then(Value::as_str)
                .ok_or_else(super::held)?,
        )?;
        if idx != pos + 1 {
            return Err(super::held());
        }
        let path = obj
            .get("path")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
            .ok_or_else(super::held)?
            .to_string();
        let bytes: u64 = parse_decimal(
            obj.get("length")
                .and_then(Value::as_str)
                .ok_or_else(super::held)?,
        )?;
        sum_bytes = sum_bytes.checked_add(bytes).ok_or_else(super::held)?;
        let selected = match obj.get("selected").and_then(Value::as_str) {
            Some("true") => true,
            Some("false") => false,
            _ => return Err(super::held()),
        };
        files.push(super::Part {
            path,
            bytes,
            selected,
        });
    }
    if sum_bytes != total_length {
        return Err(super::held());
    }
    super::verify_scoped_slots(&req.expected_slots, &files)?;
    let manifest_sha256 =
        super::scoped_manifest_digest("aria2.transfer", &req.instance, &req.job_id, &files);
    Ok(super::ScopedHandoffReceipt {
        workflow_key: "aria2.transfer",
        instance: req.instance.clone(),
        identity: req.job_id.clone(),
        paused: true,
        files_verified: true,
        manifest_sha256,
        created_by_attempt: created,
    })
}
