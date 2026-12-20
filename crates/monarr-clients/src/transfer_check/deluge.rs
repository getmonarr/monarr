use super::{body, held, Observation, Part, State, Target};
use monarr_core::Result;
use reqwest::header::{HeaderMap, ACCEPT, COOKIE, SET_COOKIE};
use reqwest::Client;
use serde::Deserialize;
use serde_json::{json, Value};
use url::Url;

const MAX_MANIFEST_FILES: usize = 4096;
const STATUS_KEYS: [&str; 5] = ["hash", "paused", "state", "files", "file_priorities"];

#[derive(Deserialize)]
struct RpcResponse {
    id: u64,
    result: Option<Value>,
    error: Option<Value>,
}

/// Inspect a single Deluge torrent via the read-only Web JSON-RPC API.
pub(super) async fn inspect(http: &Client, endpoint: &Url, target: &Target) -> Result<Observation> {
    if target.account.is_some()
        || target.peer.is_some()
        || target.secret.is_empty()
        || target.secret.expose_secret().chars().any(char::is_control)
    {
        return Err(held());
    }
    if !endpoint.username().is_empty() || endpoint.password().is_some() {
        return Err(held());
    }
    let expected_hash = normalize_infohash(&target.job_id)?;

    let (login_result, maybe_sid) = rpc_call(
        http,
        endpoint,
        None,
        1,
        "auth.login",
        json!([target.secret.expose_secret()]),
    )
    .await?;
    if login_result.as_bool() != Some(true) {
        return Err(held());
    }
    let session_id = maybe_sid.ok_or_else(held)?;

    let inspect_result = inspect_with_session(http, endpoint, &session_id, &expected_hash).await;
    let cleanup_result = delete_session(http, endpoint, &session_id).await;

    let observation = inspect_result?;
    cleanup_result?;
    Ok(observation)
}

async fn inspect_with_session(
    http: &Client,
    endpoint: &Url,
    session_id: &str,
    expected_hash: &str,
) -> Result<Observation> {
    let (connected_result, _) = rpc_call(
        http,
        endpoint,
        Some(session_id),
        2,
        "web.connected",
        json!([]),
    )
    .await?;
    if connected_result.as_bool() != Some(true) {
        return Err(held());
    }

    let (status_result, _) = rpc_call(
        http,
        endpoint,
        Some(session_id),
        3,
        "core.get_torrent_status",
        json!([expected_hash, STATUS_KEYS, false]),
    )
    .await?;

    parse_torrent_status(endpoint, expected_hash, &status_result)
}

async fn delete_session(http: &Client, endpoint: &Url, session_id: &str) -> Result<()> {
    let (delete_result, _) = rpc_call(
        http,
        endpoint,
        Some(session_id),
        4,
        "auth.delete_session",
        json!([]),
    )
    .await?;
    if delete_result.as_bool() != Some(true) {
        return Err(held());
    }
    Ok(())
}

fn normalize_infohash(raw: &str) -> Result<String> {
    if raw.len() != 40 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(held());
    }
    Ok(raw.to_ascii_lowercase())
}

async fn rpc_call_allow_null(
    http: &Client,
    endpoint: &Url,
    session_id: Option<&str>,
    id: u64,
    method: &str,
    params: Value,
) -> Result<(Value, Option<String>)> {
    let payload = json!({
        "id": id,
        "method": method,
        "params": params,
    });
    let mut req = http
        .post(endpoint.clone())
        .header(ACCEPT, "application/json")
        .json(&payload);
    if let Some(sid) = session_id {
        req = req.header(COOKIE, format!("_session_id={sid}"));
    }
    let resp = req.send().await.map_err(|_| held())?;
    let captured_sid = if session_id.is_none() {
        Some(extract_session_cookie(resp.headers())?)
    } else {
        None
    };
    let bytes = body(resp).await?;
    let rpc: RpcResponse = serde_json::from_slice(&bytes).map_err(|_| held())?;
    if rpc.id != id || rpc.error.is_some() {
        return Err(held());
    }
    Ok((rpc.result.unwrap_or(Value::Null), captured_sid))
}

