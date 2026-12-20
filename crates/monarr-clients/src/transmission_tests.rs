use super::*;
use axum::{
    extract::State,
    http::HeaderMap,
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use serde_json::{json, Value};
use std::sync::Mutex;

const HASH: &str = "aaabbbcccddeeefff00011122233344455566677";

#[derive(Default)]
struct Log {
    current: bool,
    account: String,
    empty: bool,
    renewed: bool,
    requests: Vec<Value>,
    labels: Vec<String>,
    enabled: bool,
    ignore: bool,
    incomplete: bool,
}

async fn rpc(
    State(log): State<Arc<Mutex<Log>>>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Response {
    let mut db = log.lock().unwrap();
    let modern = db.current;
    let method = request["method"].as_str().unwrap();
    if !db.account.is_empty() {
        let token = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            format!("{}:fixture-{}", db.account, db.account),
        );
        assert!(headers["authorization"] == format!("Basic {token}"));
    }
    let sid = headers
        .get("X-Transmission-Session-Id")
        .and_then(|v| v.to_str().ok());
    let session = |renewed| if renewed { "renewed" } else { "first" };
    if let Some(sid) = sid {
        assert_eq!(sid, format!("{}{}", db.account, session(db.renewed)));
    }
    if sid.is_none() || (matches!(method, "torrent-verify" | "torrent_verify") && !db.renewed) {
        db.renewed = sid.is_some();
        let mut headers = HeaderMap::new();
        headers.insert(
            "X-Transmission-Session-Id",
            format!("{}{}", db.account, session(db.renewed))
                .parse()
                .unwrap(),
        );
        if modern {
            headers.insert("X-Transmission-Rpc-Version", "6.0.1".parse().unwrap());
        }
        return (StatusCode::CONFLICT, headers).into_response();
    }
    db.requests.push(request.clone());
    let args = if modern {
        assert_eq!(request["jsonrpc"], "2.0");
        assert!(request.get("arguments").is_none());
        assert!(request["id"].is_u64());
        assert!(!method.contains('-'));
        &request["params"]
    } else {
        assert!(request.get("jsonrpc").is_none());
        assert!(!method.contains('_'));
        &request["arguments"]
    };
    let id = request["id"].clone();
    let result = match method {
        "session_get" => json!({"version":"4.1.1","rpc_version_semver":"6.0.1","rpc_version":19}),
        "session-get" => json!({"version":"4.0.6","rpc-version":17}),
        "torrent_get" | "torrent-get" if db.empty => json!({"torrents":[]}),
        "torrent_get" | "torrent-get" => {
            let fields = args["fields"].as_array().unwrap();
            assert!(fields.contains(&json!(if modern { "hash_string" } else { "hashString" })));
            if fields.contains(&json!("files")) {
                assert_eq!(args["ids"], json!([HASH]));
                assert!(fields.contains(&json!(if modern { "file_stats" } else { "fileStats" })));
            }
            let complete = if db.incomplete { 4 } else { 5 };
            if modern {
                json!({"torrents":[{"hash_string":HASH,"name":"Film","status":0,"download_dir":"/downloads",
                    "added_date":1234,"error":0,"labels":db.labels,"metadata_percent_complete":1.0,
                    "total_size":8,"left_until_done":0,"have_unchecked":0,"have_valid":8,
                    "percent_done":1.0,"uploaded_ever":101,"upload_ratio":1.5,"seconds_seeding":80,
                    "trackers":[{"announce":"https://tracker.example/private/announce"}],
                    "tracker_stats":[{"last_announce_result":"success"}],
                    "files":[{"name":"Film/Title.mkv","length":5,"bytes_completed":complete},
                             {"name":"Film/extra.srt","length":3,"bytes_completed":3}],
                    "file_stats":[{"bytes_completed":complete,"wanted":true,"priority":0},
                                  {"bytes_completed":3,"wanted":db.enabled,"priority":1}]}]})
            } else {
                json!({"torrents":[{"hashString":HASH,"name":"Film","status":0,"downloadDir":"/downloads",
                    "addedDate":1234,"error":0,"labels":db.labels,"metadataPercentComplete":1.0,
                    "totalSize":8,"leftUntilDone":0,"haveUnchecked":0,"haveValid":8,
                    "percentDone":1.0,"uploadedEver":101,"uploadRatio":1.5,"secondsSeeding":80,
                    "trackers":[{"announce":"https://tracker.example/private/announce"}],
                    "trackerStats":[{"lastAnnounceResult":"success"}],
                    "files":[{"name":"Film/Title.mkv","length":5,"bytesCompleted":complete},
                             {"name":"Film/extra.srt","length":3,"bytesCompleted":3}],
                    "fileStats":[{"bytesCompleted":complete,"wanted":true,"priority":0},
                                  {"bytesCompleted":3,"wanted":db.enabled,"priority":1}]}]})
            }
        }
        "torrent_set" | "torrent-set" => {
            assert_eq!(args["ids"], json!([HASH]));
            if let Some(labels) = args.get("labels") {
                if !db.ignore {
                    db.labels = serde_json::from_value(labels.clone()).unwrap();
                }
            } else if args
                .get(if modern {
                    "files_wanted"
                } else {
                    "files-wanted"
                })
                .is_some()
            {
                assert_eq!(
                    args[if modern {
                        "files_wanted"
                    } else {
                        "files-wanted"
                    }],
                    json!([1])
                );
                assert_eq!(
                    args[if modern {
                        "priority_high"
                    } else {
                        "priority-high"
                    }],
                    json!([1])
                );
                if !db.ignore {
                    db.enabled = true;
                }
            } else {
                assert_eq!(
                    args[if modern {
                        "files_unwanted"
                    } else {
                        "files-unwanted"
                    }],
                    json!([1])
                );
                if !db.ignore {
                    db.enabled = false;
                }
            }
            json!({})
        }
        "torrent_add" => {
            assert_eq!(args["download_dir"], "/Download-Dir/Show.S01");
            assert_eq!(args["filename"], format!("magnet:?xt=urn:btih:{HASH}"));
            let entry = json!({"hash_string": HASH,"name":"Film","id":4});
            match args["labels"][0].as_str().unwrap() {
                "monarr-pair" => {
                    assert!(db.empty && args["paused"] == true);
                    db.empty = false;
                    db.labels = vec!["monarr-pair".into()];
                    json!({"torrent_added":entry})
                }
                "monarr-lost" => return (StatusCode::BAD_GATEWAY, "Lost").into_response(),
                "monarr-duplicate" => json!({"torrent_duplicate":entry}),
                "monarr-stale" => {
                    return Json(json!({"jsonrpc":"2.0","id":0,"result":{"torrent_added":entry}}))
                        .into_response()
                }
                "monarr-mixed" => json!({"torrent_duplicate":entry,"torrent_added":entry}),
                "monarr-error" => return Json(
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":7,"message":"private-token"}}),
                )
                .into_response(),
                "monarr-both" => return Json(
                    json!({"jsonrpc":"2.0","id":id,"result":{"torrent_added":entry},"error":{}}),
                )
                .into_response(),
                "monarr-nocsrf" => return StatusCode::CONFLICT.into_response(),
                "monarr-wrong" => json!({"torrent_added":{"hash_string":"0".repeat(40)}}),
                _ => json!({"torrent_added":entry}),
            }
        }
        "torrent-verify" | "torrent_verify" | "torrent-reannounce" | "torrent_reannounce"
        | "torrent-stop" | "torrent_stop" | "torrent-start" | "torrent_start"
        | "torrent-remove" | "torrent_remove" => {
            assert_eq!(args["ids"], json!([HASH]));
            if method.ends_with("remove") {
                assert_eq!(
                    args[if modern {
                        "delete_local_data"
                    } else {
                        "delete-local-data"
                    }],
                    false
                );
            }
            json!({})
        }
        _ => panic!("unexpected method {method}"),
    };
    Json(if modern {
        json!({"jsonrpc":"2.0","id":id,"result":result})
    } else {
        json!({"result":"success","arguments":result})
    })
    .into_response()
}

async fn endpoint(current: bool) -> (TransmissionConfig, Arc<Mutex<Log>>) {
    let log = Arc::new(Mutex::new(Log {
        current,
        labels: vec!["monarr-job".into(), "OldLabel".into()],
        ..Default::default()
    }));
    let app = Router::new()
        .route("/rpc", post(rpc))
        .with_state(log.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (
        TransmissionConfig {
            url: format!("http://{address}/rpc"),
            username: None,
            password: None,
            read_only: false,
            path_mappings: Vec::new(),
        },
        log,
    )
}

async fn fixture(current: bool) -> (TransmissionBackend, Arc<Mutex<Log>>) {
    let (cfg, log) = endpoint(current).await;
    (TransmissionBackend::new(cfg).unwrap(), log)
}

#[tokio::test]
async fn transmission_named_instances_isolate_hash_sessions_and_writes() -> Result<()> {
    let router = TransferRouter::new(ExternalClientsConfig::default());
    let mut logs = Vec::new();
    for (id, modern) in [("archive", false), ("stage", true)] {
        let (mut cfg, log) = endpoint(modern).await;
        cfg.read_only = !modern;
        cfg.username = Some(id.into());
        cfg.password = Some(SecretString::new(format!("fixture-{id}")));
        {
            let mut db = log.lock().unwrap();
            db.account = id.into();
            db.empty = modern;
            db.enabled = modern;
        }
        let client = TransmissionBackend::new_named(id, cfg)?;
        assert_eq!(client.instance_id(), id);
        router.register_backend(Arc::new(client)).await;
        logs.push(log);
    }
    let versions = router.client_versions().await;
    assert_eq!(versions.len(), 2);
    for (id, version, read_only) in [("archive", "17", true), ("stage", "6.0.1", false)] {
        let item = versions.iter().find(|v| v.instance_id == id).unwrap();
        assert!(item.reachable);
        assert_eq!(item.read_only, read_only);
        assert_eq!(item.api_version.as_deref(), Some(version));
    }
    let request = |id: &str| AddTransferRequest {
        instance_id: Some(id.into()),
        preferred_backend: Some(TransferBackendKind::Transmission),
        tags: vec!["monarr-pair".into()],
        paused: true,
        save_path: Some(PathBuf::from("/Download-Dir/Show.S01")),
        ..AddTransferRequest::from_source(TransferSource::Magnet(format!(
            "magnet:?xt=urn:btih:{HASH}"
        )))
    };
    assert!(router.prepare_transfer(&request("absent")).await.is_err());
    // CLI-04: Named route `stage` rejects `HASH` because `archive` already holds it on the same IP.
    assert!(matches!(
        router.add_bound_transfer(request("stage")).await,
        Err(TransferSubmissionError::Rejected(MonarrError::Policy(_)))
    ));
    let stage = router.backend_for_instance("stage").await.unwrap();
    let added = stage.add_bound_transfer(request("stage")).await.unwrap();
    assert_eq!(added.instance_id, "stage");
    assert_eq!(added.info_hash, HASH);
    assert_eq!(added.state, TransferState::Paused);
    assert!(router.prepare_transfer(&request("stage")).await.is_err());

    // The same hash exists on both peers, with different labels and slot selections.
    let mut rows = router.list_transfers().await?;
    assert_eq!(rows.len(), 2);
    router.hydrate_transfers(&mut rows).await?;
    for (id, marker, priority) in [
        ("archive", "monarr-job", TransferFilePriority::DoNotDownload),
        ("stage", "monarr-pair", TransferFilePriority::High),
    ] {
        let row = rows.iter().find(|r| r.instance_id == id).unwrap();
        assert_eq!(row.info_hash, HASH);
        assert_eq!(row.backend, TransferBackendKind::Transmission);
        assert_eq!(row.tags[0], marker);
        assert_eq!(row.files[1].priority, priority);
    }
    assert!(matches!(
        router
            .control_transfer(HASH, TransferAction::Pause, DeletePolicy::TorrentOnly)
            .await,
        Err(MonarrError::Policy(_))
    ));
    let archive = router.backend_for_instance("archive").await.unwrap();
    let stage = router.backend_for_instance("STAGE").await.unwrap();
    assert!(matches!(
        archive
            .control_transfer(HASH, TransferAction::Recheck, DeletePolicy::TorrentOnly)
            .await,
        Err(MonarrError::Policy(_))
    ));
    stage
        .control_transfer(HASH, TransferAction::Recheck, DeletePolicy::TorrentOnly)
        .await?;
    // Re-poll both peers after only the modern session rotated.
    for backend in [archive, stage] {
        let item = backend.inspect_transfer(HASH).await?.info;
        assert_eq!(item.instance_id, backend.instance_id());
    }
    let archive = logs[0].lock().unwrap();
    assert!(!archive.renewed);
    assert!(archive
        .requests
        .iter()
        .all(|r| matches!(r["method"].as_str(), Some("session-get" | "torrent-get"))));
    let stage = logs[1].lock().unwrap();
    assert!(stage.renewed);
    let writes: Vec<_> = stage
        .requests
        .iter()
        .map(|r| r["method"].as_str().unwrap())
        .filter(|m| !matches!(*m, "session_get" | "torrent_get"))
        .collect();
    assert_eq!(writes, ["torrent_add", "torrent_verify"]);
    Ok(())
}

#[tokio::test]
async fn transmission_both_protocols_verify_slots_labels_and_session_rotation() -> Result<()> {
    for current in [false, true] {
        let (tr, log) = fixture(current).await;
        assert_eq!(tr.instance_id(), "transmission");
        let version = tr.client_version().await.unwrap();
        assert!(version.reachable);
        assert_eq!(
            version.api_version.as_deref(),
            Some(if current { "6.0.1" } else { "17" })
        );
        let t = tr.inspect_transfer(HASH).await?.info;
        assert_eq!(t.files[0].path, PathBuf::from("/downloads/Film/Title.mkv"));
        assert_eq!(t.files[1].priority, TransferFilePriority::DoNotDownload);
        assert_eq!(t.files[0].verified_bytes, 5);
        assert_eq!(t.uploaded_bytes, 101);
        assert_eq!(t.tracker_domain.as_deref(), Some("tracker.example"));
        assert_eq!(t.tracker_status.as_deref(), Some("success"));
        assert_eq!(t.state, TransferState::Paused);
        tr.set_file_priority(HASH, &[1], TransferFilePriority::High)
            .await?;
        assert_eq!(
            tr.inspect_transfer(HASH).await?.info.files[1].priority,
            TransferFilePriority::High
        );
        tr.tune_transfer(
            HASH,
            &TransferTuningPatch {
                category: Some("Show-TV".into()),
                add_tags: vec!["New-Label".into()],
                remove_tags: vec!["OldLabel".into()],
                ..Default::default()
            },
        )
        .await?;
        let t = tr.get_transfer(HASH).await?.unwrap();
        assert_eq!(t.category.as_deref(), Some("Show-TV"));
        assert_eq!(t.tags, ["monarr-job", "New-Label"]);
        let n = log.lock().unwrap().requests.len();
        for slots in [vec![], vec![1, 1]] {
            assert!(tr
                .set_file_priority(HASH, &slots, TransferFilePriority::Normal)
                .await
                .is_err());
        }
        for marker in ["monarr-job", " MonARR-job ", "label,Monarr-job"] {
            assert!(tr
                .tune_transfer(
                    HASH,
                    &TransferTuningPatch {
                        remove_tags: vec![marker.into()],
                        ..Default::default()
                    }
                )
                .await
                .is_err());
        }
        assert_eq!(log.lock().unwrap().requests.len(), n);
        log.lock().unwrap().ignore = true;
        assert!(tr
            .set_file_priority(HASH, &[1], TransferFilePriority::DoNotDownload)
            .await
            .is_err());
        log.lock().unwrap().incomplete = true;
        assert_eq!(
            tr.inspect_transfer(HASH).await?.info.state,
            TransferState::Checking
        );
        for action in [
            TransferAction::Pause,
            TransferAction::Recheck,
            TransferAction::Resume,
            TransferAction::Remove,
        ] {
            tr.control_transfer(HASH, action, DeletePolicy::TorrentOnly)
                .await?;
        }
        tr.reannounce_transfer(HASH).await?;
        assert!(log.lock().unwrap().renewed);
    }
    Ok(())
}

#[tokio::test]
async fn transmission_json_rpc_submission_confirms_only_one_correlated_result() {
    use TransferSubmissionError::{Rejected, Unknown};
    let (tr, log) = fixture(true).await;
    let request = |marker: &str| AddTransferRequest {
        instance_id: Some("transmission".into()),
        tags: vec![format!("monarr-{marker}")],
        save_path: Some(PathBuf::from("/Download-Dir/Show.S01")),
        ..AddTransferRequest::from_source(TransferSource::Magnet(format!(
            "magnet:?xt=urn:btih:{HASH}"
        )))
    };
    for marker in ["lost", "stale", "mixed", "error", "both", "nocsrf", "wrong"] {
        let reply = tr.add_bound_transfer(request(marker)).await;
        assert!(matches!(reply, Err(Unknown(_))), "{marker}");
        assert!(!format!("{reply:?}").contains("private-token"));
    }
    assert!(matches!(
        tr.add_bound_transfer(request("duplicate")).await,
        Err(Rejected(_))
    ));
    assert_eq!(
        tr.add_bound_transfer(request("ok"))
            .await
            .unwrap()
            .info_hash,
        HASH
    );
    let db = log.lock().unwrap();
    assert_eq!(db.requests.len(), 9);
    assert!(db.requests.iter().all(|req| req["method"] == "torrent_add"));
    assert_eq!(
        db.requests
            .iter()
            .map(|req| req["id"].as_u64().unwrap())
            .collect::<HashSet<_>>()
            .len(),
        9
    );
}

#[tokio::test]
async fn transmission_session_metadata_promotes_without_a_csrf_challenge() -> Result<()> {
    let app=Router::new().route("/rpc",post(|Json(body):Json<Value>|async move{
        match body["method"].as_str().unwrap() {
            "session-get"=>Json(json!({"result":"success","arguments":{"version":"4.1.1","rpc-version-semver":"6.0.1"}})),
            "torrent_get"=>Json(json!({"jsonrpc":"2.0","id":body["id"],"result":{"torrents":[]}})),
            _=>panic!("unexpected Transmission call")
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let tr = TransmissionBackend::new(TransmissionConfig {
        url: format!("http://{addr}/rpc"),
        username: None,
        password: None,
        read_only: true,
        path_mappings: Vec::new(),
    })?;
    tr.health_check().await?;
    assert!(tr.list_transfers().await?.is_empty());
    assert!(matches!(
        tr.reannounce_transfer(HASH).await,
        Err(MonarrError::Policy(_))
    ));
    Ok(())
}

#[derive(Clone)]
struct MockTorrent {
    numeric_id: u64,
    hash: String,
    name: String,
    labels: Vec<String>,
    status: i64,
    wanted_extra: bool,
    reannounced: usize,
    verified: usize,
}

struct ReuseState {
    modern: bool,
    session_gen: u64,
    force_renew: bool,
    torrents: Vec<MockTorrent>,
    requests: Vec<(String, Value)>,
}

impl ReuseState {
    fn session_id(&self) -> String {
        format!("sid-{}", self.session_gen)
    }

    fn matches_target(torrent: &MockTorrent, target: &Value) -> bool {
        target.as_u64().is_some_and(|id| id == torrent.numeric_id)
            || target
                .as_str()
                .is_some_and(|hash| torrent.hash.eq_ignore_ascii_case(hash))
    }

    fn matching_indices(&self, ids: Option<&Value>) -> Vec<usize> {
        match ids.and_then(Value::as_array) {
            Some(targets) => self
                .torrents
                .iter()
                .enumerate()
                .filter(|(_, t)| targets.iter().any(|target| Self::matches_target(t, target)))
                .map(|(idx, _)| idx)
                .collect(),
            None => (0..self.torrents.len()).collect(),
        }
    }
}

fn torrent_json(torrent: &MockTorrent, modern: bool, with_files: bool) -> Value {
    let mut row = if modern {
        json!({
            "id": torrent.numeric_id,
            "hash_string": torrent.hash,
            "name": torrent.name,
            "status": torrent.status,
            "download_dir": "/downloads",
            "added_date": 1234,
            "error": 0,
            "labels": torrent.labels,
            "metadata_percent_complete": 1.0,
            "total_size": 8,
            "left_until_done": 0,
            "have_unchecked": 0,
            "have_valid": 8,
            "percent_done": 1.0,
            "uploaded_ever": 101,
            "upload_ratio": 1.5,
            "seconds_seeding": 80,
            "trackers": [{"announce": "https://tracker.example/private/announce"}],
            "tracker_stats": [{"last_announce_result": "success"}],
        })
    } else {
        json!({
            "id": torrent.numeric_id,
            "hashString": torrent.hash,
            "name": torrent.name,
            "status": torrent.status,
            "downloadDir": "/downloads",
            "addedDate": 1234,
            "error": 0,
            "labels": torrent.labels,
            "metadataPercentComplete": 1.0,
            "totalSize": 8,
            "leftUntilDone": 0,
            "haveUnchecked": 0,
            "haveValid": 8,
            "percentDone": 1.0,
            "uploadedEver": 101,
            "uploadRatio": 1.5,
            "secondsSeeding": 80,
            "trackers": [{"announce": "https://tracker.example/private/announce"}],
            "trackerStats": [{"lastAnnounceResult": "success"}],
        })
    };
    if with_files {
        let obj = row.as_object_mut().unwrap();
        if modern {
            obj.insert(
                "files".into(),
                json!([
                    {"name": "Film/Title.mkv", "length": 5, "bytes_completed": 5},
                    {"name": "Film/extra.srt", "length": 3, "bytes_completed": 3},
                ]),
            );
            obj.insert(
                "file_stats".into(),
                json!([
                    {"bytes_completed": 5, "wanted": true, "priority": 0},
                    {"bytes_completed": 3, "wanted": torrent.wanted_extra, "priority": 1},
                ]),
            );
        } else {
            obj.insert(
                "files".into(),
                json!([
                    {"name": "Film/Title.mkv", "length": 5, "bytesCompleted": 5},
                    {"name": "Film/extra.srt", "length": 3, "bytesCompleted": 3},
                ]),
            );
            obj.insert(
                "fileStats".into(),
                json!([
                    {"bytesCompleted": 5, "wanted": true, "priority": 0},
                    {"bytesCompleted": 3, "wanted": torrent.wanted_extra, "priority": 1},
                ]),
            );
        }
    }
    row
}

async fn rpc_id_reuse(
    State(state): State<Arc<Mutex<ReuseState>>>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Response {
    let mut db = state.lock().unwrap();
    let modern = db.modern;
    let method = request["method"].as_str().unwrap().to_string();
    let sid = headers
        .get("X-Transmission-Session-Id")
        .and_then(|v| v.to_str().ok());
    if let Some(sid) = sid {
        assert_eq!(sid, db.session_id());
    }
    if sid.is_none() || db.force_renew {
        if sid.is_some() {
            db.session_gen += 1;
            db.force_renew = false;
        }
        let mut resp_headers = HeaderMap::new();
        resp_headers.insert(
            "X-Transmission-Session-Id",
            db.session_id().parse().unwrap(),
        );
        if modern {
            resp_headers.insert("X-Transmission-Rpc-Version", "6.0.1".parse().unwrap());
        }
        return (StatusCode::CONFLICT, resp_headers).into_response();
    }

    let args = if modern {
        assert_eq!(request["jsonrpc"], "2.0");
        assert!(request.get("arguments").is_none());
        assert!(!method.contains('-'));
        request["params"].clone()
    } else {
        assert!(request.get("jsonrpc").is_none());
        assert!(!method.contains('_'));
        request["arguments"].clone()
    };
    db.requests.push((method.clone(), args.clone()));
    let id = request["id"].clone();

    let result = match method.as_str() {
        "session_get" => {
            json!({"version": "4.1.1", "rpc_version_semver": "6.0.1", "rpc_version": 19})
        }
        "session-get" => json!({"version": "4.0.6", "rpc-version": 17}),
        "torrent_get" | "torrent-get" => {
            let fields = args["fields"].as_array().unwrap();
            let with_files = fields.contains(&json!("files"));
            let indices = db.matching_indices(args.get("ids"));
            let rows: Vec<_> = indices
                .into_iter()
                .map(|i| torrent_json(&db.torrents[i], modern, with_files))
                .collect();
            json!({ "torrents": rows })
        }
        "torrent_add" | "torrent-add" => {
            let filename = args["filename"].as_str().unwrap();
            let hash = filename
                .strip_prefix("magnet:?xt=urn:btih:")
                .unwrap()
                .to_string();
            let labels: Vec<String> = serde_json::from_value(args["labels"].clone()).unwrap();
            let status = if args["paused"] == true { 0 } else { 6 };
            let reused_id = 4;
            assert!(
                db.torrents.iter().all(|t| t.numeric_id != reused_id),
                "numeric ID {reused_id} must be free before reuse"
            );
            db.torrents.push(MockTorrent {
                numeric_id: reused_id,
                hash: hash.clone(),
                name: "ReplacementFilm".into(),
                labels,
                status,
                wanted_extra: false,
                reannounced: 0,
                verified: 0,
            });
            if modern {
                json!({"torrent_added": {"hash_string": hash, "name": "ReplacementFilm", "id": reused_id}})
            } else {
                json!({"torrent-added": {"hashString": hash, "name": "ReplacementFilm", "id": reused_id}})
            }
        }
        "torrent_remove" | "torrent-remove" => {
            let indices = db.matching_indices(args.get("ids"));
            for idx in indices.into_iter().rev() {
                db.torrents.remove(idx);
            }
            json!({})
        }
        "torrent_stop" | "torrent-stop" => {
            for idx in db.matching_indices(args.get("ids")) {
                db.torrents[idx].status = 0;
            }
            json!({})
        }
        "torrent_start" | "torrent-start" => {
            for idx in db.matching_indices(args.get("ids")) {
                db.torrents[idx].status = 6;
            }
            json!({})
        }
        "torrent_verify" | "torrent-verify" => {
            for idx in db.matching_indices(args.get("ids")) {
                db.torrents[idx].verified += 1;
            }
            json!({})
        }
        "torrent_reannounce" | "torrent-reannounce" => {
            for idx in db.matching_indices(args.get("ids")) {
                db.torrents[idx].reannounced += 1;
            }
            json!({})
        }
        "torrent_set" | "torrent-set" => {
            for idx in db.matching_indices(args.get("ids")) {
                if let Some(labels) = args.get("labels") {
                    db.torrents[idx].labels = serde_json::from_value(labels.clone()).unwrap();
                }
                if args
                    .get(if modern {
                        "files_wanted"
                    } else {
                        "files-wanted"
                    })
                    .is_some()
                {
                    db.torrents[idx].wanted_extra = true;
                }
            }
            json!({})
        }
        _ => panic!("unexpected method {method}"),
    };

    Json(if modern {
        json!({"jsonrpc": "2.0", "id": id, "result": result})
    } else {
        json!({"result": "success", "arguments": result})
    })
    .into_response()
}

#[tokio::test]
async fn transmission_numeric_id_reuse_and_session_renewal_ignore_stale_hash() -> Result<()> {
    const REPLACEMENT_HASH: &str = "111222333444555666777888999000aaabbbcccd";

    for current in [false, true] {
        let state = Arc::new(Mutex::new(ReuseState {
            modern: current,
            session_gen: 0,
            force_renew: false,
            torrents: vec![MockTorrent {
                numeric_id: 4,
                hash: HASH.into(),
                name: "StaleFilm".into(),
                labels: vec!["monarr-job".into()],
                status: 6,
                wanted_extra: false,
                reannounced: 0,
                verified: 0,
            }],
            requests: Vec::new(),
        }));
        let app = Router::new()
            .route("/rpc", post(rpc_id_reuse))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let instance_id = if current {
            "modern-peer"
        } else {
            "legacy-peer"
        };
        let tr = TransmissionBackend::new_named(
            instance_id,
            TransmissionConfig {
                url: format!("http://{address}/rpc"),
                username: None,
                password: None,
                read_only: false,
                path_mappings: Vec::new(),
            },
        )?;

        let version = tr.client_version().await.unwrap();
        assert!(version.reachable);

        // Remove the original torrent (numeric_id 4), then add a replacement that reuses numeric_id 4.
        tr.control_transfer(HASH, TransferAction::Remove, DeletePolicy::TorrentOnly)
            .await?;
        assert!(state.lock().unwrap().torrents.is_empty());

        let added = tr
            .add_bound_transfer(AddTransferRequest {
                instance_id: Some(instance_id.into()),
                tags: vec!["monarr-replacement".into()],
                paused: true,
                save_path: Some(PathBuf::from("/downloads")),
                ..AddTransferRequest::from_source(TransferSource::Magnet(format!(
                    "magnet:?xt=urn:btih:{REPLACEMENT_HASH}"
                )))
            })
            .await
            .unwrap();
        assert_eq!(added.info_hash, REPLACEMENT_HASH);

        // Renew session, then attempt every mutation against the stale HASH.
        state.lock().unwrap().force_renew = true;
        tr.control_transfer(HASH, TransferAction::Resume, DeletePolicy::TorrentOnly)
            .await?;
        tr.control_transfer(HASH, TransferAction::Pause, DeletePolicy::TorrentOnly)
            .await?;
        tr.control_transfer(HASH, TransferAction::Recheck, DeletePolicy::TorrentOnly)
            .await?;
        tr.reannounce_transfer(HASH).await?;
        assert!(tr
            .set_file_priority(HASH, &[1], TransferFilePriority::High)
            .await
            .is_err());
        assert!(tr
            .tune_transfer(
                HASH,
                &TransferTuningPatch {
                    add_tags: vec!["StaleTag".into()],
                    ..Default::default()
                }
            )
            .await
            .is_err());

        // Renew session a second time and verify the replacement at numeric_id 4 is untouched.
        state.lock().unwrap().force_renew = true;
        let replacement = tr.inspect_transfer(REPLACEMENT_HASH).await?.info;
        assert_eq!(replacement.info_hash, REPLACEMENT_HASH);
        assert_eq!(replacement.state, TransferState::Paused);
        assert_eq!(replacement.tags, ["monarr-replacement"]);
        assert_eq!(
            replacement.files[1].priority,
            TransferFilePriority::DoNotDownload
        );

        let db = state.lock().unwrap();
        assert_eq!(db.session_gen, 2);
        assert_eq!(db.torrents.len(), 1);
        assert_eq!(db.torrents[0].numeric_id, 4);
        assert_eq!(db.torrents[0].hash, REPLACEMENT_HASH);
        assert_eq!(db.torrents[0].status, 0);
        assert!(!db.torrents[0].wanted_extra);
        assert_eq!(db.torrents[0].reannounced, 0);
        assert_eq!(db.torrents[0].verified, 0);
        assert_eq!(db.torrents[0].labels, ["monarr-replacement"]);
        assert!(db
            .requests
            .iter()
            .filter(|(method, _)| matches!(
                method.as_str(),
                "torrent_start"
                    | "torrent-start"
                    | "torrent_stop"
                    | "torrent-stop"
                    | "torrent_verify"
                    | "torrent-verify"
                    | "torrent_reannounce"
                    | "torrent-reannounce"
                    | "torrent_remove"
                    | "torrent-remove"
            ))
            .all(|(_, args)| args["ids"] == json!([HASH])));
    }
    Ok(())
}

#[tokio::test]
async fn transmission_409_session_challenge_rejects_downgrade_malformed_sid_and_clears_on_401(
) -> Result<()> {
    #[derive(Default)]
    struct ChallengeState {
        mode: String,
        seen_sids: Vec<Option<String>>,
    }

    let state = Arc::new(Mutex::new(ChallengeState {
        mode: "init_modern".into(),
        seen_sids: Vec::new(),
    }));
    let app = Router::new()
        .route(
            "/rpc",
            post(
                |State(st): State<Arc<Mutex<ChallengeState>>>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    let mut db = st.lock().unwrap();
                    let sid = headers
                        .get("X-Transmission-Session-Id")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                    db.seen_sids.push(sid.clone());
                    match db.mode.as_str() {
                        "init_modern" => {
                            if sid.is_none() {
                                let mut h = HeaderMap::new();
                                h.insert("X-Transmission-Session-Id", "sid-modern-1".parse().unwrap());
                                h.insert("X-Transmission-Rpc-Version", "6.0.1".parse().unwrap());
                                return (StatusCode::CONFLICT, h).into_response();
                            }
                            Json(json!({
                                "jsonrpc": "2.0",
                                "id": body["id"],
                                "result": {"version": "4.1.1", "rpc_version_semver": "6.0.1", "rpc_version": 19}
                            }))
                            .into_response()
                        }
                        "bad_whitespace_sid" => {
                            let mut h = HeaderMap::new();
                            h.insert("X-Transmission-Session-Id", "bad sid value".parse().unwrap());
                            h.insert("X-Transmission-Rpc-Version", "6.0.1".parse().unwrap());
                            (StatusCode::CONFLICT, h).into_response()
                        }
                        "oversized_sid" => {
                            let mut h = HeaderMap::new();
                            let huge = "x".repeat(600);
                            h.insert("X-Transmission-Session-Id", huge.parse().unwrap());
                            h.insert("X-Transmission-Rpc-Version", "6.0.1".parse().unwrap());
                            (StatusCode::CONFLICT, h).into_response()
                        }
                        "downgrade_409" => {
                            let mut h = HeaderMap::new();
                            h.insert("X-Transmission-Session-Id", "sid-downgrade".parse().unwrap());
                            h.insert("X-Transmission-Rpc-Version", "5.3.0".parse().unwrap());
                            (StatusCode::CONFLICT, h).into_response()
                        }
                        "unauth_401" => StatusCode::UNAUTHORIZED.into_response(),
                        "after_401_ok" => {
                            if sid.is_none() {
                                let mut h = HeaderMap::new();
                                h.insert("X-Transmission-Session-Id", "sid-fresh-after-401".parse().unwrap());
                                h.insert("X-Transmission-Rpc-Version", "6.0.1".parse().unwrap());
                                return (StatusCode::CONFLICT, h).into_response();
                            }
                            assert_eq!(sid.as_deref(), Some("sid-fresh-after-401"));
                            Json(json!({
                                "jsonrpc": "2.0",
                                "id": body["id"],
                                "result": {"version": "4.1.1", "rpc_version_semver": "6.0.1", "rpc_version": 19}
                            }))
                            .into_response()
                        }
                        other => panic!("unexpected mode {other}"),
                    }
                },
            ),
        )
        .with_state(Arc::clone(&state));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let tr = TransmissionBackend::new_named(
        "challenge-peer",
        TransmissionConfig {
            url: format!("http://{addr}/rpc"),
            username: None,
            password: None,
            read_only: false,
            path_mappings: Vec::new(),
        },
    )?;

    tr.health_check().await?;

    for (mode, expected_substr) in [
        (
            "bad_whitespace_sid",
            "invalid Transmission session challenge",
        ),
        ("oversized_sid", "invalid Transmission session challenge"),
        ("downgrade_409", "downgrade refused"),
    ] {
        state.lock().unwrap().mode = mode.into();
        let err = tr.health_check().await.unwrap_err();
        assert!(
            err.to_string().contains(expected_substr),
            "mode={mode}: unexpected error {err}"
        );
    }

    // 401 must fail and clear the cached session token so the next request starts fresh.
    state.lock().unwrap().mode = "unauth_401".into();
    let err = tr.health_check().await.unwrap_err();
    assert!(err.to_string().contains("401"), "{err}");

    let before_retry = state.lock().unwrap().seen_sids.len();
    state.lock().unwrap().mode = "after_401_ok".into();
    tr.health_check().await?;
    {
        let db = state.lock().unwrap();
        assert_eq!(
            db.seen_sids[before_retry], None,
            "first request after 401 must not send stale session token"
        );
        assert_eq!(
            db.seen_sids[before_retry + 1].as_deref(),
            Some("sid-fresh-after-401")
        );
    }

    srv.abort();
    Ok(())
}

#[tokio::test]
async fn transmission_two_instances_same_hash_isolate_mutations_and_reject_unqualified_hydration(
) -> Result<()> {
    let router = TransferRouter::new(ExternalClientsConfig::default());
    let mut logs = Vec::new();
    for (id, modern, label, enabled) in [
        ("alpha", false, "monarr-alpha", false),
        ("beta", true, "monarr-beta", true),
    ] {
        let (mut cfg, log) = endpoint(modern).await;
        cfg.username = Some(id.into());
        cfg.password = Some(SecretString::new(format!("fixture-{id}")));
        {
            let mut db = log.lock().unwrap();
            db.account = id.into();
            db.labels = vec![label.into()];
            db.enabled = enabled;
        }
        router
            .register_backend(Arc::new(TransmissionBackend::new_named(id, cfg)?))
            .await;
        logs.push(log);
    }

    let mut rows = router.list_transfers().await?;
    assert_eq!(rows.len(), 2);
    router.hydrate_transfers(&mut rows).await?;
    let alpha_row = rows.iter().find(|r| r.instance_id == "alpha").unwrap();
    let beta_row = rows.iter().find(|r| r.instance_id == "beta").unwrap();
    assert_eq!(alpha_row.tags, ["monarr-alpha"]);
    assert_eq!(
        alpha_row.files[1].priority,
        TransferFilePriority::DoNotDownload
    );
    assert_eq!(beta_row.tags, ["monarr-beta"]);
    assert_eq!(beta_row.files[1].priority, TransferFilePriority::High);

    // An empty-instance_id row must never be cross-hydrated when two Transmission instances exist.
    let mut ambiguous = vec![TransferInfo {
        backend: TransferBackendKind::Transmission,
        instance_id: String::new(),
        info_hash: HASH.into(),
        ..alpha_row.clone()
    }];
    ambiguous[0].files.clear();
    router.hydrate_transfers(&mut ambiguous).await?;
    assert!(
        ambiguous[0].files.is_empty(),
        "empty instance_id must not be hydrated when multiple Transmission siblings exist"
    );

    // Unqualified router mutations on a mirrored hash must fail closed.
    assert!(matches!(
        router
            .control_transfer(HASH, TransferAction::Pause, DeletePolicy::TorrentOnly)
            .await,
        Err(MonarrError::Policy(_))
    ));
    assert!(matches!(
        router
            .set_file_priority(HASH, &[1], TransferFilePriority::High)
            .await,
        Err(MonarrError::Policy(_))
    ));
    assert!(matches!(
        router
            .tune_transfer(
                HASH,
                &TransferTuningPatch {
                    add_tags: vec!["SharedTag".into()],
                    ..Default::default()
                }
            )
            .await,
        Err(MonarrError::Policy(_))
    ));

    // Instance-scoped write with uppercase hash normalizes to lowercase and touches only alpha.
    let alpha = router.backend_for_instance("alpha").await.unwrap();
    alpha
        .set_file_priority(&HASH.to_ascii_uppercase(), &[1], TransferFilePriority::High)
        .await?;
    assert_eq!(
        alpha.inspect_transfer(HASH).await?.info.files[1].priority,
        TransferFilePriority::High
    );

    let beta_db = logs[1].lock().unwrap();
    assert!(
        beta_db
            .requests
            .iter()
            .all(|r| matches!(r["method"].as_str(), Some("session_get" | "torrent_get"))),
        "sibling beta must receive zero write RPCs"
    );
    Ok(())
}

#[tokio::test]
async fn transmission_completion_sync_quiet_snapshot_session_rotation_id_reuse_and_gen2(
) -> Result<()> {
    use tokio::net::TcpListener;

    #[derive(Clone)]
    struct RowState {
        id: i64,
        hash: String,
        name: String,
        status: i64,
        percent_done: f64,
        left_until_done: u64,
        have_unchecked: u64,
        added_date: i64,
        done_date: i64,
    }
    struct ServerState {
        session_id: String,
        rows: Vec<RowState>,
    }

    let hash_done_init = "1111111111111111111111111111111111111111";
    let hash_a = "2222222222222222222222222222222222222222";
    let hash_b = "3333333333333333333333333333333333333333";

    let state = Arc::new(Mutex::new(ServerState {
        session_id: "tr-sid-1".into(),
        rows: vec![
            RowState {
                id: 1,
                hash: hash_done_init.into(),
                name: "Already.Complete.mkv".into(),
                status: 6,
                percent_done: 1.0,
                left_until_done: 0,
                have_unchecked: 0,
                added_date: 100,
                done_date: 150,
            },
            RowState {
                id: 2,
                hash: hash_a.into(),
                name: "Fresh.Release.mkv".into(),
                status: 4,
                percent_done: 0.5,
                left_until_done: 500,
                have_unchecked: 0,
                added_date: 200,
                done_date: 0,
            },
        ],
    }));

    let app = Router::new()
        .route(
            "/rpc",
            post(
                |State(st): State<Arc<Mutex<ServerState>>>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    let db = st.lock().unwrap();
                    let sent_sid = headers
                        .get("X-Transmission-Session-Id")
                        .and_then(|v| v.to_str().ok());
                    if sent_sid != Some(db.session_id.as_str()) {
                        let mut h = HeaderMap::new();
                        h.insert("X-Transmission-Session-Id", db.session_id.parse().unwrap());
                        h.insert("X-Transmission-Rpc-Version", "6.0.1".parse().unwrap());
                        return (StatusCode::CONFLICT, h).into_response();
                    }
                    let torrents: Vec<Value> = db
                        .rows
                        .iter()
                        .map(|r| {
                            json!({
                                "id": r.id,
                                "hashString": r.hash,
                                "name": r.name,
                                "status": r.status,
                                "error": 0,
                                "downloadDir": "/downloads/tv",
                                "leftUntilDone": r.left_until_done,
                                "percentDone": r.percent_done,
                                "addedDate": r.added_date,
                                "doneDate": r.done_date,
                                "metadataPercentComplete": 1.0,
                                "haveUnchecked": r.have_unchecked,
                            })
                        })
                        .collect();
                    Json(json!({
                        "jsonrpc": "2.0",
                        "id": body["id"],
                        "result": { "torrents": torrents }
                    }))
                    .into_response()
                },
            ),
        )
        .with_state(Arc::clone(&state));

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("tr-sync.db");
    let db1 = monarr_db::Database::open(&db_path)?;
    let events1 = EventBus::default();
    let mut rx1 = events1.subscribe();
    let tr_cfg = TransmissionConfig {
        url: format!("http://{addr}/rpc"),
        username: None,
        password: None,
        read_only: false,
        path_mappings: Vec::new(),
    };

    let tr1 = TransmissionBackend::new_named("tr-main", tr_cfg.clone())?;
    tr1.attach_checkpoint_db(db1.clone());
    tr1.attach_completion_events(events1.clone());

    // 1. Quiet initial snapshot suppresses already-completed `hash_done_init`.
    assert!(tr1.poll_delta_completions().await?.is_empty());

    // 2. hash_a transitions to completed -> emits once; repeat poll + webhook emit 0 duplicates.
    {
        let mut st = state.lock().unwrap();
        st.rows[1].status = 6;
        st.rows[1].percent_done = 1.0;
        st.rows[1].left_until_done = 0;
        st.rows[1].done_date = 250;
    }
    let c1 = tr1.poll_delta_completions().await?;
    assert_eq!(c1.len(), 1);
    assert_eq!(c1[0].info_hash, hash_a);
    assert_eq!(
        c1[0].save_path,
        PathBuf::from("/downloads/tv/Fresh.Release.mkv")
    );
    assert!(tr1.poll_delta_completions().await?.is_empty());
    assert!(tr1.handle_completion_webhook().await?.is_empty());
    assert!(rx1.try_recv().is_err());

    // 3. Restart Monarr + rotate Transmission session + reuse numeric remote id=2 for brand-new hash_b!
    drop(tr1);
    drop(db1);
    {
        let mut st = state.lock().unwrap();
        st.session_id = "tr-sid-2".into();
        // hash_a gets numeric id=9 across daemon restart; id=2 is reused for hash_b (incomplete -> complete)!
        st.rows[1].id = 9;
        st.rows.push(RowState {
            id: 2,
            hash: hash_b.into(),
            name: "Reused.Id.Show.mkv".into(),
            status: 6,
            percent_done: 1.0,
            left_until_done: 0,
            have_unchecked: 0,
            added_date: 300,
            done_date: 320,
        });
    }
    let db2 = monarr_db::Database::open(&db_path)?;
    let events2 = EventBus::default();
    let mut rx2 = events2.subscribe();
    let tr2 = TransmissionBackend::new_named("tr-main", tr_cfg)?;
    tr2.attach_checkpoint_db(db2);
    tr2.attach_completion_events(events2);

    // Webhook/poll race after restart: hash_done_init & hash_a remain suppressed across session rotation,
    // while new hash_b at reused id=2 emits exactly once!
    let c_restart = tr2.handle_completion_webhook().await?;
    assert_eq!(c_restart.len(), 1);
    assert_eq!(c_restart[0].info_hash, hash_b);
    assert!(tr2.poll_delta_completions().await?.is_empty());
    match rx2.try_recv().expect("webhook publishes once") {
        MonarrEvent::TransferCompleted { info_hash, .. } => assert_eq!(info_hash, hash_b),
        other => panic!("unexpected event {other:?}"),
    }
    assert!(rx2.try_recv().is_err());

    // 4. Generation-2 re-add of hash_a with new addedDate/doneDate emits once again!
    {
        let mut st = state.lock().unwrap();
        let a = st.rows.iter_mut().find(|r| r.hash == hash_a).unwrap();
        a.added_date = 400;
        a.done_date = 450;
    }
    let c_gen2 = tr2.poll_delta_completions().await?;
    assert_eq!(c_gen2.len(), 1);
    assert_eq!(c_gen2[0].info_hash, hash_a);
    assert!(tr2.poll_delta_completions().await?.is_empty());

    // 5. Short recheck (status=2 checking -> status=6 seeding with unchanged added/done dates)
    //    must suppress duplicate completions whether observed mid-check or completed between polls.
    {
        let mut st = state.lock().unwrap();
        let a = st.rows.iter_mut().find(|r| r.hash == hash_a).unwrap();
        a.status = 2;
        a.have_unchecked = 50;
    }
    assert!(tr2.poll_delta_completions().await?.is_empty());
    {
        let mut st = state.lock().unwrap();
        let a = st.rows.iter_mut().find(|r| r.hash == hash_a).unwrap();
        a.status = 6;
        a.have_unchecked = 0;
    }
    assert!(tr2.poll_delta_completions().await?.is_empty());

    // 6. Two different hashes claiming the same numeric remote id within one poll must fail closed.
    {
        let mut st = state.lock().unwrap();
        st.rows.push(RowState {
            id: 2,
            hash: "4444444444444444444444444444444444444444".into(),
            name: "Duplicate.Id.Conflict.mkv".into(),
            status: 6,
            percent_done: 1.0,
            left_until_done: 0,
            have_unchecked: 0,
            added_date: 500,
            done_date: 510,
        });
    }
    assert!(tr2.poll_delta_completions().await.is_err());

    srv.abort();
    Ok(())
}
