use monarr_core::{MonarrError, Result};
use serde::Deserialize;
use std::collections::HashSet;

const SLSKD_HEADER_API_KEY: &str = "X-API-Key";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SlskdTransfer {
    id: String,
    username: String,
    direction: String,
    filename: String,
    size: u64,
    bytes_transferred: u64,
    state: String,
}

pub(super) async fn inspect(
    http: &reqwest::Client,
    endpoint: &url::Url,
    target: &super::Target,
) -> Result<super::Observation> {
    if target.account.is_some() {
        return Err(super::held());
    }

    let peer = validate_peer(target.peer.as_deref())?;
    let job_id = validate_canonical_uuid(&target.job_id)?;
    let api_key = target.secret.expose_secret();
    if api_key.is_empty() {
        return Err(super::held());
    }
    let api_key_header =
        reqwest::header::HeaderValue::from_str(api_key).map_err(|_| super::held())?;

    let url = build_download_url(endpoint, peer, job_id)?;

    let response = http
        .get(url)
        .header(SLSKD_HEADER_API_KEY, api_key_header)
        .send()
        .await
        .map_err(|_| super::held())?;

    let bytes = super::body(response).await?;
    let transfer: SlskdTransfer = serde_json::from_slice(&bytes).map_err(|_| super::held())?;

    if transfer.username != peer || transfer.id != job_id || transfer.direction != "Download" {
        return Err(super::held());
    }

    if transfer.bytes_transferred > transfer.size {
        return Err(super::held());
    }

    let path = normalize_remote_path(&transfer.filename)?;
    let state = parse_transfer_state(&transfer.state, transfer.size, transfer.bytes_transferred)?;

    Ok(super::Observation {
        identity: format!("slskd:{}:{peer}:{job_id}", peer.len()),
        state,
        files: vec![super::Part {
            path,
            bytes: transfer.size,
            selected: true,
        }],
    })
}

fn validate_peer(peer: Option<&str>) -> Result<&str> {
    let peer = peer.ok_or_else(super::held)?;
    if peer.is_empty()
        || peer.trim() != peer
        || peer == "."
        || peer == ".."
        || peer.chars().any(char::is_control)
    {
        return Err(super::held());
    }
    Ok(peer)
}

fn validate_canonical_uuid(raw: &str) -> Result<&str> {
    let bytes = raw.as_bytes();
    if bytes.len() != 36 {
        return Err(super::held());
    }
    for (idx, &b) in bytes.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return Err(super::held());
            }
        } else if !matches!(b, b'0'..=b'9' | b'a'..=b'f') {
            return Err(super::held());
        }
    }
    Ok(raw)
}

fn build_download_url(endpoint: &url::Url, peer: &str, job_id: &str) -> Result<url::Url> {
    if endpoint.cannot_be_a_base()
        || !endpoint.path().ends_with("/api/v0")
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
    {
        return Err(super::held());
    }
    let mut url = endpoint.clone();
    url.path_segments_mut().map_err(|_| super::held())?.extend([
        "transfers",
        "downloads",
        peer,
        job_id,
    ]);
    Ok(url)
}

fn normalize_remote_path(raw: &str) -> Result<String> {
    if raw.is_empty() || raw.trim().is_empty() || raw.chars().any(char::is_control) {
        return Err(super::held());
    }
    let normalized = raw.replace('\\', "/");
    let trimmed = normalized.trim_start_matches('/');
    if trimmed.is_empty() {
        return Err(super::held());
    }
    let mut segments = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(super::held());
        }
        segments.push(seg);
    }
    Ok(segments.join("/"))
}

fn parse_transfer_state(raw: &str, size: u64, bytes_transferred: u64) -> Result<super::State> {
    let mut flags = HashSet::new();
    for part in raw.split(',') {
        let flag = part.trim();
        if flag.is_empty() || !flags.insert(flag) {
            return Err(super::held());
        }
    }
    if flags.is_empty() {
        return Err(super::held());
    }

    let mut primary: Option<&str> = None;
    let mut outcome: Option<&str> = None;
    let mut location: Option<&str> = None;

    for &flag in &flags {
        match flag {
            "Requested" | "Queued" | "Initializing" | "InProgress" | "Completed" => {
                if primary.replace(flag).is_some() {
                    return Err(super::held());
                }
            }
            "Succeeded" | "Cancelled" | "TimedOut" | "Errored" | "Rejected" | "Aborted" => {
                if outcome.replace(flag).is_some() {
                    return Err(super::held());
                }
            }
            "Locally" | "Remotely" => {
                if location.replace(flag).is_some() {
                    return Err(super::held());
                }
            }
            _ => return Err(super::held()),
        }
    }

    let primary = primary.ok_or_else(super::held)?;
    match primary {
        "Requested" | "Queued" => {
            if outcome.is_some() {
                return Err(super::held());
            }
            Ok(super::State::Queued)
        }
        "Initializing" | "InProgress" => {
            if outcome.is_some() {
                return Err(super::held());
            }
            Ok(super::State::Active)
        }
        "Completed" => match outcome {
            Some("Succeeded") => {
                if location.is_some() || bytes_transferred != size {
                    return Err(super::held());
                }
                Ok(super::State::Complete)
            }
            Some("Cancelled" | "Aborted") => Ok(super::State::Stopped),
            Some("TimedOut" | "Errored" | "Rejected") => Ok(super::State::Failed),
            _ => Err(super::held()),
        },
        _ => Err(super::held()),
    }
}