async fn rpc_call(
    http: &Client,
    endpoint: &Url,
    session_id: Option<&str>,
    id: u64,
    method: &str,
    params: Value,
) -> Result<(Value, Option<String>)> {
    let payload = json!({
        "id": id,
        "method": method,
        "params": params,
    });
    let mut req = http
        .post(endpoint.clone())
        .header(ACCEPT, "application/json")
        .json(&payload);
    if let Some(sid) = session_id {
        req = req.header(COOKIE, format!("_session_id={sid}"));
    }
    let resp = req.send().await.map_err(|_| held())?;
    let captured_sid = if session_id.is_none() {
        Some(extract_session_cookie(resp.headers())?)
    } else {
        None
    };
    let bytes = body(resp).await?;
    let rpc: RpcResponse = serde_json::from_slice(&bytes).map_err(|_| held())?;
    if rpc.id != id || rpc.error.is_some() {
        return Err(held());
    }
    let result = rpc.result.ok_or_else(held)?;
    Ok((result, captured_sid))
}

fn extract_session_cookie(headers: &HeaderMap) -> Result<String> {
    let mut session_id: Option<String> = None;
    for header_val in headers.get_all(SET_COOKIE) {
        let raw = header_val.to_str().map_err(|_| held())?;
        let name_val = raw.split(';').next().unwrap_or("").trim();
        let Some((name, val)) = name_val.split_once('=') else {
            continue;
        };
        if name.trim() == "_session_id" {
            let val = val.trim();
            if val.is_empty()
                || !val.bytes().all(|b| b.is_ascii_graphic() && b != b';')
                || session_id.is_some()
            {
                return Err(held());
            }
            session_id = Some(val.to_string());
        }
    }
    session_id.ok_or_else(held)
}

fn parse_torrent_status(
    endpoint: &Url,
    expected_hash: &str,
    status: &Value,
) -> Result<Observation> {
    let obj = status.as_object().ok_or_else(held)?;
    let raw_hash = obj.get("hash").and_then(Value::as_str).ok_or_else(held)?;
    let verified_hash = normalize_infohash(raw_hash)?;
    if verified_hash != expected_hash {
        return Err(held());
    }

    let paused = obj
        .get("paused")
        .and_then(Value::as_bool)
        .ok_or_else(held)?;
    let state_str = obj.get("state").and_then(Value::as_str).ok_or_else(held)?;
    let state = map_state(paused, state_str)?;

    let files_arr = obj
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(held)?;
    let prios_arr = obj
        .get("file_priorities")
        .and_then(Value::as_array)
        .ok_or_else(held)?;
    if files_arr.is_empty()
        || files_arr.len() > MAX_MANIFEST_FILES
        || files_arr.len() != prios_arr.len()
    {
        return Err(held());
    }

    let mut files = Vec::with_capacity(files_arr.len());
    for (idx, (file_val, prio_val)) in files_arr.iter().zip(prios_arr.iter()).enumerate() {
        let file_obj = file_val.as_object().ok_or_else(held)?;
        let file_index = file_obj
            .get("index")
            .and_then(Value::as_u64)
            .ok_or_else(held)?;
        if file_index != idx as u64 {
            return Err(held());
        }
        let path = file_obj
            .get("path")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
            .ok_or_else(held)?;
        let bytes = file_obj
            .get("size")
            .and_then(Value::as_u64)
            .ok_or_else(held)?;
        let prio = prio_val.as_u64().ok_or_else(held)?;
        if prio > 7 {
            return Err(held());
        }
        files.push(Part {
            path: path.to_string(),
            bytes,
            selected: prio > 0,
        });
    }

    Ok(Observation {
        identity: format!("deluge:{}:{verified_hash}", endpoint.as_str()),
        state,
        files,
    })
}

fn map_state(paused: bool, state: &str) -> Result<State> {
    if state == "Error" {
        return Ok(State::Failed);
    }
    if paused {
        return match state {
            "Paused" => Ok(State::Paused),
            _ => Err(held()),
        };
    }
    match state {
        "Downloading" | "Allocating" | "Checking" | "Moving" => Ok(State::Active),
        "Seeding" => Ok(State::Complete),
        "Queued" => Ok(State::Queued),
        _ => Err(held()),
    }
}

fn validate_deluge_payload(raw: &str) -> Result<()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(held());
    }
    if trimmed
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("magnet:"))
    {
        let parsed = url::Url::parse(trimmed).map_err(|_| held())?;
        for (k, v) in parsed.query_pairs() {
            if k.eq_ignore_ascii_case("tr") {
                if let Some(host) = crate::extract_tracker_host(&v) {
                    if crate::is_strict_whitelist_tracker_domain(&host) {
                        return Err(monarr_core::MonarrError::Policy(format!(
                            "deluge scoped submit refuses magnet on strict private tracker '{host}'"
                        )));
                    }
                }
            }
        }
        return Ok(());
    }
    let _ = monarr_kernel::http::validate_http_url_with_policy(
        trimmed,
        monarr_kernel::http::IpScopePolicy::PublicOnly,
    )?;
    Ok(())
}

pub async fn scoped_submit_paused_and_verify(
    req: &super::ScopedHandoffRequest,
) -> Result<super::ScopedHandoffReceipt> {
    validate_deluge_payload(&req.payload_uri_or_hex)?;
    let (endpoint, http) = super::validate_scoped_request_common(super::Provider::Deluge, req)?;
    let expected_hash = normalize_infohash(&req.job_id)?;
    let sid = open_scoped_session(&http, &endpoint, req).await?;
    let res = async {
        // Pre-check that the target info_hash does not already exist (never hijack existing torrent).
        if let Ok((existing, _)) = rpc_call(
            &http,
            &endpoint,
            Some(&sid),
            2,
            "core.get_torrents_status",
            json!([{"id": [expected_hash]}, ["hash"]]),
        )
        .await
        {
            if existing
                .as_object()
                .is_some_and(|m| m.keys().any(|k| k.eq_ignore_ascii_case(&expected_hash)))
            {
                return Err(monarr_core::MonarrError::Policy(format!(
                    "deluge refuses submit: info_hash '{expected_hash}' already exists"
                )));
            }
        }
        let prios: Vec<u8> = req
            .expected_slots
            .iter()
            .map(|s| if s.selected { 4 } else { 0 })
            .collect();
        let options = json!({
            "add_paused": true,
            "download_location": req.save_dir,
            "file_priorities": prios,
            "label": format!("{}:{}", req.instance, req.marker),
        });
        let add_res = rpc_call(
            &http,
            &endpoint,
            Some(&sid),
            3,
            "core.add_torrent_magnet",
            json!([req.payload_uri_or_hex, options]),
        )
        .await;
        if add_res.is_err() {
            // Lost-response recovery on selected instance before declaring failure.
            // (BTN/PTP/SSRF/existence checks already fail closed before calling add_torrent_magnet.)
            return recover_selected_paused(&http, &endpoint, &sid, req, &expected_hash).await;
        }
        verify_selected_single_match(&http, &endpoint, &sid, req, &expected_hash, true).await
    }
    .await;
    let _ = delete_session(&http, &endpoint, &sid).await;
    res
}

pub async fn scoped_recover_lost_response(
    req: &super::ScopedHandoffRequest,
) -> Result<super::ScopedHandoffReceipt> {
    let (endpoint, http) = super::validate_scoped_request_common(super::Provider::Deluge, req)?;
    let expected_hash = normalize_infohash(&req.job_id)?;
    let sid = open_scoped_session(&http, &endpoint, req).await?;
    let res = recover_selected_paused(&http, &endpoint, &sid, req, &expected_hash).await;
    let _ = delete_session(&http, &endpoint, &sid).await;
    res
}

pub async fn scoped_resume_selected(
    req: &super::ScopedHandoffRequest,
    receipt: &super::ScopedHandoffReceipt,
) -> Result<()> {
    if receipt.workflow_key != "deluge.transfer"
        || !receipt.instance.eq_ignore_ascii_case(&req.instance)
        || !receipt.paused
        || !receipt.files_verified
    {
        return Err(monarr_core::MonarrError::Policy(
            "deluge resume refused: unverified receipt or instance mismatch".into(),
        ));
    }
    let (endpoint, http) = super::validate_scoped_request_common(super::Provider::Deluge, req)?;
    let expected_hash = normalize_infohash(&req.job_id)?;
    let sid = open_scoped_session(&http, &endpoint, req).await?;
    let res = async {
        let verified =
            verify_selected_single_match(&http, &endpoint, &sid, req, &expected_hash, false)
                .await?;
        if verified.manifest_sha256 != receipt.manifest_sha256 {
            return Err(monarr_core::MonarrError::Policy(
                "deluge manifest drift before resume; leaving untouched".into(),
            ));
        }
        let _ = rpc_call_allow_null(
            &http,
            &endpoint,
            Some(&sid),
            12,
            "core.resume_torrent",
            json!([[expected_hash]]),
        )
        .await?;
        Ok(())
    }
    .await;
    let _ = delete_session(&http, &endpoint, &sid).await;
    res
}