// Keep MonarrError import used if needed only by Result; suppress unused warning cleanly.
const _: fn() -> MonarrError = super::held;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::{Path as AxumPath, State},
        http::{HeaderMap, StatusCode},
        response::{IntoResponse, Response},
        routing::get,
        Json, Router,
    };
    use monarr_core::SecretString;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    const JOB_A: &str = "11111111-2222-3333-4444-555555555555";
    const JOB_B: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    const API_KEY: &str = "slskd-test-secret";

    #[derive(Clone)]
    struct MockReply {
        status: StatusCode,
        body: Value,
    }

    struct MockServerState {
        expected_key: String,
        requests: Vec<(String, String)>,
        reply: MockReply,
    }

    async fn handle_download(
        State(state): State<Arc<Mutex<MockServerState>>>,
        AxumPath((username, id)): AxumPath<(String, String)>,
        headers: HeaderMap,
    ) -> Response {
        let mut guard = state.lock().unwrap();
        let key = headers
            .get(SLSKD_HEADER_API_KEY)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(key, guard.expected_key);
        guard.requests.push((username, id));
        let reply = guard.reply.clone();
        (reply.status, Json(reply.body)).into_response()
    }

    async fn spawn_mock(reply: MockReply) -> (url::Url, Arc<Mutex<MockServerState>>) {
        let state = Arc::new(Mutex::new(MockServerState {
            expected_key: API_KEY.to_string(),
            requests: Vec::new(),
            reply,
        }));
        let app = Router::new()
            .route(
                "/api/v0/transfers/downloads/{username}/{id}",
                get(handle_download),
            )
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let endpoint = url::Url::parse(&format!("http://{addr}/api/v0")).unwrap();
        (endpoint, state)
    }

    fn make_target(endpoint: &url::Url, peer: Option<&str>, job_id: &str) -> super::super::Target {
        super::super::Target {
            provider: "slskd".to_string(),
            instance: "slskd-main".to_string(),
            endpoint: endpoint.to_string(),
            job_id: job_id.to_string(),
            secret: SecretString::new(API_KEY),
            account: None,
            peer: peer.map(ToString::to_string),
            expected_manifest_sha256: None,
        }
    }

    fn transfer_json(
        username: &str,
        id: &str,
        state: &str,
        size: u64,
        bytes_transferred: u64,
    ) -> Value {
        json!({
            "id": id,
            "username": username,
            "direction": "Download",
            "filename": "@@peer\\Music\\Artist\\01 Track.flac",
            "size": size,
            "bytesTransferred": bytes_transferred,
            "state": state,
        })
    }

    #[tokio::test]
    async fn slskd_rejects_cross_user_reply() {
        let (endpoint, _state) = spawn_mock(MockReply {
            status: StatusCode::OK,
            body: transfer_json("bob", JOB_A, "Completed, Succeeded", 4096, 4096),
        })
        .await;
        let http = reqwest::Client::new();
        let target = make_target(&endpoint, Some("alice"), JOB_A);
        assert!(inspect(&http, &endpoint, &target).await.is_err());
    }

    #[tokio::test]
    async fn slskd_rejects_wrong_job_reply() {
        let (endpoint, _state) = spawn_mock(MockReply {
            status: StatusCode::OK,
            body: transfer_json("alice", JOB_B, "Completed, Succeeded", 4096, 4096),
        })
        .await;
        let http = reqwest::Client::new();
        let target = make_target(&endpoint, Some("alice"), JOB_A);
        assert!(inspect(&http, &endpoint, &target).await.is_err());
    }

    #[tokio::test]
    async fn slskd_rejects_truncated_completed_transfer() {
        let (endpoint, _state) = spawn_mock(MockReply {
            status: StatusCode::OK,
            body: transfer_json("alice", JOB_A, "Completed, Succeeded", 4096, 4095),
        })
        .await;
        let http = reqwest::Client::new();
        let target = make_target(&endpoint, Some("alice"), JOB_A);
        assert!(inspect(&http, &endpoint, &target).await.is_err());
    }

    #[tokio::test]
    async fn slskd_maps_mixed_states_and_holds_conflicting_ones() {
        let http = reqwest::Client::new();

        let valid_cases = [
            ("Queued, Remotely", 4096, 0, super::super::State::Queued),
            ("InProgress", 4096, 1024, super::super::State::Active),
            (
                "Completed, Cancelled",
                4096,
                1024,
                super::super::State::Stopped,
            ),
            (
                "Completed, Errored",
                4096,
                1024,
                super::super::State::Failed,
            ),
            (
                "Completed, Succeeded",
                4096,
                4096,
                super::super::State::Complete,
            ),
        ];

        for (raw_state, size, transferred, expected) in valid_cases {
            let (endpoint, _state) = spawn_mock(MockReply {
                status: StatusCode::OK,
                body: transfer_json("alice", JOB_A, raw_state, size, transferred),
            })
            .await;
            let target = make_target(&endpoint, Some("alice"), JOB_A);
            let obs = inspect(&http, &endpoint, &target).await.unwrap();
            assert_eq!(obs.state, expected, "raw_state={raw_state}");
        }

        let invalid_cases = [
            "Completed",
            "InProgress, Completed",
            "Completed, Succeeded, Errored",
            "Queued, Succeeded",
            "UnknownFlag",
        ];

        for raw_state in invalid_cases {
            let (endpoint, _state) = spawn_mock(MockReply {
                status: StatusCode::OK,
                body: transfer_json("alice", JOB_A, raw_state, 4096, 4096),
            })
            .await;
            let target = make_target(&endpoint, Some("alice"), JOB_A);
            assert!(
                inspect(&http, &endpoint, &target).await.is_err(),
                "expected hold for {raw_state}"
            );
        }
    }

    #[tokio::test]
    async fn slskd_repeated_inspect_is_stable_and_encodes_peer() {
        let (endpoint, state) = spawn_mock(MockReply {
            status: StatusCode::OK,
            body: transfer_json("alice smith", JOB_A, "Completed, Succeeded", 8192, 8192),
        })
        .await;
        let http = reqwest::Client::new();
        let target = make_target(&endpoint, Some("alice smith"), JOB_A);

        let first = inspect(&http, &endpoint, &target).await.unwrap();
        let second = inspect(&http, &endpoint, &target).await.unwrap();

        assert_eq!(first.identity, second.identity);
        assert_eq!(first.state, super::super::State::Complete);
        assert_eq!(first.state, second.state);
        assert_eq!(first.files.len(), 1);
        assert_eq!(first.files[0].path, "@@peer/Music/Artist/01 Track.flac");
        assert_eq!(first.files[0].bytes, 8192);
        assert!(first.files[0].selected);
        assert_eq!(first.files[0].path, second.files[0].path);
        assert_eq!(first.files[0].bytes, second.files[0].bytes);
        assert_eq!(first.files[0].selected, second.files[0].selected);

        let guard = state.lock().unwrap();
        assert_eq!(guard.requests.len(), 2);
        assert_eq!(
            guard.requests[0],
            ("alice smith".to_string(), JOB_A.to_string())
        );
    }

    #[tokio::test]
    async fn slskd_rejects_account_non_uuid_and_non_download() {
        let (endpoint, state) = spawn_mock(MockReply {
            status: StatusCode::OK,
            body: json!({
                "id": JOB_A,
                "username": "alice",
                "direction": "Upload",
                "filename": "01.flac",
                "size": 100,
                "bytesTransferred": 100,
                "state": "Completed, Succeeded",
            }),
        })
        .await;
        let http = reqwest::Client::new();

        let mut with_account = make_target(&endpoint, Some("alice"), JOB_A);
        with_account.account = Some("user".to_string());
        assert!(inspect(&http, &endpoint, &with_account).await.is_err());

        let bad_uuid = make_target(&endpoint, Some("alice"), "not-a-uuid");
        assert!(inspect(&http, &endpoint, &bad_uuid).await.is_err());

        // Neither of the above should have hit the server.
        assert_eq!(state.lock().unwrap().requests.len(), 0);

        let wrong_dir = make_target(&endpoint, Some("alice"), JOB_A);
        assert!(inspect(&http, &endpoint, &wrong_dir).await.is_err());
        assert_eq!(state.lock().unwrap().requests.len(), 1);
    }
}