pub async fn scoped_rollback_attempt(
    req: &super::ScopedHandoffRequest,
    receipt: &super::ScopedHandoffReceipt,
) -> Result<()> {
    if !receipt.created_by_attempt || !receipt.instance.eq_ignore_ascii_case(&req.instance) {
        return Err(monarr_core::MonarrError::Policy(
            "deluge rollback refused: attempt not owned".into(),
        ));
    }
    let (endpoint, http) = super::validate_scoped_request_common(super::Provider::Deluge, req)?;
    let expected_hash = normalize_infohash(&req.job_id)?;
    let sid = open_scoped_session(&http, &endpoint, req).await?;
    let res = async {
        let _ = verify_selected_single_match(&http, &endpoint, &sid, req, &expected_hash, false)
            .await?;
        let _ = rpc_call(
            &http,
            &endpoint,
            Some(&sid),
            13,
            "core.remove_torrent",
            json!([expected_hash, false]),
        )
        .await?;
        Ok(())
    }
    .await;
    let _ = delete_session(&http, &endpoint, &sid).await;
    res
}

async fn open_scoped_session(
    http: &Client,
    endpoint: &Url,
    req: &super::ScopedHandoffRequest,
) -> Result<String> {
    if req.secret.is_empty() || req.secret.expose_secret().chars().any(char::is_control) {
        return Err(held());
    }
    let (login_res, maybe_sid) = rpc_call(
        http,
        endpoint,
        None,
        1,
        "auth.login",
        json!([req.secret.expose_secret()]),
    )
    .await?;
    if login_res.as_bool() != Some(true) {
        return Err(held());
    }
    let sid = maybe_sid.ok_or_else(held)?;
    let (connected, _) =
        rpc_call(http, endpoint, Some(&sid), 2, "web.connected", json!([])).await?;
    if connected.as_bool() != Some(true) {
        let _ = delete_session(http, endpoint, &sid).await;
        return Err(held());
    }
    Ok(sid)
}

async fn recover_selected_paused(
    http: &Client,
    endpoint: &Url,
    sid: &str,
    req: &super::ScopedHandoffRequest,
    expected_hash: &str,
) -> Result<super::ScopedHandoffReceipt> {
    verify_selected_single_match(http, endpoint, sid, req, expected_hash, true).await
}

async fn verify_selected_single_match(
    http: &Client,
    endpoint: &Url,
    sid: &str,
    req: &super::ScopedHandoffRequest,
    expected_hash: &str,
    created: bool,
) -> Result<super::ScopedHandoffReceipt> {
    let expected_label = format!("{}:{}", req.instance, req.marker);
    let (all_map, _) = rpc_call(
        http,
        endpoint,
        Some(sid),
        4,
        "core.get_torrents_status",
        json!([
            {},
            [
                "hash",
                "paused",
                "state",
                "files",
                "file_priorities",
                "label"
            ]
        ]),
    )
    .await?;
    let Some(obj) = all_map.as_object() else {
        return Err(held());
    };
    let mut matches = Vec::new();
    for (_k, val) in obj {
        let label_matches = val
            .get("label")
            .and_then(Value::as_str)
            .is_some_and(|l| l == expected_label);
        let hash_matches = val
            .get("hash")
            .and_then(Value::as_str)
            .and_then(|h| normalize_infohash(h).ok())
            .is_some_and(|h| h == expected_hash);
        if label_matches || hash_matches {
            matches.push(val);
        }
    }
    if matches.len() != 1 {
        return Err(monarr_core::MonarrError::Policy(
            "deluge ambiguous or missing torrent match; leaving untouched".into(),
        ));
    }
    let row = matches[0];
    if row.get("label").and_then(Value::as_str) != Some(expected_label.as_str()) {
        return Err(monarr_core::MonarrError::Policy(
            "deluge torrent belongs to another instance or marker; leaving untouched".into(),
        ));
    }
    let obs = parse_torrent_status(endpoint, expected_hash, row)?;
    if obs.state != State::Paused {
        return Err(monarr_core::MonarrError::Policy(
            "deluge torrent not paused during readback".into(),
        ));
    }
    super::verify_scoped_slots(&req.expected_slots, &obs.files)?;
    let manifest_sha256 =
        super::scoped_manifest_digest("deluge.transfer", &req.instance, &obs.identity, &obs.files);
    Ok(super::ScopedHandoffReceipt {
        workflow_key: "deluge.transfer",
        instance: req.instance.clone(),
        identity: obs.identity,
        paused: true,
        files_verified: true,
        manifest_sha256,
        created_by_attempt: created,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::State as AxumState,
        http::{HeaderMap as AxumHeaderMap, StatusCode},
        response::{IntoResponse, Response},
        routing::post,
        Json, Router,
    };
    use monarr_core::SecretString;
    use std::sync::{Arc, Mutex};

    const HASH: &str = "0123456789abcdef0123456789abcdef01234567";
    const WRONG_HASH: &str = "fedcba9876543210fedcba9876543210fedcba98";

    #[derive(Clone)]
    struct MockBehavior {
        login_ok: bool,
        send_cookie: bool,
        redirect_login: bool,
        connected: bool,
        delete_session_ok: bool,
        returned_hash: String,
    }

    impl Default for MockBehavior {
        fn default() -> Self {
            Self {
                login_ok: true,
                send_cookie: true,
                redirect_login: false,
                connected: true,
                delete_session_ok: true,
                returned_hash: HASH.to_string(),
            }
        }
    }

    #[derive(Default)]
    struct MockState {
        behavior: MockBehavior,
        methods: Vec<String>,
        session_seq: u64,
    }

    async fn deluge_rpc(
        AxumState(state): AxumState<Arc<Mutex<MockState>>>,
        headers: AxumHeaderMap,
        Json(req): Json<Value>,
    ) -> Response {
        let mut guard = state.lock().unwrap();
        let method = req["method"].as_str().unwrap().to_string();
        let id = req["id"].as_u64().unwrap();
        guard.methods.push(method.clone());

        match method.as_str() {
            "auth.login" => {
                if guard.behavior.redirect_login {
                    return (
                        StatusCode::FOUND,
                        [(axum::http::header::LOCATION, "/other")],
                    )
                        .into_response();
                }
                assert_eq!(req["params"], json!(["deluge-secret"]));
                guard.session_seq += 1;
                let sid = format!("sess-{}", guard.session_seq);
                let mut resp_headers = AxumHeaderMap::new();
                if guard.behavior.send_cookie {
                    resp_headers.insert(
                        axum::http::header::SET_COOKIE,
                        format!("_session_id={sid}; HttpOnly; Path=/")
                            .parse()
                            .unwrap(),
                    );
                }
                (
                    StatusCode::OK,
                    resp_headers,
                    Json(json!({
                        "id": id,
                        "result": guard.behavior.login_ok,
                        "error": null
                    })),
                )
                    .into_response()
            }
            "web.connected" => {
                let expected_cookie = format!("_session_id=sess-{}", guard.session_seq);
                assert_eq!(
                    headers
                        .get(axum::http::header::COOKIE)
                        .and_then(|v| v.to_str().ok()),
                    Some(expected_cookie.as_str())
                );
                Json(json!({
                    "id": id,
                    "result": guard.behavior.connected,
                    "error": null
                }))
                .into_response()
            }
            "core.get_torrent_status" => {
                let expected_cookie = format!("_session_id=sess-{}", guard.session_seq);
                assert_eq!(
                    headers
                        .get(axum::http::header::COOKIE)
                        .and_then(|v| v.to_str().ok()),
                    Some(expected_cookie.as_str())
                );
                assert_eq!(
                    req["params"],
                    json!([
                        HASH,
                        ["hash", "paused", "state", "files", "file_priorities"],
                        false
                    ])
                );
                Json(json!({
                    "id": id,
                    "result": {
                        "hash": guard.behavior.returned_hash,
                        "paused": true,
                        "state": "Paused",
                        "files": [
                            {"index": 0, "path": "Film/Title.mkv", "size": 5000, "offset": 0},
                            {"index": 1, "path": "Film/extra.srt", "size": 300, "offset": 5000}
                        ],
                        "file_priorities": [4, 0]
                    },
                    "error": null
                }))
                .into_response()
            }
            "auth.delete_session" => {
                let expected_cookie = format!("_session_id=sess-{}", guard.session_seq);
                assert_eq!(
                    headers
                        .get(axum::http::header::COOKIE)
                        .and_then(|v| v.to_str().ok()),
                    Some(expected_cookie.as_str())
                );
                assert_eq!(req["params"], json!([]));
                Json(json!({
                    "id": id,
                    "result": guard.behavior.delete_session_ok,
                    "error": null
                }))
                .into_response()
            }
            other => panic!("unexpected Deluge RPC method: {other}"),
        }
    }

    async fn spawn_mock(behavior: MockBehavior) -> (Url, Arc<Mutex<MockState>>) {
        let state = Arc::new(Mutex::new(MockState {
            behavior,
            ..Default::default()
        }));
        let app = Router::new()
            .route("/json", post(deluge_rpc))
            .with_state(Arc::clone(&state));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let url = Url::parse(&format!("http://{addr}/json")).unwrap();
        (url, state)
    }

    fn test_client() -> Client {
        Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .unwrap()
    }

    fn test_target(endpoint: &Url) -> Target {
        Target {
            provider: "deluge".to_string(),
            instance: "default".to_string(),
            endpoint: endpoint.to_string(),
            job_id: HASH.to_string(),
            secret: SecretString::new("deluge-secret"),
            account: None,
            peer: None,
            expected_manifest_sha256: None,
        }
    }

    #[tokio::test]
    async fn deluge_paused_manifest_proof_and_wrong_hash_rejected() {
        let (endpoint, state) = spawn_mock(MockBehavior::default()).await;
        let http = test_client();
        let target = test_target(&endpoint);

        let first = inspect(&http, &endpoint, &target).await.unwrap();
        let second = inspect(&http, &endpoint, &target).await.unwrap();
        assert_eq!(first.state, State::Paused);
        assert_eq!(first.identity, second.identity);
        assert!(first.identity.contains(HASH));
        assert!(first.identity.contains(endpoint.as_str()));
        assert_eq!(first.files.len(), 2);
        assert_eq!(first.files[0].path, "Film/Title.mkv");
        assert_eq!(first.files[0].bytes, 5000);
        assert!(first.files[0].selected);
        assert_eq!(first.files[1].path, "Film/extra.srt");
        assert_eq!(first.files[1].bytes, 300);
        assert!(!first.files[1].selected);
        assert_eq!(first.files.len(), second.files.len());

        {
            let mut guard = state.lock().unwrap();
            assert!(!guard.methods.iter().any(|m| m == "web.connect"));
            assert_eq!(
                guard.methods,
                vec![
                    "auth.login",
                    "web.connected",
                    "core.get_torrent_status",
                    "auth.delete_session",
                    "auth.login",
                    "web.connected",
                    "core.get_torrent_status",
                    "auth.delete_session",
                ]
            );
            guard.behavior.returned_hash = WRONG_HASH.to_string();
        }
        assert!(inspect(&http, &endpoint, &target).await.is_err());
        assert_eq!(
            state.lock().unwrap().methods,
            vec![
                "auth.login",
                "web.connected",
                "core.get_torrent_status",
                "auth.delete_session",
                "auth.login",
                "web.connected",
                "core.get_torrent_status",
                "auth.delete_session",
                "auth.login",
                "web.connected",
                "core.get_torrent_status",
                "auth.delete_session",
            ]
        );
    }

    #[tokio::test]
    async fn deluge_disconnected_and_disabled_rejected() {
        let http = test_client();

        let (endpoint, state) = spawn_mock(MockBehavior {
            connected: false,
            ..Default::default()
        })
        .await;
        let target = test_target(&endpoint);
        assert!(inspect(&http, &endpoint, &target).await.is_err());
        assert_eq!(
            state.lock().unwrap().methods,
            vec![
                "auth.login".to_string(),
                "web.connected".to_string(),
                "auth.delete_session".to_string(),
            ]
        );

        let (endpoint, state) = spawn_mock(MockBehavior {
            login_ok: false,
            ..Default::default()
        })
        .await;
        let target = test_target(&endpoint);
        assert!(inspect(&http, &endpoint, &target).await.is_err());
        assert_eq!(
            state.lock().unwrap().methods,
            vec!["auth.login".to_string()]
        );

        let (endpoint, state) = spawn_mock(MockBehavior {
            send_cookie: false,
            ..Default::default()
        })
        .await;
        let target = test_target(&endpoint);
        assert!(inspect(&http, &endpoint, &target).await.is_err());
        assert_eq!(
            state.lock().unwrap().methods,
            vec!["auth.login".to_string()]
        );

        let (endpoint, state) = spawn_mock(MockBehavior {
            redirect_login: true,
            ..Default::default()
        })
        .await;
        let target = test_target(&endpoint);
        assert!(inspect(&http, &endpoint, &target).await.is_err());
        assert_eq!(
            state.lock().unwrap().methods,
            vec!["auth.login".to_string()]
        );
    }

    #[tokio::test]
    async fn deluge_cleanup_denied_returns_held() {
        let http = test_client();
        let (endpoint, state) = spawn_mock(MockBehavior {
            delete_session_ok: false,
            ..Default::default()
        })
        .await;
        let target = test_target(&endpoint);

        assert!(inspect(&http, &endpoint, &target).await.is_err());
        assert_eq!(
            state.lock().unwrap().methods,
            vec![
                "auth.login".to_string(),
                "web.connected".to_string(),
                "core.get_torrent_status".to_string(),
                "auth.delete_session".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn deluge_rejects_account_peer_and_invalid_hash() {
        let http = test_client();
        let endpoint = Url::parse("http://127.0.0.1:8112/json").unwrap();

        let mut with_account = test_target(&endpoint);
        with_account.account = Some("admin".to_string());
        assert!(inspect(&http, &endpoint, &with_account).await.is_err());

        let mut with_peer = test_target(&endpoint);
        with_peer.peer = Some("peer1".to_string());
        assert!(inspect(&http, &endpoint, &with_peer).await.is_err());

        let mut bad_hash = test_target(&endpoint);
        bad_hash.job_id = "not-a-40-hex-hash".to_string();
        assert!(inspect(&http, &endpoint, &bad_hash).await.is_err());
    }

    #[test]
    fn deluge_rejects_contradictory_paused_state_and_invalid_priority() {
        let endpoint = Url::parse("http://127.0.0.1:8112/json").unwrap();
        assert_eq!(map_state(true, "Paused").unwrap(), State::Paused);
        assert_eq!(map_state(true, "Error").unwrap(), State::Failed);
        assert!(map_state(true, "Downloading").is_err());
        assert!(map_state(true, "Seeding").is_err());
        assert!(map_state(true, "Unknown").is_err());
        assert!(map_state(false, "Paused").is_err());

        let bad_prio = json!({
            "hash": HASH,
            "paused": true,
            "state": "Paused",
            "files": [{"index": 0, "path": "Film/Title.mkv", "size": 5000}],
            "file_priorities": [99]
        });
        assert!(parse_torrent_status(&endpoint, HASH, &bad_prio).is_err());
    }

    #[tokio::test]
    async fn deluge_scoped_contract_recovers_lost_response_resumes_selected_only_and_freezes_ambiguous(
    ) {
        use axum::{
            extract::State,
            http::HeaderMap,
            response::{IntoResponse, Response},
            routing::post,
            Json,
        };
        use std::sync::{Arc, Mutex};

        struct DelugeMock {
            ambiguous: bool,
            drop_add_reply: bool,
            paused: bool,
            removed: bool,
            present: bool,
            resumed_hashes: Vec<String>,
        }

        let st = Arc::new(Mutex::new(DelugeMock {
            ambiguous: false,
            drop_add_reply: true,
            paused: true,
            removed: false,
            present: false,
            resumed_hashes: Vec::new(),
        }));

        async fn handler(
            State(st): State<Arc<Mutex<DelugeMock>>>,
            Json(req): Json<Value>,
        ) -> Response {
            let mut g = st.lock().unwrap();
            let id = req["id"].as_u64().unwrap();
            let method = req["method"].as_str().unwrap();
            match method {
                "auth.login" => {
                    let mut h = HeaderMap::new();
                    h.insert(SET_COOKIE, "_session_id=dl-scoped; Path=/".parse().unwrap());
                    (
                        axum::http::StatusCode::OK,
                        h,
                        Json(json!({"id": id, "result": true, "error": null})),
                    )
                        .into_response()
                }
                "web.connected" | "auth.delete_session" => {
                    Json(json!({"id": id, "result": true, "error": null})).into_response()
                }
                "core.add_torrent_magnet" | "core.add_torrent_file" => {
                    g.present = true;
                    g.paused = true;
                    if g.drop_add_reply {
                        return (axum::http::StatusCode::BAD_GATEWAY, "lost").into_response();
                    }
                    Json(json!({"id": id, "result": HASH, "error": null})).into_response()
                }
                "core.get_torrents_status" => {
                    let mut map = serde_json::Map::new();
                    if g.present && !g.removed {
                        map.insert(
                            HASH.into(),
                            json!({
                                "hash": HASH,
                                "paused": g.paused,
                                "state": if g.paused { "Paused" } else { "Seeding" },
                                "label": "deluge-selected:marker-1",
                                "files": [
                                    {"index": 0, "path": "Show/ep01.mkv", "size": 4096},
                                    {"index": 1, "path": "Show/sample.mkv", "size": 256}
                                ],
                                "file_priorities": [4, 0]
                            }),
                        );
                        if g.ambiguous {
                            map.insert(
                                "ffffffffffffffffffffffffffffffffffffffff".into(),
                                json!({
                                    "hash": "ffffffffffffffffffffffffffffffffffffffff",
                                    "paused": true,
                                    "state": "Paused",
                                    "label": "deluge-selected:marker-1",
                                    "files": [{"index": 0, "path": "Show/ep01.mkv", "size": 4096}],
                                    "file_priorities": [4]
                                }),
                            );
                        }
                    }
                    Json(json!({"id": id, "result": map, "error": null})).into_response()
                }
                "core.get_torrent_status" => Json(json!({
                    "id": id,
                    "result": {
                        "hash": HASH,
                        "paused": g.paused,
                        "state": if g.paused { "Paused" } else { "Seeding" },
                        "label": "deluge-selected:marker-1",
                        "files": [
                            {"index": 0, "path": "Show/ep01.mkv", "size": 4096},
                            {"index": 1, "path": "Show/sample.mkv", "size": 256}
                        ],
                        "file_priorities": [4, 0]
                    },
                    "error": null
                }))
                .into_response(),
                "core.resume_torrent" => {
                    if let Some(arr) = req["params"][0].as_array() {
                        for h in arr {
                            g.resumed_hashes.push(h.as_str().unwrap().into());
                        }
                    }
                    g.paused = false;
                    Json(json!({"id": id, "result": null, "error": null})).into_response()
                }
                "core.remove_torrent" => {
                    g.removed = true;
                    Json(json!({"id": id, "result": true, "error": null})).into_response()
                }
                other => panic!("unexpected deluge call: {other}"),
            }
        }

        let app = Router::new()
            .route("/json", post(handler))
            .with_state(Arc::clone(&st));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let req = super::super::ScopedHandoffRequest {
            instance: "deluge-selected".into(),
            endpoint: format!("http://{addr}/json"),
            secret: monarr_core::SecretString::new("pw"),
            account: None,
            job_id: HASH.into(),
            marker: "marker-1".into(),
            save_dir: "/downloads".into(),
            payload_uri_or_hex: format!("magnet:?xt=urn:btih:{HASH}"),
            expected_slots: vec![
                super::super::ScopedManifestSlot {
                    path: "Show/ep01.mkv".into(),
                    bytes: 4096,
                    selected: true,
                },
                super::super::ScopedManifestSlot {
                    path: "Show/sample.mkv".into(),
                    bytes: 256,
                    selected: false,
                },
            ],
        };

        // 1. Paused submit with dropped HTTP response recovers via selected instance probe!
        let rec = scoped_submit_paused_and_verify(&req).await.unwrap();
        assert!(rec.paused && rec.files_verified && rec.created_by_attempt);

        // 2. Ambiguous multi-match freezes without resuming or touching either torrent!
        st.lock().unwrap().ambiguous = true;
        assert!(scoped_resume_selected(&req, &rec).await.is_err());
        assert!(st.lock().unwrap().resumed_hashes.is_empty());

        // 3. Disambiguated single match on selected instance resumes only target hash!
        st.lock().unwrap().ambiguous = false;
        scoped_resume_selected(&req, &rec).await.unwrap();
        assert_eq!(st.lock().unwrap().resumed_hashes, vec![HASH.to_string()]);
    }
}
