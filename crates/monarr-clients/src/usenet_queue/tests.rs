use super::*;
use crate::TransferRouter;
use axum::{
    body::Bytes,
    http::{HeaderMap, StatusCode, Uri},
    routing::post,
    Router,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::json;
use std::{
    collections::VecDeque,
    fs,
    sync::{Arc, Mutex as StdMutex},
};
use tempfile::TempDir;
use UsenetQueueDriver::*;

const NZB: &[u8] = br#"<nzb><file subject="Show.S01"><segments><segment bytes="6" number="1">segment@example.org</segment></segments></file></nzb>"#;

type ResponseHook = Arc<
    tokio::sync::Mutex<
        Option<
            Box<
                dyn FnMut(&str) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
                    + Send,
            >,
        >,
    >,
>;

#[derive(Default)]
struct Fixture {
    responses: VecDeque<(StatusCode, String)>,
    requests: Vec<(String, Option<String>, String)>,
}

struct Queue {
    state: Arc<StdMutex<Fixture>>,
    on_response: ResponseHook,
    cfg: UsenetQueueConfig,
    db: Database,
    _dir: TempDir,
}

impl Queue {
    async fn new(driver: UsenetQueueDriver) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("test.db")).unwrap();
        let state = Arc::new(StdMutex::new(Fixture::default()));
        let state_copy = Arc::clone(&state);
        let on_response: ResponseHook = Arc::new(tokio::sync::Mutex::new(None));
        let hook_copy = Arc::clone(&on_response);
        let app = Router::new().route(
            "/client/{api}",
            post(
                move |uri: Uri, headers: HeaderMap, body: Bytes| async move {
                    let body_text = String::from_utf8_lossy(&body).into_owned();
                    let (code, body) = {
                        let mut state = state_copy.lock().unwrap();
                        state.requests.push((
                            uri.to_string(),
                            headers
                                .get("Authorization")
                                .map(|h| h.to_str().unwrap().to_string()),
                            body_text.clone(),
                        ));
                        state
                            .responses
                            .pop_front()
                            .unwrap_or((StatusCode::INTERNAL_SERVER_ERROR, "unexpected".into()))
                    };
                    if let Some(hook) = hook_copy.lock().await.as_mut() {
                        hook(&body_text).await;
                    }
                    let mut headers = HeaderMap::new();
                    if code == StatusCode::TOO_MANY_REQUESTS {
                        headers.insert("retry-after", "123".parse().unwrap());
                    }
                    (code, headers, body)
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/client/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let cfg = UsenetQueueConfig {
            enabled: true,
            read_only: false,
            driver,
            id: "queue-a".into(),
            url,
            username: Some("user".into()),
            password: Some("superSecret".into()),
            api_key: Some("superSecret".into()),
            remote_root: "/remote".into(),
            local_root: dir.path().join("completed"),
            categories: vec!["tv".into()],
            ..Default::default()
        };
        Self {
            state,
            on_response,
            cfg,
            db,
            _dir: dir,
        }
    }

    fn driver(&self) -> UsenetQueueBackend {
        UsenetQueueBackend::new(self.cfg.clone(), self.db.clone()).unwrap()
    }

    fn enqueue(&self, value: Value) {
        self.state
            .lock()
            .unwrap()
            .responses
            .push_back((StatusCode::OK, value.to_string()));
    }

    fn readable(&self) {
        self.enqueue(match self.cfg.driver {
            Sabnzbd => json!({"version":"5.1.3"}),
            Nzbget => json!({"id":1,"result":"26.3"}),
        });
        self.replies(json!([]), json!([]));
    }

    fn replies(&self, queue: Value, history: Value) {
        match self.cfg.driver {
            Sabnzbd => {
                self.enqueue(json!({"queue":{"slots":queue}}));
                self.enqueue(json!({"history":{"slots":history}}));
            }
            Nzbget => {
                self.enqueue(json!({"result":queue,"id":1}));
                self.enqueue(json!({"result":history,"id":1}));
            }
        }
    }
}

fn request() -> AddTransferRequest {
    let mut req = AddTransferRequest::from_source(TransferSource::NzbBytes(NZB.to_vec()));
    req.paused = true;
    req
}

#[tokio::test]
async fn both_queues_require_verified_history_and_stable_mapped_output() {
    for driver in [Sabnzbd, Nzbget] {
        let queue = Queue::new(driver).await;
        let backend = queue.driver();
        queue.readable();
        queue.enqueue(match driver {
            Sabnzbd => json!({"status":true, "nzo_ids":["SABnzbd_nzo_Mixed"]}),
            Nzbget => json!({"result":123,"id":1}),
        });
        let added = backend.add_transfer(request()).await.unwrap();
        assert_eq!(added.state, TransferState::Paused);
        let job = backend.jobs().await.unwrap().remove(0);
        let marker = job.marker;
        assert_eq!(
            backend.add_transfer(request()).await.unwrap().info_hash,
            added.info_hash
        );
        {
            let state = queue.state.lock().unwrap();
            assert_eq!(state.requests.len(), 4);
            let (path, auth, body) = &state.requests[3];
            assert!(!path.contains("superSecret"));
            assert!(body.contains(&marker));
            match driver {
                Sabnzbd => {
                    assert_eq!(path, "/client/api");
                    assert!(
                        body.contains("addfile")
                            && body.contains("superSecret")
                            && body.contains("-2")
                    );
                    assert!(body.contains(std::str::from_utf8(NZB).unwrap()));
                }
                Nzbget => {
                    assert_eq!(path, "/client/jsonrpc");
                    assert_eq!(
                        auth.as_deref(),
                        Some(format!("Basic {}", STANDARD.encode("user:superSecret")).as_str())
                    );
                    let message: Value = serde_json::from_str(body).unwrap();
                    assert_eq!(message["method"], "append");
                    assert_eq!(message["params"][1], STANDARD.encode(NZB));
                    assert_eq!(message["params"][2], "tv");
                    assert_eq!(message["params"][5], true);
                }
            }
        }
        let row = match driver {
            Sabnzbd => {
                json!({"nzo_id":"SABnzbd_nzo_Mixed","filename":marker,"cat":"tv","status":"Paused"})
            }
            Nzbget => json!({"NZBID":123,"NZBName":marker,"Category":"tv","Status":"PAUSED"}),
        };
        queue.replies(json!([row]), json!([]));
        queue.enqueue(match driver {
            Sabnzbd => json!({"status":true, "nzo_ids":["SABnzbd_nzo_Mixed"]}),
            Nzbget => json!({"result":true,"id":1}),
        });
        let mut resumed = row.clone();
        match driver {
            Sabnzbd => resumed["status"] = json!("Downloading"),
            Nzbget => resumed["Status"] = json!("DOWNLOADING"),
        }
        queue.replies(json!([resumed]), json!([]));
        backend
            .control_transfer(&added.id, TransferAction::Resume, DeletePolicy::TorrentOnly)
            .await
            .unwrap();
        {
            let state = queue.state.lock().unwrap();
            let body = &state.requests[6].2;
            if driver == Sabnzbd {
                for index in [4, 5, 7, 8] {
                    assert!(state.requests[index]
                        .2
                        .contains("nzo_ids=SABnzbd_nzo_Mixed"));
                }
            }
            match driver {
                Sabnzbd => assert!(
                    body.contains("name=resume") && body.contains("value=SABnzbd_nzo_Mixed")
                ),
                Nzbget => assert_eq!(
                    serde_json::from_str::<Value>(body).unwrap()["params"],
                    json!(["GroupResume", "", [123]])
                ),
            }
        }
        let dir = queue.cfg.local_root.join(&marker);
        fs::create_dir_all(&dir).unwrap();
        fs::write(queue.cfg.local_root.join("unrelated.mkv"), b"other").unwrap();
        fs::write(dir.join("sample.mkv"), b"sample").unwrap();
        let path = dir.join("Show.S01E01.mkv");
        fs::write(&path, b"abc").unwrap();
        let dest = format!("/remote/{marker}");
        let completed = match driver {
            Sabnzbd => {
                fs::write(dir.join("unrelated.mkv"), b"other").unwrap();
                json!({"nzo_id":"SABnzbd_nzo_Mixed","name":marker,"category":"tv","storage":format!("{dest}/Show.S01E01.mkv"),"status":"Completed","loaded":false,"fail_message":""})
            }
            Nzbget => {
                json!({"NZBID":123,"NZBName":marker,"Category":"tv","DestDir":"/remote","FinalDir":dest,"Status":"SUCCESS/ALL","UnpackStatus":"SUCCESS"})
            }
        };
        // A record on both sides of the queue/history transition is ambiguous.
        queue.replies(json!([row]), json!([completed]));
        assert!(backend.poll_delta_completions().await.unwrap().is_empty());
        if driver == Sabnzbd {
            queue.enqueue(json!({"queue":{"slots":[]}}));
            queue.enqueue(json!({"history":{"slots":[completed],"ppslots":1}}));
            assert!(backend.poll_delta_completions().await.unwrap().is_empty());
            assert!(backend.jobs().await.unwrap()[0].fingerprint.is_none());
        }
        for content in [b"abc".as_slice(), b"abcdef".as_slice()] {
            fs::write(&path, content).unwrap();
            queue.replies(json!([]), json!([completed]));
            assert!(backend.poll_delta_completions().await.unwrap().is_empty());
        }
        // Expired history breaks the two-observation chain, even if a
        // stable file remains and the service later restores that row.
        queue.replies(json!([]), json!([]));
        assert!(backend.poll_delta_completions().await.unwrap().is_empty());
        let held = backend.get_transfer(&added.id).await.unwrap().unwrap();
        assert_eq!(held.state, TransferState::Checking);
        assert!(held.files.is_empty());
        queue.replies(json!([]), json!([completed]));
        assert!(backend.poll_delta_completions().await.unwrap().is_empty());
        drop(backend);
        let restarted = queue.driver();
        queue.replies(json!([]), json!([completed]));
        queue.replies(json!([]), json!([completed]));
        let done = restarted.poll_delta_completions().await.unwrap();
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].save_path, path);
        let info = restarted.get_transfer(&added.id).await.unwrap().unwrap();
        assert_eq!(info.state, TransferState::Completed);
        assert_eq!(info.files.len(), 1);
        assert_eq!(info.files[0].size_bytes, 6);
        assert!(queue
            .db
            .usenet_peer_fingerprint(&info)
            .await
            .unwrap()
            .is_none());
        assert!(queue
            .db
            .usenet_content_fingerprint(&info)
            .await
            .unwrap()
            .is_some());
        // Once receipted the immutable manifest is usable after a database
        // reopen with no further queue/history responses available.
        let request_count = queue.state.lock().unwrap().requests.len();
        drop(restarted);
        drop(queue.db);
        let reopened = Database::open(&queue._dir.path().join("test.db")).unwrap();
        let offline = UsenetQueueBackend::new(queue.cfg.clone(), reopened.clone()).unwrap();
        assert!(offline.poll_delta_completions().await.unwrap().is_empty());
        assert_eq!(queue.state.lock().unwrap().requests.len(), request_count);
        let recovered = offline.get_transfer(&added.id).await.unwrap().unwrap();
        assert_eq!(recovered.files[0].path, path);
        crate::recheck_verified_output(&reopened, &recovered, None)
            .await
            .unwrap();
        let stamp = path.metadata().unwrap().modified().unwrap();
        fs::write(&path, b"tamper").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(stamp)
            .unwrap();
        assert!(crate::recheck_verified_output(&reopened, &recovered, None)
            .await
            .is_err());
        assert!(offline.poll_delta_completions().await.unwrap().is_empty());
        assert!(queue.state.lock().unwrap().responses.is_empty());
    }
}

#[tokio::test]
async fn external_usenet_replay_requires_the_accepted_receipt_and_exact_catalog_owner() {
    use monarr_core::{CatalogItem, MediaKind, TransferBinding, TransferBindingState};
    for bound in [false, true] {
        let queue = Queue::new(Nzbget).await;
        let hash = usenet_job_id(&queue.cfg.id, NZB);
        let owner = format!("nzb-{hash}");
        let submit = |binding: Option<&str>| {
            let mut req = request();
            req.usenet_binding_id = binding.map(str::to_owned);
            req
        };
        if bound {
            let now = Utc::now();
            let item = CatalogItem {
                id: "series".into(),
                kind: MediaKind::Tv,
                title: "Night Ferry".into(),
                year: None,
                external_id: None,
                monitored: true,
                quality_profile: "default".into(),
                root_path: queue._dir.path().join("tv"),
                status: "wanted".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            };
            queue.db.upsert_catalog_item(&item).await.unwrap();
            let binding = TransferBinding {
                id: owner.clone(),
                info_hash: hash.clone(),
                catalog_item_id: item.id,
                node_ids: vec![],
                indexer_id: None,
                release_title: item.title,
                grab_score: None,
                grab_cf_score: 0,
                grab_explanation: json!({}),
                state: TransferBindingState::Snatched,
                hnr_protected: false,
                blocklisted: false,
                blocklist_reason: None,
                created_at: now,
                updated_at: now,
            };
            queue
                .db
                .bind_usenet_intent(&queue.cfg.id, &binding)
                .await
                .unwrap();
        }
        queue.readable();
        queue.enqueue(json!({"id":1,"result":29}));
        let expected = bound.then_some(owner.as_str());
        let original = queue.driver().add_transfer(submit(expected)).await.unwrap();
        let restarted = queue.driver();
        let replay = restarted.add_transfer(submit(expected)).await.unwrap();
        assert_eq!(replay.added_at, original.added_at);
        assert_eq!(replay.info_hash, hash);
        assert!(restarted
            .add_transfer(submit(Some("other-owner")))
            .await
            .is_err());
        if bound {
            assert!(restarted.add_transfer(request()).await.is_err());
        }
        assert_eq!(queue.state.lock().unwrap().requests.len(), 4);

        // An earlier positive remote ID survives an ambiguous observation.
        // It cannot be used to turn that hold into an accepted replay.
        queue.replies(json!([]), json!([]));
        assert!(restarted.poll_delta_completions().await.unwrap().is_empty());
        assert!(restarted.add_transfer(submit(expected)).await.is_err());
        assert_eq!(queue.state.lock().unwrap().requests.len(), 6);
    }
}

#[tokio::test]
async fn ordinary_queue_batches_final_history_and_holds_only_changed_owners() {
    for driver in [Sabnzbd, Nzbget] {
        let queue = Queue::new(driver).await;
        fs::create_dir_all(&queue.cfg.local_root).unwrap();
        let client = queue.driver();
        queue.readable();
        let mut items = Vec::new();
        for id in [11, 12, 13] {
            queue.enqueue(match driver {
                Sabnzbd => json!({"status":true,"nzo_ids":[id.to_string()]}),
                Nzbget => json!({"id":1,"result":id}),
            });
            let mut req = request();
            let raw = std::str::from_utf8(NZB)
                .unwrap()
                .replace("Show", &format!("Show{id}"));
            req.source = TransferSource::NzbBytes(raw.into_bytes());
            let added = client.add_transfer(req).await.unwrap();
            let job = client
                .jobs()
                .await
                .unwrap()
                .into_iter()
                .find(|j| j.info.info_hash == added.id)
                .unwrap();
            let dir = queue.cfg.local_root.join(&job.marker);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("clip.mkv"), b"abcdef").unwrap();
            let dest = format!("/remote/{}", job.marker);
            let row = match driver {
                Sabnzbd => {
                    json!({"nzo_id":id.to_string(),"name":job.marker,"category":"tv","storage":dest,
                    "status":"Completed","loaded":false,"fail_message":""})
                }
                Nzbget => json!({"NZBID":id,"NZBName":job.marker,"Category":"tv","FinalDir":dest,
                    "Status":"SUCCESS/ALL","UnpackStatus":"SUCCESS"}),
            };
            items.push((added.id, row));
        }
        let [(good, first), (changed, second), (sibling, third)] = items.as_slice() else {
            unreachable!()
        };
        let start = queue.state.lock().unwrap().requests.len();
        queue.replies(json!([]), json!([first, second]));
        assert!(client.poll_delta_completions().await.unwrap().is_empty());
        assert_eq!(queue.state.lock().unwrap().requests.len(), start + 2);

        // Both hashes finish. Only the second ID belongs to a foreign marker
        // at the final read. One shared queue/history pair must suffice.
        let mut foreign = second.clone();
        foreign[if driver == Sabnzbd { "name" } else { "NZBName" }] =
            json!("monarr_00000000000000000000000000000000");
        queue.replies(json!([]), json!([first, second]));
        queue.replies(json!([]), json!([first, foreign]));
        let done = client.poll_delta_completions().await.unwrap();
        assert_eq!(queue.state.lock().unwrap().requests.len(), start + 6);
        assert_eq!(done.len(), 1);
        assert_eq!(&done[0].info_hash, good);
        let held = client
            .jobs()
            .await
            .unwrap()
            .into_iter()
            .find(|j| &j.info.info_hash == changed)
            .unwrap();
        assert_eq!(held.info.state, TransferState::Checking);
        assert!(
            held.fingerprint.is_none()
                && held.local_content_sha256.is_none()
                && held.info.files.is_empty()
        );
        assert!(matches!(
            queue.db.usenet_import(changed).await.unwrap(),
            monarr_db::UsenetImport::Pending
        ));

        // Final-history expiry between stable observations and confirm_ordinary
        // prevents publication while a sibling in the same batch succeeds.
        {
            let backend = queue.driver();
            queue.replies(json!([]), json!([second, third]));
            assert!(backend.poll_delta_completions().await.unwrap().is_empty());
            queue.replies(json!([]), json!([second, third]));
            queue.replies(json!([]), json!([third]));
            let delta = backend.poll_delta_completions().await.unwrap();
            assert_eq!(delta.len(), 1);
            assert_eq!(&delta[0].info_hash, sibling);
            let held = backend
                .jobs()
                .await
                .unwrap()
                .into_iter()
                .find(|j| &j.info.info_hash == changed)
                .unwrap();
            assert_eq!(held.info.state, TransferState::Checking);
            assert!(
                held.fingerprint.is_none()
                    && held.local_content_sha256.is_none()
                    && held.info.files.is_empty()
            );
            assert!(matches!(
                queue.db.usenet_import(changed).await.unwrap(),
                monarr_db::UsenetImport::Pending
            ));
        }

        // A valid owner with a different target cannot authorize the bytes
        // already read, nor can a failed final request reuse the earlier scan.
        for failure in ["target", "outage", "restored"] {
            let backend = queue.driver();
            queue.replies(json!([]), json!([second]));
            assert!(backend.poll_delta_completions().await.unwrap().is_empty());
            queue.replies(json!([]), json!([second]));
            if failure == "outage" {
                queue
                    .state
                    .lock()
                    .unwrap()
                    .responses
                    .push_back((StatusCode::BAD_GATEWAY, String::new()));
                assert!(backend.poll_delta_completions().await.is_err());
            } else {
                let mut after = second.clone();
                if failure == "target" {
                    after[if driver == Sabnzbd {
                        "storage"
                    } else {
                        "FinalDir"
                    }] = json!("/remote/different");
                }
                queue.replies(json!([]), json!([after]));
                let delta = backend.poll_delta_completions().await.unwrap();
                if failure == "restored" {
                    assert_eq!(delta.len(), 1);
                    assert_eq!(&delta[0].info_hash, changed);
                } else {
                    assert!(delta.is_empty());
                }
            }
            if failure != "restored" {
                assert!(matches!(
                    queue.db.usenet_import(changed).await.unwrap(),
                    monarr_db::UsenetImport::Pending
                ));
            }
        }
        let count = queue.state.lock().unwrap().requests.len();
        assert!(client.poll_delta_completions().await.unwrap().is_empty());
        for hash in [good, changed, sibling] {
            let saved = client.get_transfer(hash).await.unwrap().unwrap();
            crate::recheck_verified_output(&queue.db, &saved, None)
                .await
                .unwrap();
        }
        let state = queue.state.lock().unwrap();
        assert_eq!(state.requests.len(), count);
        assert!(state.responses.is_empty());
        for (_, _, body) in &state.requests[start..] {
            match driver {
                Sabnzbd => {
                    assert!(body.starts_with("mode=queue&") || body.starts_with("mode=history&"))
                }
                Nzbget => assert!(matches!(
                    serde_json::from_str::<Value>(body).unwrap()["method"].as_str(),
                    Some("listgroups" | "history")
                )),
            }
        }
    }
}

#[tokio::test]
async fn explicit_rejection_allows_retry_but_contradictory_replies_hold() {
    for (driver, rejection) in [
        (
            Sabnzbd,
            json!({"status":false,"error":"bad NZB superSecret"}),
        ),
        (Nzbget, json!({"result":0,"id":1})),
        (Nzbget, json!({"result":-1,"id":1})),
    ] {
        let queue = Queue::new(driver).await;
        queue.readable();
        queue.enqueue(rejection);
        let error = queue.driver().add_transfer(request()).await.unwrap_err();
        assert!(error.to_string().contains("rejected"));
        assert!(!error.to_string().contains("superSecret"));
        let backend = queue.driver();
        assert!(backend.jobs().await.unwrap().is_empty());
        queue.readable();
        queue.enqueue(match driver {
            Sabnzbd => json!({"status":true,"nzo_ids":["one"]}),
            Nzbget => json!({"result":1,"id":1}),
        });
        let retried = backend.add_transfer(request()).await.unwrap();
        let stale = backend
            .control_transfer(
                &retried.id,
                TransferAction::Pause,
                DeletePolicy::TorrentOnly,
            )
            .await
            .unwrap_err();
        assert!(stale.to_string().contains("generation"));
        assert_eq!(queue.state.lock().unwrap().requests.len(), 8);
    }
    let queue = Queue::new(Sabnzbd).await;
    queue.readable();
    queue.enqueue(json!({"status":false,"nzo_ids":["maybe"]}));
    assert!(queue.driver().add_transfer(request()).await.is_err());
    assert!(queue.driver().add_transfer(request()).await.is_err());
    assert_eq!(queue.state.lock().unwrap().requests.len(), 4);
}

#[tokio::test]
async fn sab_propagation_delay_keeps_ownership_and_does_not_fail_the_job() {
    let queue = Queue::new(Sabnzbd).await;
    let backend = queue.driver();
    queue.readable();
    queue.enqueue(json!({"status":true,"nzo_ids":["one"]}));
    let added = backend.add_transfer(request()).await.unwrap();
    let marker = backend.jobs().await.unwrap().remove(0).marker;
    let delayed = json!({"nzo_id":"one","cat":"tv","status":"Propagating",
        "filename":marker,"timeleft":"0:00:00","action_line":"superSecret"});
    queue.replies(json!([delayed]), json!([]));
    assert!(backend.poll_delta_completions().await.unwrap().is_empty());
    let queued = backend.get_transfer(&added.id).await.unwrap().unwrap();
    assert_eq!(queued.state, TransferState::Queued);
    assert_eq!(queued.client_state.as_deref(), Some("Propagating"));
    assert!(queued.error_message.is_none() && queued.files.is_empty());
    assert!(queued.eta_secs.is_none());
    queue.enqueue(json!({"version":"5.1.3"}));
    queue.replies(json!([delayed]), json!([]));
    queue.enqueue(json!({"files":[]}));
    let view = backend.queue_job(&added.id, None).await.unwrap();
    assert_eq!(view["state"], "queued");
    assert_eq!(view["client_state"], "Propagating");
    assert_eq!(view["state_reason"], "waiting for article propagation");
    assert!(!view.to_string().contains("superSecret"));

    for status in ["Checking", "Fetching"] {
        queue.replies(
            json!([{"nzo_id":"one","cat":"tv","filename":marker,"status":status,"percentage":"50"}]),
            json!([]),
        );
        assert!(backend.poll_delta_completions().await.unwrap().is_empty());
        let observed = backend.get_transfer(&added.id).await.unwrap().unwrap();
        assert_eq!(observed.client_state.as_deref(), Some(status));
        assert_eq!(observed.state, TransferState::Checking);
        assert_eq!(observed.progress, 0.5);
    }
    for status in [
        "Queued",
        "QuickCheck",
        "Verifying",
        "Repairing",
        "Extracting",
        "Moving",
        "Running",
    ] {
        queue.replies(
            json!([]),
            json!([{"nzo_id":"one","category":"tv","name":marker,"status":status,
                "loaded":true,"action_line":"superSecret"}]),
        );
        assert!(backend.poll_delta_completions().await.unwrap().is_empty());
        let job = backend.jobs().await.unwrap().remove(0);
        assert_eq!(job.remote_id.as_deref(), Some("one"));
        assert_eq!(job.info.client_state.as_deref(), Some(status));
        assert_eq!(job.info.state, TransferState::Checking);
        assert_eq!(job.info.progress, 0.5);
        assert!(job.info.error_message.is_none() && job.info.files.is_empty());
        assert!(!job
            .checkpoint()
            .unwrap()
            .to_string()
            .contains("superSecret"));
    }
}

#[tokio::test]
async fn lost_reply_never_resubmits_and_recovers_by_marker() {
    let queue = Queue::new(Sabnzbd).await;
    queue.readable();
    queue
        .state
        .lock()
        .unwrap()
        .responses
        .push_back((StatusCode::OK, "truncated superSecret".into()));
    let backend = queue.driver();
    let err = backend.add_transfer(request()).await.unwrap_err();
    assert!(!err.to_string().contains("superSecret"));
    let marker = backend.jobs().await.unwrap()[0].marker.clone();
    let restarted = queue.driver();
    assert!(restarted.add_transfer(request()).await.is_err());
    assert_eq!(queue.state.lock().unwrap().requests.len(), 4);
    queue.replies(json!([]), json!([]));
    assert!(restarted.poll_delta_completions().await.unwrap().is_empty());
    assert_eq!(
        restarted.list_transfers().await.unwrap()[0]
            .client_state
            .as_deref(),
        Some("submission_unknown")
    );
    queue.enqueue(json!({"queue":{"noofslots":2, "slots":[{"nzo_id":"other", "cat":"tv","status":"Downloading","filename":"Show.S01"}]}}));
    queue.enqueue(json!({"queue":{"noofslots":2, "slots":[{"nzo_id":"MixedCase", "cat":"tv","status":"Downloading","filename":marker, "percentage":"50"}]}}));
    queue.enqueue(json!({"history":{"slots":[]}}));
    assert!(restarted.poll_delta_completions().await.unwrap().is_empty());
    let job = restarted.jobs().await.unwrap().remove(0);
    assert_eq!(job.remote_id.as_deref(), Some("MixedCase"));
    assert_eq!(job.info.progress, 0.5);
    // A reused queue ID cannot authorize a command on a different submission.
    queue.replies(
        json!([{"nzo_id":"MixedCase","cat":"tv","status":"Downloading","filename":"other"}]),
        json!([]),
    );
    assert!(restarted
        .control_transfer(
            &job.info.id,
            TransferAction::Pause,
            DeletePolicy::TorrentOnly
        )
        .await
        .is_err());
    assert_eq!(queue.state.lock().unwrap().requests.len(), 11);
}

#[tokio::test]
async fn incomplete_and_failed_history_cannot_publish_output() {
    for driver in [Sabnzbd, Nzbget] {
        let queue = Queue::new(driver).await;
        let backend = queue.driver();
        let events = EventBus::default();
        let mut rx = events.subscribe();
        assert!(backend.events.set(events).is_ok());
        queue.readable();
        queue.enqueue(match driver {
            Sabnzbd => json!({"status":true,"nzo_ids":["one"]}),
            Nzbget => json!({"result":1}),
        });
        let added = backend.add_transfer(request()).await.unwrap();
        let marker = backend.jobs().await.unwrap().remove(0).marker;
        let dir = queue.cfg.local_root.join(&marker);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Show.mkv"), b"incomplete").unwrap();
        queue
            .state
            .lock()
            .unwrap()
            .responses
            .push_back((StatusCode::TOO_MANY_REQUESTS, "superSecret".into()));
        assert!(matches!(
            backend.poll_delta_completions().await,
            Err(MonarrError::RateLimited { .. })
        ));
        let before = queue.state.lock().unwrap().requests.len();
        assert!(matches!(
            backend.poll_delta_completions().await,
            Err(MonarrError::RateLimited { .. })
        ));
        assert_eq!(queue.state.lock().unwrap().requests.len(), before);
        assert!(rx.try_recv().is_err());
        // The next history response must only be consumed after expiry.
        let events = backend.events.get().unwrap().clone();
        let key = backend.throttle_key();
        drop(backend);
        queue
            .db
            .set_kv(&key, &json!(Utc::now().timestamp_millis() - 1))
            .await
            .unwrap();
        let backend = queue.driver();
        assert!(backend.events.set(events).is_ok());
        let (mut row, status, failed) = match driver {
            Sabnzbd => {
                queue.enqueue(json!({"queue":{"slots":[]}}));
                queue.enqueue(json!({"history":{"slots":[],"noofslots":1}}));
                (
                    json!({"nzo_id":"one","name":marker,"category":"tv","storage":format!("/remote/{marker}"),"status":"Completed","fail_message":"failed unpack"}),
                    "status",
                    "Failed",
                )
            }
            Nzbget => {
                queue.enqueue(json!({"result":[]}));
                queue.enqueue(json!({"result":{}}));
                (
                    json!({"NZBID":1,"NZBName":marker,"Category":"tv","DestDir":format!("/remote/{marker}"),"Status":"SUCCESS/ALL","UnpackStatus":"FAILURE"}),
                    "Status",
                    "FAILURE/UNPACK",
                )
            }
        };
        assert!(backend.poll_delta_completions().await.is_err());
        assert_eq!(
            backend
                .get_transfer(&added.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            TransferState::Paused
        );
        for _ in 0..2 {
            queue.replies(json!([]), json!([row]));
            assert!(backend.poll_delta_completions().await.unwrap().is_empty());
        }
        let held = backend.get_transfer(&added.id).await.unwrap().unwrap();
        assert_eq!(held.state, TransferState::Checking);
        assert!(held.files.is_empty());
        row[status] = json!(failed);
        if driver == Sabnzbd {
            // A live or queued post-processor can already say Failed.
            // Only a settled history row may terminate polling.
            for (loaded, active) in [(None, 0), (Some(true), 0), (Some(false), 1)] {
                if let Some(flag) = loaded {
                    row["loaded"] = json!(flag);
                }
                queue.enqueue(json!({"queue":{"slots":[]}}));
                queue.enqueue(json!({"history":{"slots":[row],"ppslots":active}}));
                assert!(backend.poll_delta_completions().await.unwrap().is_empty());
                assert_eq!(
                    backend
                        .get_transfer(&added.id)
                        .await
                        .unwrap()
                        .unwrap()
                        .state,
                    TransferState::Checking
                );
                assert!(rx.try_recv().is_err());
            }
            row["loaded"] = json!(false);
        }
        queue.replies(json!([]), json!([row]));
        assert!(backend.poll_delta_completions().await.unwrap().is_empty());
        let failed = backend.get_transfer(&added.id).await.unwrap().unwrap();
        assert_eq!(failed.state, TransferState::Error);
        assert!(failed.files.is_empty());
        if driver == Nzbget {
            assert!(failed.error_message.as_deref().unwrap().contains("unpack"));
        }
        assert!(
            matches!(rx.try_recv().unwrap(), MonarrEvent::TransferFailed {
            info_hash, auto_retry: false, should_blocklist: false, ..
        } if info_hash == added.id)
        );
        assert!(backend.poll_delta_completions().await.unwrap().is_empty());
        assert!(rx.try_recv().is_err());
    }
}

#[tokio::test]
async fn refusals_prevent_credentials_or_unscoped_mutations() {
    let mut queue = Queue::new(Nzbget).await;
    let mut invalid = queue.cfg.clone();
    invalid.url = "http://169.254.169.254/".into();
    assert!(UsenetQueueBackend::new(invalid, queue.db.clone()).is_err());
    let backend = queue.driver();
    let mut invalid = request();
    invalid.category = Some("foreign".into());
    assert!(backend.add_transfer(invalid).await.is_err());
    assert!(backend
        .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
            b"<nzb/>".to_vec()
        )))
        .await
        .is_err());
    assert!(backend.validate_removal(&TransferInfo::default()).is_err());
    for action in [TransferAction::Remove, TransferAction::Recheck] {
        assert!(backend
            .control_transfer("any", action, DeletePolicy::ForceDelete)
            .await
            .is_err());
    }
    queue.cfg.read_only = true;
    assert!(queue.driver().add_transfer(request()).await.is_err());
    assert!(queue.state.lock().unwrap().requests.is_empty());
    queue
        .state
        .lock()
        .unwrap()
        .responses
        .push_back((StatusCode::UNAUTHORIZED, "superSecret".into()));
    for _ in 0..2 {
        assert!(!backend
            .health_check()
            .await
            .unwrap_err()
            .to_string()
            .contains("superSecret"));
    }
    assert_eq!(queue.state.lock().unwrap().requests.len(), 1);
}

#[tokio::test]
async fn usenet_queue_throttling_survives_reopen_without_reserving_or_blocking_siblings() {
    for driver in [Sabnzbd, Nzbget] {
        let mut queue = Queue::new(driver).await;
        let cached = queue.driver();
        queue.readable();
        cached.health_check().await.unwrap();
        let backend = queue.driver();
        queue
            .state
            .lock()
            .unwrap()
            .responses
            .push_back((StatusCode::TOO_MANY_REQUESTS, "limited".into()));
        assert!(matches!(
            backend.health_check().await,
            Err(MonarrError::RateLimited {
                retry_after_ms: 123_000
            })
        ));
        assert!(matches!(
            cached.add_transfer(request()).await,
            Err(MonarrError::RateLimited { .. })
        ));
        assert!(backend.list_transfers().await.unwrap().is_empty());
        assert_eq!(queue.state.lock().unwrap().requests.len(), 4);
        let key = backend.throttle_key();
        drop((backend, cached, queue.db));
        queue.db = Database::open(&queue._dir.path().join("test.db")).unwrap();
        queue.cfg.id = "QUEUE-A".into();
        let reloaded = queue.driver();
        assert!(!reloaded.client_version().await.unwrap().reachable);
        assert!(matches!(
            reloaded.add_transfer(request()).await,
            Err(MonarrError::RateLimited { .. })
        ));
        assert_eq!(queue.state.lock().unwrap().requests.len(), 4);
        queue.cfg.id = "queue-b".into();
        queue.readable();
        queue.driver().health_check().await.unwrap();
        assert_eq!(queue.state.lock().unwrap().requests.len(), 7);
        // Expiry must permit a normal authenticated read preflight.
        queue.cfg.id = "queue-a".into();
        queue.db.set_kv(&key, &json!(1)).await.unwrap();
        queue.readable();
        queue.driver().health_check().await.unwrap();
        assert_eq!(queue.state.lock().unwrap().requests.len(), 10);
    }
}

#[tokio::test]
async fn two_queues_same_remote_id_route_independently_without_bt() {
    let mut queue = Queue::new(Nzbget).await;
    let a = Arc::new(queue.driver());
    queue.cfg.id = "queue-b".into();
    let b = Arc::new(queue.driver());
    let router = TransferRouter::new(Default::default());
    router.set_backend_enabled_predicate(Arc::new(|kind| kind == TransferBackendKind::Usenet));
    router.register_backend(a.clone()).await;
    router.register_backend(b.clone()).await;
    assert!(router.add_transfer(request()).await.is_err());
    router.set_usenet_default(Some("queue-b".into()));
    queue.readable();
    queue.enqueue(json!({"result":123}));
    queue.readable();
    queue.enqueue(json!({"result":123}));
    let first = router.add_transfer(request()).await.unwrap();
    let mut named = request();
    named.instance_id = Some("queue-a".into());
    let other = router.add_transfer(named).await.unwrap();
    assert_ne!(first.id, other.id);
    assert_eq!(first.instance_id, "queue-b");
    assert_eq!(other.instance_id, "queue-a");
    assert!(b.get_transfer(&other.id).await.unwrap().is_none());
    assert!(a.get_transfer(&first.id).await.unwrap().is_none());
    let mut invalid = request();
    invalid.ratio_limit = Some(0.0);
    assert!(router.add_transfer(invalid).await.is_err());
    assert_eq!(queue.state.lock().unwrap().requests.len(), 8);
}

async fn bind_catalog_owner(queue: &Queue, instance: &str, hash: &str) -> String {
    use monarr_core::{CatalogItem, MediaKind, TransferBinding, TransferBindingState};
    let now = Utc::now();
    let item_id = format!("series-{hash}");
    // Every owner is a different series. Sharing a title or folder would make
    // them duplicate listings, which hold new work for each other.
    let item = CatalogItem {
        id: item_id.clone(),
        kind: MediaKind::Tv,
        title: format!("Night Ferry {hash}"),
        year: None,
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: queue._dir.path().join("tv").join(hash),
        status: "wanted".into(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    };
    queue.db.upsert_catalog_item(&item).await.unwrap();
    let owner = format!("nzb-{hash}");
    let binding = TransferBinding {
        id: owner.clone(),
        info_hash: hash.into(),
        catalog_item_id: item_id,
        node_ids: vec![],
        indexer_id: None,
        release_title: item.title,
        grab_score: None,
        grab_cf_score: 0,
        grab_explanation: json!({}),
        state: TransferBindingState::Snatched,
        hnr_protected: false,
        blocklisted: false,
        blocklist_reason: None,
        created_at: now,
        updated_at: now,
    };
    queue
        .db
        .bind_usenet_intent(instance, &binding)
        .await
        .unwrap();
    owner
}

async fn lost_reply_reconciles_by_marker_without_aliasing_a_shared_remote_id(
    driver: UsenetQueueDriver,
) {
    let remote_id = match driver {
        Sabnzbd => "SABnzbd_nzo_Mixed77",
        Nzbget => "77",
    };
    let accept_reply = || match driver {
        Sabnzbd => json!({"status":true,"nzo_ids":[remote_id]}),
        Nzbget => json!({"result":77,"id":1}),
    };
    let queue_row = |id: &str, marker: &str, status: &str| match driver {
        Sabnzbd => json!({"nzo_id":id,"filename":marker,"cat":"tv","status":status}),
        Nzbget => json!({
            "NZBID": id.parse::<u64>().unwrap(),
            "NZBName": marker,
            "Category": "tv",
            "Status": status,
        }),
    };
    let done_row = |marker: &str, category: &str| match driver {
        Sabnzbd => json!({
            "nzo_id": remote_id,
            "name": marker,
            "category": category,
            "storage": format!("/remote/{marker}"),
            "status": "Completed",
            "loaded": false,
            "fail_message": "",
        }),
        Nzbget => json!({
            "NZBID": 77,
            "NZBName": marker,
            "Category": category,
            "FinalDir": format!("/remote/{marker}"),
            "Status": "SUCCESS/ALL",
        }),
    };
    let (paused, downloading, other_id) = match driver {
        Sabnzbd => ("Paused", "Downloading", "SABnzbd_nzo_Other78"),
        Nzbget => ("PAUSED", "DOWNLOADING", "78"),
    };

    for bound in [false, true] {
        let mut qa = Queue::new(driver).await;
        let mut qb = Queue::new(driver).await;
        qb.cfg.id = "queue-b".into();
        qb.cfg.local_root = qa.cfg.local_root.clone();
        qb.db = qa.db.clone();
        assert_ne!(qa.cfg.url, qb.cfg.url);
        fs::create_dir_all(&qa.cfg.local_root).unwrap();
        let state_a = Arc::clone(&qa.state);
        let state_b = Arc::clone(&qb.state);
        let sent_a = || state_a.lock().unwrap().requests.len();
        let sent_b = || state_b.lock().unwrap().requests.len();
        let (ha, hb) = (usenet_job_id("queue-a", NZB), usenet_job_id("queue-b", NZB));
        assert_ne!(ha, hb);
        let owner = if bound {
            Some(bind_catalog_owner(&qa, "queue-a", &ha).await)
        } else {
            None
        };
        let expected = owner.as_deref();
        let submit = |binding: Option<&str>| {
            let mut req = request();
            req.usenet_binding_id = binding.map(str::to_owned);
            req
        };

        // Queue A accepts the upload, then its acknowledgment is truncated.
        let a = qa.driver();
        qa.readable();
        state_a
            .lock()
            .unwrap()
            .responses
            .push_back((StatusCode::OK, "truncated superSecret".into()));
        let lost = a.add_transfer(submit(expected)).await.unwrap_err();
        assert!(!lost.to_string().contains("superSecret"));
        let unknown = a.jobs().await.unwrap().remove(0);
        assert!(unknown.remote_id.is_none());
        assert_eq!(
            unknown.info.client_state.as_deref(),
            Some("submission_unknown")
        );
        let (ma, generation) = (unknown.marker.clone(), unknown.info.added_at);

        // Queue B is a separate server that assigns the same remote ID.
        let b = qb.driver();
        qb.readable();
        qb.enqueue(accept_reply());
        let accepted = b.add_transfer(request()).await.unwrap();
        assert_eq!(accepted.state, TransferState::Paused);
        let mb = b.jobs().await.unwrap().remove(0).marker;
        assert_ne!(ma, mb);
        assert_eq!(sent_a(), 4);
        assert_eq!(sent_b(), 4);

        // Reopen. Only B holds an accepted receipt and neither retry is sent.
        drop((a, b, qa.db, qb.db));
        qa.db = Database::open(&qa._dir.path().join("test.db")).unwrap();
        qb.db = qa.db.clone();
        let a = qa.driver();
        let b = qb.driver();
        assert!(a.add_transfer(submit(expected)).await.is_err());
        let replay = b.add_transfer(request()).await.unwrap();
        assert_eq!(replay.added_at, accepted.added_at);
        assert_eq!(sent_a() + sent_b(), 8);

        let dir = qa.cfg.local_root.join(&ma);
        fs::create_dir_all(&dir).unwrap();
        let media = dir.join("Show.S01E01.mkv");
        fs::write(&media, b"episode").unwrap();
        let completed_a = done_row(&ma, "tv");
        let wrong_category = done_row(&ma, "movies");

        // Delayed history, B's marker under the shared ID, another category
        // and a repeated marker all stay held. Files at the marker path never
        // substitute for that evidence.
        for (queued, history) in [
            (json!([]), json!([])),
            (json!([queue_row(remote_id, &mb, paused)]), json!([])),
            (json!([]), json!([wrong_category])),
            (
                json!([queue_row(other_id, &ma, paused)]),
                json!([completed_a.clone()]),
            ),
        ] {
            let before = sent_a();
            qa.replies(queued, history);
            assert!(a.poll_delta_completions().await.unwrap().is_empty());
            let held = a.jobs().await.unwrap().remove(0);
            assert!(held.remote_id.is_none() && held.fingerprint.is_none());
            assert_eq!(
                held.info.client_state.as_deref(),
                Some("submission_unknown")
            );
            assert_eq!(held.info.state, TransferState::Checking);
            assert!(held.info.files.is_empty());
            assert!(a.add_transfer(submit(expected)).await.is_err());
            assert_eq!(sent_a(), before + 2);
        }

        // One matching marker, instance and category restores the binding.
        // The first output observation cannot publish by itself.
        qa.replies(json!([]), json!([completed_a.clone()]));
        assert!(a.poll_delta_completions().await.unwrap().is_empty());
        let restored = a.jobs().await.unwrap().remove(0);
        assert_eq!(restored.remote_id.as_deref(), Some(remote_id));
        assert_eq!(restored.marker, ma);
        assert_eq!(restored.info.added_at, generation);
        assert!(restored.fingerprint.is_some() && restored.info.files.is_empty());
        assert_eq!(sent_a() + sent_b(), 18);

        // Each instance sees the other's marker under the shared remote ID.
        // Neither may edit it, and a foreign hash never resolves on the other instance.
        qb.replies(json!([queue_row(remote_id, &ma, paused)]), json!([]));
        let refused = b
            .control_transfer(&hb, TransferAction::Resume, DeletePolicy::TorrentOnly)
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("owner"));
        qa.replies(json!([queue_row(remote_id, &mb, downloading)]), json!([]));
        let refused = a
            .control_transfer(&ha, TransferAction::Pause, DeletePolicy::TorrentOnly)
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("owner"));
        assert!(a
            .control_transfer(&hb, TransferAction::Pause, DeletePolicy::TorrentOnly)
            .await
            .is_err());
        assert_eq!(sent_a() + sent_b(), 22);

        qa.replies(json!([]), json!([completed_a.clone()]));
        qa.replies(json!([]), json!([completed_a.clone()]));
        let done = a.poll_delta_completions().await.unwrap();
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].info_hash, ha);
        assert_eq!(done[0].save_path, media);

        // A's finished output under the shared ID never completes B.
        qb.replies(json!([]), json!([completed_a]));
        assert!(b.poll_delta_completions().await.unwrap().is_empty());
        let other = b.jobs().await.unwrap().remove(0);
        assert_eq!(other.remote_id.as_deref(), Some(remote_id));
        assert_eq!(other.marker, mb);
        assert_eq!(other.info.state, TransferState::Checking);
        assert!(other.fingerprint.is_none() && other.info.files.is_empty());
        assert!(matches!(
            qa.db.usenet_import(&hb).await.unwrap(),
            monarr_db::UsenetImport::Pending
        ));
        assert!(matches!(
            qa.db.usenet_import(&ha).await.unwrap(),
            monarr_db::UsenetImport::Ready(_)
        ));
        assert!(a.get_transfer(&hb).await.unwrap().is_none());
        assert!(b.get_transfer(&ha).await.unwrap().is_none());

        // Only the exact owner replays the reconciled receipt, without a send.
        let replay = a.add_transfer(submit(expected)).await.unwrap();
        assert_eq!(replay.added_at, generation);
        assert_eq!(replay.state, TransferState::Completed);
        assert!(a.add_transfer(submit(Some("other-owner"))).await.is_err());
        if bound {
            assert!(a.add_transfer(request()).await.is_err());
        }

        let assert_wire = |queue: &Queue, expected_len: usize, expected_marker: &str| {
            let wire = queue.state.lock().unwrap();
            assert_eq!(wire.requests.len(), expected_len);
            assert!(wire.responses.is_empty());
            match driver {
                Sabnzbd => {
                    assert!(wire.requests.iter().all(|(_, _, body)| {
                        body.starts_with("mode=version&")
                            || body.starts_with("mode=queue&")
                            || body.starts_with("mode=history&")
                            || body.contains("name=\"mode\"\r\n\r\naddfile\r\n")
                    }));
                    let uploads: Vec<&str> = wire
                        .requests
                        .iter()
                        .filter(|(_, _, body)| body.contains("name=\"mode\"\r\n\r\naddfile\r\n"))
                        .map(|(_, _, body)| body.as_str())
                        .collect();
                    assert_eq!(uploads.len(), 1);
                    assert!(uploads[0]
                        .contains(&format!("name=\"nzbname\"\r\n\r\n{expected_marker}\r\n")));
                }
                Nzbget => {
                    let calls: Vec<Value> = wire
                        .requests
                        .iter()
                        .map(|(_, _, body)| serde_json::from_str(body).unwrap())
                        .collect();
                    assert!(calls.iter().all(|call| matches!(
                        call["method"].as_str(),
                        Some("version" | "listgroups" | "history" | "append")
                    )));
                    let uploads: Vec<&str> = calls
                        .iter()
                        .filter(|call| call["method"] == "append")
                        .map(|call| call["params"][6].as_str().unwrap())
                        .collect();
                    assert_eq!(uploads, [expected_marker]);
                }
            }
        };
        assert_wire(&qa, 20, &ma);
        assert_wire(&qb, 8, &mb);
    }
}

#[tokio::test]
async fn nzbget_lost_reply_reconciles_by_marker_without_aliasing_a_shared_remote_id() {
    lost_reply_reconciles_by_marker_without_aliasing_a_shared_remote_id(Nzbget).await;
}

#[tokio::test]
async fn sab_lost_reply_reconciles_by_marker_without_aliasing_a_shared_remote_id() {
    lost_reply_reconciles_by_marker_without_aliasing_a_shared_remote_id(Sabnzbd).await;
}

#[test]
fn shared_mount_archive_only_and_symlinks_are_not_outputs() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("marker");
    fs::create_dir(&dir).unwrap();
    fs::write(root.path().join("unrelated.mkv"), b"valid").unwrap();
    fs::write(dir.join("archive.rar"), b"rar").unwrap();
    assert!(files::inventory(root.path(), root.path().to_owned(), "marker").is_err());
    assert!(files::inventory(root.path(), dir.clone(), "marker").is_err());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(root.path().join("unrelated.mkv"), dir.join("link.mkv"))
            .unwrap();
        assert!(files::inventory(root.path(), dir, "marker").is_err());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn sab_storage_requires_stable_scope_live_history_and_the_original_mount() {
    let queue = Queue::new(Sabnzbd).await;
    let root = &queue.cfg.local_root;
    fs::create_dir_all(root).unwrap();
    let backend = queue.driver();
    queue.readable();
    queue.enqueue(json!({"status":true,"nzo_ids":["one"]}));
    let added = backend.add_transfer(request()).await.unwrap();
    let marker = backend.jobs().await.unwrap().remove(0).marker;
    let dir = root.join(&marker);
    let path = dir.join("E01.mkv");
    fs::create_dir(&dir).unwrap();
    fs::write(&path, b"media").unwrap();
    let directory = json!({"nzo_id":"one","name":marker,"category":"tv","status":"Completed",
        "loaded":false,"fail_message":"","storage":format!("/remote/{marker}")});
    let mut single = directory.clone();
    single["storage"] = json!(format!("/remote/{marker}/E01.mkv"));

    // Both names resolve to exactly the same file and inode. Narrowing
    // requires another observation. Widening must discard the pending proof.
    let mut previous = None;
    for (row, widened) in [
        (&directory, false),
        (&single, false),
        (&directory, true),
        (&single, false),
    ] {
        let before = queue.state.lock().unwrap().requests.len();
        queue.replies(json!([]), json!([row]));
        assert!(backend.poll_delta_completions().await.unwrap().is_empty());
        assert_eq!(queue.state.lock().unwrap().requests.len(), before + 2);
        let job = backend.jobs().await.unwrap().remove(0);
        if widened {
            assert!(job.fingerprint.is_none());
            assert_eq!(
                job.info.client_state.as_deref(),
                Some("awaiting_confirmation")
            );
            assert!(job.info.error_message.unwrap().contains("single-file"));
        } else {
            assert!(job.fingerprint.is_some() && job.fingerprint != previous);
        }
        previous = job.fingerprint;
    }

    // Replace just the mount. The whole original job directory and all
    // its files retain their inode numbers in the replacement.
    let offline = root.with_file_name("offline");
    let detach = || {
        fs::rename(root, &offline).unwrap();
        fs::create_dir(root).unwrap();
        fs::rename(offline.join(&marker), &dir).unwrap();
    };
    let restore = || {
        fs::rename(&dir, offline.join(&marker)).unwrap();
        fs::remove_dir(root).unwrap();
        fs::rename(&offline, root).unwrap();
    };
    detach();
    queue.replies(json!([]), json!([single]));
    assert!(backend.poll_delta_completions().await.unwrap().is_empty());
    let held = backend.jobs().await.unwrap().remove(0);
    assert!(held.fingerprint.is_none());
    assert!(held.info.error_message.unwrap().contains("mount"));
    restore();

    // A vanished final history row cannot become an offline receipt.
    queue.replies(json!([]), json!([single]));
    assert!(backend.poll_delta_completions().await.unwrap().is_empty());
    queue.replies(json!([]), json!([single]));
    queue.replies(json!([]), json!([]));
    assert!(backend.poll_delta_completions().await.unwrap().is_empty());
    assert!(backend.jobs().await.unwrap()[0].fingerprint.is_none());
    assert!(matches!(
        queue.db.usenet_import(&added.id).await.unwrap(),
        monarr_db::UsenetImport::Pending
    ));
    drop(backend);
    let backend = queue.driver();
    let sibling = dir.join("unrelated.mkv");
    fs::write(&sibling, b"foreign").unwrap();
    queue.replies(json!([]), json!([single]));
    assert!(backend.poll_delta_completions().await.unwrap().is_empty());
    queue.replies(json!([]), json!([single]));
    queue.replies(json!([]), json!([single]));
    let done = backend.poll_delta_completions().await.unwrap();
    assert_eq!(done.len(), 1);
    let info = backend.get_transfer(&added.id).await.unwrap().unwrap();
    assert_eq!(info.files.len(), 1);
    assert_eq!(info.files[0].path, path);

    // Library hardlinks created after the receipt do not invalidate it.
    // The original mount is still required, even with identical bytes.
    let count = queue.state.lock().unwrap().requests.len();
    fs::hard_link(&path, root.with_file_name("library.mkv")).unwrap();
    detach();
    assert!(crate::recheck_verified_output(&queue.db, &info, None)
        .await
        .is_err());
    restore();
    crate::recheck_verified_output(&queue.db, &info, None)
        .await
        .unwrap();
    assert!(backend.poll_delta_completions().await.unwrap().is_empty());
    assert_eq!(queue.state.lock().unwrap().requests.len(), count);
    assert_eq!(fs::read(sibling).unwrap(), b"foreign");
}

#[tokio::test]
async fn sab_single_file_grant_cannot_expand_after_reopen() {
    let queue = Queue::new(Sabnzbd).await;
    let root = &queue.cfg.local_root;
    fs::create_dir_all(root).unwrap();
    let backend = queue.driver();
    queue.readable();
    queue.enqueue(json!({"status":true,"nzo_ids":["one"]}));
    let added = backend.add_transfer(request()).await.unwrap();
    let marker = backend.jobs().await.unwrap().remove(0).marker;
    let dir = root.join(&marker);
    let e01 = dir.join("E01.mkv");
    let e02 = dir.join("E02.mkv");
    fs::create_dir(&dir).unwrap();
    fs::write(&e01, b"episode-one").unwrap();
    let directory = json!({"nzo_id":"one","name":marker,"category":"tv","status":"Completed",
        "loaded":false,"fail_message":"","storage":format!("/remote/{marker}")});
    let mut single = directory.clone();
    single["storage"] = json!(format!("/remote/{marker}/E01.mkv"));

    queue.replies(json!([]), json!([single]));
    assert!(backend.poll_delta_completions().await.unwrap().is_empty());
    let first = backend.jobs().await.unwrap().remove(0);
    assert!(first.fingerprint.is_some());
    assert!(first.info.files.is_empty());

    drop(backend);
    let backend = queue.driver();
    fs::write(&e02, b"unrelated").unwrap();

    let mut redirected = single.clone();
    redirected["storage"] = json!(format!("/remote/{marker}/E02.mkv"));
    for row in [&directory, &directory, &directory, &redirected, &redirected] {
        queue.replies(json!([]), json!([row]));
        assert!(backend.poll_delta_completions().await.unwrap().is_empty());
        let info = backend.get_transfer(&added.id).await.unwrap().unwrap();
        assert_ne!(info.state, TransferState::Completed);
        assert_eq!(info.client_state.as_deref(), Some("awaiting_confirmation"));
        assert!(info
            .error_message
            .as_deref()
            .unwrap()
            .contains("single-file"));
        assert!(info.files.is_empty());
        assert!(queue.db.usenet_content_fingerprint(&info).await.is_err());
        assert!(matches!(
            queue.db.usenet_import(&added.id).await.unwrap(),
            monarr_db::UsenetImport::Pending
        ));
        assert_eq!(fs::read(&e02).unwrap(), b"unrelated");
    }
    assert!(queue.state.lock().unwrap().responses.is_empty());
    queue.replies(json!([]), json!([single]));
    assert!(backend.poll_delta_completions().await.unwrap().is_empty());
    queue.replies(json!([]), json!([single]));
    queue.replies(json!([]), json!([single]));
    let completed = backend.poll_delta_completions().await.unwrap();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].save_path, e01);
    let info = backend.get_transfer(&added.id).await.unwrap().unwrap();
    assert_eq!(info.state, TransferState::Completed);
    assert_eq!(info.files.len(), 1);
    assert_eq!(info.files[0].path, e01);
    assert!(matches!(
        queue.db.usenet_import(&added.id).await.unwrap(),
        monarr_db::UsenetImport::Ready(_)
    ));
    assert_eq!(fs::read(&e02).unwrap(), b"unrelated");
}

#[cfg(unix)]
#[test]
fn ordinary_inventory_refuses_borrowed_links_and_restarts_after_same_stamp_rewrite() {
    use std::os::unix::fs::{symlink, MetadataExt};
    for single in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("marker");
        fs::create_dir(&dir).unwrap();
        let foreign = root.path().join("other.mkv");
        let media = dir.join("clip.mkv");
        fs::write(&foreign, b"other").unwrap();
        let target = if single { &media } else { &dir };
        let inspect = |before: Option<&str>| {
            files::local_inventory(root.path(), target.clone(), "marker", before, || false)
        };
        symlink(&foreign, &media).unwrap();
        assert!(inspect(None).is_err());
        fs::remove_file(&media).unwrap();
        fs::hard_link(&foreign, &media).unwrap();
        assert!(inspect(None).is_err());
        fs::remove_file(&media).unwrap();

        fs::write(&media, b"first").unwrap();
        let initial = inspect(None).unwrap();
        let original = &initial.observed[0];
        let ctime = |m: &fs::Metadata| (m.ctime(), m.ctime_nsec());
        fs::write(&media, b"later").unwrap();
        let file = fs::File::options().write(true).open(&media).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            file.set_modified(original.modified().unwrap()).unwrap();
            if ctime(&file.metadata().unwrap()) != ctime(original) {
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let revised = inspect(Some(&initial.fingerprint)).unwrap();
        assert_eq!(revised.observed[0].ino(), original.ino());
        assert_eq!(
            revised.observed[0].modified().unwrap(),
            original.modified().unwrap()
        );
        assert_ne!(revised.fingerprint, initial.fingerprint);
        assert!(revised.local_content_sha256.is_none());
        let stable = inspect(Some(&revised.fingerprint)).unwrap();
        assert!(stable.local_content_sha256.is_some());
        assert_eq!(fs::read(foreign).unwrap(), b"other");
    }
}

#[test]
fn usenet_inventory_rechecks_late_episode_without_widening_single_file_scope() {
    for single in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("marker");
        fs::create_dir(&dir).unwrap();
        let first = dir.join("E01.mkv");
        let late = dir.join("E02.mkv");
        fs::write(&first, vec![7; 256 * 1024 + 1]).unwrap();
        let target = if single { &first } else { &dir };
        let inspect = |previous: Option<&str>, cancelled: &mut dyn FnMut() -> bool| {
            files::local_inventory(root.path(), target.clone(), "marker", previous, cancelled)
        };
        let initial = inspect(None, &mut || false).unwrap();
        assert!(initial.local_content_sha256.is_none());
        let mut reads = 0;
        let interrupted = inspect(Some(&initial.fingerprint), &mut || {
            reads += 1;
            reads == 2
        });
        assert!(interrupted.is_err());
        assert_eq!(reads, 2);
        let mut checks = 0;
        let raced = inspect(Some(&initial.fingerprint), &mut || {
            checks += 1;
            if checks == 2 {
                // E01 has an open handle and its first 256 KiB were read.
                fs::write(&late, b"late").unwrap();
            }
            false
        });
        assert!(checks > 2);
        let settled = if single {
            // SAB explicitly identified E01 only. Never adopt its sibling.
            let one = raced.unwrap();
            assert_eq!(one.files.len(), 1);
            one
        } else {
            assert!(raced.is_err());
            let updated = inspect(Some(&initial.fingerprint), &mut || false).unwrap();
            assert_ne!(updated.fingerprint, initial.fingerprint);
            assert!(updated.local_content_sha256.is_none());
            let pack = inspect(Some(&updated.fingerprint), &mut || false).unwrap();
            assert_eq!(pack.files.len(), 2);
            assert_eq!(pack.files[1].path, late);
            pack
        };
        assert_eq!(settled.files[0].path, first);
        let replay = crate::verified_output_fingerprint(&TransferInfo {
            save_path: settled.directory,
            files: settled.files,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(settled.local_content_sha256, Some(replay));
        assert_eq!(fs::read(late).unwrap(), b"late");
    }
}

#[test]
fn verified_handoff_only_reads_declared_media_and_rechecks_content() {
    use monarr_usenet::handoff::{VerifiedMedia, VerifiedOutput};
    use sha2::{Digest, Sha256};
    let root = tempfile::tempdir().unwrap();
    let hash = usenet_job_id("usenet", NZB);
    let output = VerifiedOutput {
        version: 1,
        info_hash: hash.clone(),
        generation: 7,
        files: vec![VerifiedMedia {
            path: "verified-0123456789abcdef/season/clip.mkv".into(),
            sha256: hex::encode(Sha256::digest(b"data")),
            size: 4,
        }],
    };
    let dir = root.path().join(output.directory(&hash).unwrap());
    let path = dir.join(&output.files[0].path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, b"data").unwrap();
    fs::write(dir.join("other.mkv"), b"unrelated").unwrap();
    let cancel = CancellationToken::new();
    let read = |previous: Option<&str>| {
        files::verified_inventory(root.path(), &hash, &output, previous, &cancel)
    };
    let first = read(None).unwrap();
    let second = read(Some(&first.fingerprint)).unwrap();
    assert_eq!(second.files.len(), 1);
    assert_eq!(second.files[0].path, path);
    assert_eq!(second.fingerprint, first.fingerprint);
    let manifest = TransferInfo {
        save_path: second.directory.clone(),
        files: second.files.clone(),
        ..Default::default()
    };
    assert_eq!(
        crate::verified_output_fingerprint(&manifest).unwrap(),
        second.fingerprint
    );

    // A stable size and mtime must never substitute for the native digest.
    let original_time = fs::metadata(&path).unwrap().modified().unwrap();
    fs::write(&path, b"evil").unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(original_time)
        .unwrap();
    assert_ne!(
        crate::verified_output_fingerprint(&manifest).unwrap(),
        second.fingerprint
    );
    let wrong = read(None).unwrap();
    assert!(read(Some(&wrong.fingerprint)).is_err());
    fs::write(&path, b"data").unwrap();
    let restored = read(None).unwrap();
    cancel.cancel();
    assert!(read(Some(&restored.fingerprint)).is_err());

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let moved = dir.join("real");
        let parent = path.parent().unwrap();
        fs::rename(parent, &moved).unwrap();
        symlink(&moved, parent).unwrap();
        assert!(files::verified_inventory(
            root.path(),
            &hash,
            &output,
            None,
            &CancellationToken::new()
        )
        .is_err());
    }
}

#[tokio::test]
async fn verified_handoff_rechecks_authority_after_hash_before_offline_receipt() {
    use monarr_usenet::handoff::{VerifiedMedia, VerifiedOutput};
    use sha2::{Digest, Sha256};
    for driver in [Sabnzbd, Nzbget] {
        let mut queue = Queue::new(driver).await;
        queue.cfg.verified_handoff = true;
        fs::create_dir_all(&queue.cfg.local_root).unwrap();
        queue.readable();
        queue.enqueue(match driver {
            Sabnzbd => json!({"status":true, "nzo_ids":["SABnzbd_nzo_12"]}),
            Nzbget => json!({"result":12,"id":1}),
        });
        let client = queue.driver();
        let added = client.add_transfer(request()).await.unwrap();
        let job = client.jobs().await.unwrap().remove(0);
        let history = match driver {
            Sabnzbd => json!([{"nzo_id":"SABnzbd_nzo_12","name":job.marker,"category":"tv",
                "status":"Completed","fail_message":"","loaded":false}]),
            Nzbget => {
                json!([{"NZBID":12,"NZBName":job.marker,"Category":"tv","Status":"SUCCESS/ALL"}])
            }
        };
        let bytes = vec![17u8; 256 * 1024 + 7];
        let proof = VerifiedOutput {
            version: 1,
            info_hash: usenet_job_id("usenet", NZB),
            generation: 7,
            files: vec![VerifiedMedia {
                path: "Show.S01E01.mkv".into(),
                size: bytes.len() as u64,
                sha256: hex::encode(Sha256::digest(&bytes)),
            }],
        };
        let dir = queue
            .cfg
            .local_root
            .join(proof.directory(&proof.info_hash).unwrap());
        fs::create_dir_all(&dir).unwrap();
        let media = dir.join(&proof.files[0].path);
        fs::write(&media, &bytes).unwrap();
        let unrelated = dir.join("foreign.mkv");
        fs::write(&unrelated, b"unrelated").unwrap();
        let reply = |output: &VerifiedOutput| match driver {
            Sabnzbd => json!({"output":output}),
            Nzbget => json!({"result":output,"id":1}),
        };
        drop(client);
        for attempt in ["generation", "digest", "revoked", "restored"] {
            // Reload after each interruption, including credential suspension.
            let client = queue.driver();
            queue.replies(json!([]), history.clone());
            queue.enqueue(reply(&proof));
            assert!(client.poll_delta_completions().await.unwrap().is_empty());
            let staged = client.jobs().await.unwrap().remove(0);
            assert!(staged.fingerprint.is_some());
            assert!(staged.info.files.is_empty());

            // The first answer authorizes hashing the same original bytes.
            // Only the post-read proof sees the change. No timing sleeps or
            // synthetic exceptions inside the hash implementation are needed.
            queue.replies(json!([]), history.clone());
            queue.enqueue(reply(&proof));
            let mut fresh = proof.clone();
            match attempt {
                "generation" => fresh.generation += 1,
                "digest" => fresh.files[0].sha256 = "0".repeat(64),
                _ => {}
            }
            if attempt == "revoked" {
                queue
                    .state
                    .lock()
                    .unwrap()
                    .responses
                    .push_back((StatusCode::FORBIDDEN, String::new()));
            } else {
                queue.enqueue(reply(&fresh));
            }
            let done = client.poll_delta_completions().await.unwrap();
            let current = client.jobs().await.unwrap().remove(0);
            assert_eq!(current.remote_id, job.remote_id);
            assert_eq!(current.info.added_at, added.added_at);
            assert_eq!(current.marker, job.marker);
            assert!(queue.state.lock().unwrap().responses.is_empty());
            if attempt == "restored" {
                assert_eq!(done.len(), 1);
                assert_eq!(current.info.files.len(), 1);
                assert_eq!(current.info.files[0].path, media);
            } else {
                assert!(done.is_empty());
                assert_eq!(current.info.state, TransferState::Checking);
                assert!(current.fingerprint.is_none() && current.info.files.is_empty());
                assert!(matches!(
                    queue.db.usenet_import(&added.id).await.unwrap(),
                    monarr_db::UsenetImport::Pending
                ));
            }
        }
        let count = queue.state.lock().unwrap().requests.len();
        drop(queue.db);
        let db = Database::open(&queue._dir.path().join("test.db")).unwrap();
        let offline = UsenetQueueBackend::new(queue.cfg.clone(), db.clone()).unwrap();
        for _ in 0..2 {
            assert!(offline.poll_delta_completions().await.unwrap().is_empty());
            let saved = offline.get_transfer(&added.id).await.unwrap().unwrap();
            assert_eq!(saved.state, TransferState::Completed);
            crate::recheck_verified_output(&db, &saved, None)
                .await
                .unwrap();
        }
        assert_eq!(fs::read(media).unwrap(), bytes);
        assert_eq!(fs::read(unrelated).unwrap(), b"unrelated");
        let state = queue.state.lock().unwrap();
        assert_eq!(state.requests.len(), count);
        assert_eq!(count, 4 + 4 * 7);
        for (_, _, body) in &state.requests[4..] {
            match driver {
                Sabnzbd => assert!(["mode=queue&", "mode=history&", "mode=monarr_output&"]
                    .iter()
                    .any(|mode| body.starts_with(mode))),
                Nzbget => assert!(matches!(
                    serde_json::from_str::<Value>(body).unwrap()["method"].as_str(),
                    Some("listgroups" | "history" | "monarr.output")
                )),
            }
        }
    }
}

#[tokio::test]
async fn verified_handoff_never_falls_back_to_a_directory_on_mode_change() {
    let mut queue = Queue::new(Sabnzbd).await;
    queue.cfg.verified_handoff = true;
    let backend = queue.driver();
    queue.readable();
    queue.enqueue(json!({"status":true, "nzo_ids":["SABnzbd_nzo_12"]}));
    let added = backend.add_transfer(request()).await.unwrap();
    let job = backend.jobs().await.unwrap().remove(0);
    let dir = queue.cfg.local_root.join(&job.marker);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("unexpected.mkv"), b"other").unwrap();
    let history = json!([{
        "nzo_id": "SABnzbd_nzo_12", "status": "Completed", "category": "tv",
        "name": job.marker, "storage": format!("/remote/{}",job.marker),
        "fail_message": "", "loaded": false
    }]);
    for enabled in [true, false, false] {
        queue.cfg.verified_handoff = enabled;
        queue.replies(json!([]), history.clone());
        let client = queue.driver();
        assert!(client.poll_delta_completions().await.unwrap().is_empty());
        let info = client
            .get_transfer(&added.info_hash)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(info.client_state.as_deref(), Some("awaiting_confirmation"));
        assert!(info.files.is_empty());
    }
}

#[tokio::test]
async fn ordinary_submission_refuses_verified_handoff_reinterpretation_on_mode_change() {
    for driver in [Sabnzbd, Nzbget] {
        let mut queue = Queue::new(driver).await;
        let backend = queue.driver();
        queue.readable();
        queue.enqueue(match driver {
            Sabnzbd => json!({"status":true, "nzo_ids":["SABnzbd_nzo_12"]}),
            Nzbget => json!({"result":12, "id":1}),
        });
        let added = backend.add_transfer(request()).await.unwrap();
        let job = backend.jobs().await.unwrap().remove(0);
        let dir = queue.cfg.local_root.join(&job.marker);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("unexpected.mkv"), b"other").unwrap();
        let with_dest = match driver {
            Sabnzbd => json!({
                "nzo_id": "SABnzbd_nzo_12", "status": "Completed", "category": "tv",
                "name": job.marker, "storage": format!("/remote/{}", job.marker),
                "fail_message": "", "loaded": false
            }),
            Nzbget => json!({
                "NZBID": 12, "NZBName": job.marker, "Category": "tv",
                "FinalDir": format!("/remote/{}", job.marker),
                "Status": "SUCCESS/ALL", "UnpackStatus": "SUCCESS"
            }),
        };
        let mut without_dest = with_dest.clone();
        if let Some(obj) = without_dest.as_object_mut() {
            obj.remove(if driver == Sabnzbd {
                "storage"
            } else {
                "FinalDir"
            });
        }

        queue.cfg.verified_handoff = true;
        let client = queue.driver();
        assert!(client.add_transfer(request()).await.is_err());
        for row in [with_dest, without_dest] {
            queue.replies(json!([]), json!([row]));
            assert!(client.poll_delta_completions().await.unwrap().is_empty());
            let info = client
                .get_transfer(&added.info_hash)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(info.state, TransferState::Checking);
            assert_eq!(info.client_state.as_deref(), Some("awaiting_confirmation"));
            assert!(info
                .error_message
                .as_deref()
                .unwrap()
                .contains("inconsistent"));
            assert!(info.files.is_empty());
            assert!(matches!(
                queue.db.usenet_import(&added.info_hash).await.unwrap(),
                monarr_db::UsenetImport::Pending
            ));
        }
        assert!(queue.state.lock().unwrap().responses.is_empty());
    }
}

#[tokio::test]
async fn public_version_cannot_authorize_sends_and_control_requires_exact_readback() {
    let queue = Queue::new(Sabnzbd).await;
    let backend = queue.driver();
    queue.enqueue(json!({"version":"5.1.3"}));
    queue.enqueue(json!({"queue":{"slots":[]}}));
    queue.enqueue(json!({"status":false,"error":"access denied superSecret"}));
    for _ in 0..2 {
        assert!(backend.add_transfer(request()).await.is_err());
    }
    assert!(backend.jobs().await.unwrap().is_empty());
    assert_eq!(queue.state.lock().unwrap().requests.len(), 3);
    let backend = queue.driver();
    queue.readable();
    queue.enqueue(json!({"status":true,"nzo_ids":["abc"]}));
    let info = backend.add_transfer(request()).await.unwrap();
    let marker = backend.jobs().await.unwrap()[0].marker.clone();
    let paused = json!({"nzo_id":"abc","filename":marker,"cat":"tv","status":"Paused"});
    let active = json!({"nzo_id":"abc","filename":marker,"cat":"tv","status":"Downloading"});
    let foreign = json!({"nzo_id":"abc","filename":"foreign","cat":"tv","status":"Unexpected"});
    let resume =
        || backend.control_transfer(&info.id, TransferAction::Resume, DeletePolicy::TorrentOnly);
    queue.replies(json!([paused, foreign]), json!([]));
    assert!(resume().await.is_err());
    queue.replies(json!([paused]), json!([]));
    queue.enqueue(json!({"status":true,"nzo_ids":["abc"]}));
    queue.replies(json!([paused]), json!([]));
    assert!(resume().await.is_err());
    assert_eq!(
        backend.jobs().await.unwrap()[0].info.state,
        TransferState::Checking
    );
    queue.replies(json!([paused]), json!([]));
    queue.enqueue(json!({}));
    queue.replies(json!([active]), json!([]));
    resume().await.unwrap();
    queue.replies(json!([active]), json!([]));
    resume().await.unwrap();
    assert_eq!(
        backend.jobs().await.unwrap()[0].info.state,
        TransferState::Downloading
    );
    let state = queue.state.lock().unwrap();
    assert_eq!(
        state
            .requests
            .iter()
            .filter(|r| r.2.contains("name=resume"))
            .count(),
        2
    );
    assert!(state.responses.is_empty());
}

#[tokio::test]
async fn nzbget_large_progress_warning_and_hidden_duplicate_are_distinct() {
    let queue = Queue::new(Nzbget).await;
    let backend = queue.driver();
    queue.readable();
    queue.enqueue(json!({"result":71}));
    let info = backend.add_transfer(request()).await.unwrap();
    let marker = backend.jobs().await.unwrap().remove(0).marker;
    let mut row = json!({"NZBID":71,"NZBName":marker,"Category":"tv","Status":"DOWNLOADING",
        "FileSizeHi":2,"FileSizeLo":0,"RemainingSizeHi":1,"RemainingSizeLo":0});
    queue.replies(json!([row]), json!([]));
    assert!(backend.poll_delta_completions().await.unwrap().is_empty());
    assert_eq!(
        backend
            .get_transfer(&info.id)
            .await
            .unwrap()
            .unwrap()
            .progress,
        0.5
    );
    row["RemainingSizeLo"] = json!(4294967296u64);
    row["RemainingSizeHi"] = json!(0);
    row["FileSizeHi"] = json!(4);
    queue.replies(json!([row]), json!([]));
    assert!(backend.poll_delta_completions().await.unwrap().is_empty());
    assert_eq!(
        backend
            .get_transfer(&info.id)
            .await
            .unwrap()
            .unwrap()
            .progress,
        0.5
    );
    for status in ["QS_QUEUED", "QS_EXECUTING", "POST_UNPACK_RENAMING"] {
        row["Status"] = json!(status);
        queue.replies(json!([row]), json!([]));
        assert!(backend.poll_delta_completions().await.unwrap().is_empty());
        let observed = backend.get_transfer(&info.id).await.unwrap().unwrap();
        assert_eq!(observed.state, TransferState::Checking);
        assert_eq!(observed.client_state.as_deref(), Some(status));
        assert!(observed.error_message.is_none());
    }
    for (key, value) in [
        ("Deleted", json!(true)),
        ("DeleteStatus", json!("DUPE")),
        ("MarkStatus", json!("GOOD")),
        ("Kind", json!("DUP")),
        (
            "ScriptStatuses",
            json!([{"Status":"FAILURE","Name":"superSecret"}]),
        ),
    ] {
        let mut contradictory = row.clone();
        contradictory["Status"] = json!("SUCCESS/ALL");
        contradictory[key] = value;
        queue.replies(json!([]), json!([contradictory]));
        assert!(backend.poll_delta_completions().await.unwrap().is_empty());
        let observed = backend.get_transfer(&info.id).await.unwrap().unwrap();
        assert_eq!(
            observed.client_state.as_deref(),
            Some("awaiting_confirmation"),
            "{key}"
        );
    }
    row["Log"] = json!(["superSecret"]);
    for (status, state, reason) in [
        ("WARNING/HEALTH", TransferState::Checking, "health"),
        ("WARNING/SPACE", TransferState::Checking, "space"),
        ("WARNING/PASSWORD", TransferState::Checking, "password"),
        ("WARNING/SCRIPT", TransferState::Checking, "script"),
        ("WARNING/superSecret", TransferState::Checking, "ambiguous"),
        ("DELETED/superSecret", TransferState::Checking, "ambiguous"),
        ("FAILURE/superSecret", TransferState::Checking, "ambiguous"),
        ("SUCCESS/UNPACK", TransferState::Checking, "ambiguous"),
        ("DELETED/DUPE", TransferState::Error, "duplicate"),
    ] {
        row["Status"] = json!(status);
        row["UnpackStatus"] = json!(true);
        queue.replies(json!([]), json!([row]));
        assert!(backend.poll_delta_completions().await.unwrap().is_empty());
        let observed = backend.get_transfer(&info.id).await.unwrap().unwrap();
        assert_eq!(observed.state, state);
        assert!(observed.error_message.unwrap().contains(reason));
        assert!(observed.files.is_empty());
        let job = backend.jobs().await.unwrap().remove(0);
        assert!(!job
            .checkpoint()
            .unwrap()
            .to_string()
            .contains("superSecret"));
    }
}

#[tokio::test]
async fn sab_contradictory_auth_error_does_not_reissue_the_submission() {
    let queue = Queue::new(Sabnzbd).await;
    queue.readable();
    queue.enqueue(json!({"status":false,"error":"API key refused","nzo_ids":["accepted"]}));
    assert!(queue.driver().add_transfer(request()).await.is_err());
    let fresh = queue.driver();
    assert!(fresh.add_transfer(request()).await.is_err());
    let receipt = fresh.jobs().await.unwrap().remove(0);
    assert_eq!(
        receipt.info.client_state.as_deref(),
        Some("submission_unknown")
    );
    assert_eq!(queue.state.lock().unwrap().requests.len(), 4);
    queue.replies(
        json!([{"nzo_id":"accepted","filename":receipt.marker,"cat":"tv","status":"Paused"}]),
        json!([]),
    );
    assert!(fresh.poll_delta_completions().await.unwrap().is_empty());
    assert_eq!(
        fresh.jobs().await.unwrap()[0].remote_id.as_deref(),
        Some("accepted")
    );
}

#[tokio::test]
async fn both_queue_grants_deny_public_version_only_and_read_only_submissions() {
    let request_kinds = |driver: UsenetQueueDriver, queue: &Queue| -> Vec<&'static str> {
        let state = queue.state.lock().unwrap();
        assert!(state.responses.is_empty());
        state
            .requests
            .iter()
            .map(|(path, _, body)| {
                assert!(!path.contains("superSecret"));
                match driver {
                    Sabnzbd => {
                        if body.starts_with("mode=version&") {
                            "version"
                        } else if body.starts_with("mode=queue&") {
                            "queue"
                        } else if body.starts_with("mode=history&") {
                            "history"
                        } else {
                            "other"
                        }
                    }
                    Nzbget => match serde_json::from_str::<Value>(body).unwrap()["method"].as_str()
                    {
                        Some("version") => "version",
                        Some("listgroups") => "queue",
                        Some("history") => "history",
                        _ => "other",
                    },
                }
            })
            .collect()
    };

    for driver in [Sabnzbd, Nzbget] {
        let mut ro_q = Queue::new(driver).await;
        ro_q.cfg.id = "queue-b".into();
        ro_q.cfg.read_only = true;
        let ro = ro_q.driver();
        ro_q.readable();
        ro.health_check().await.unwrap();
        let ro_err = ro.add_transfer(request()).await.unwrap_err();
        assert!(!ro_err.to_string().contains("superSecret"));
        assert!(ro.jobs().await.unwrap().is_empty());

        for (stage, status) in [
            ("queue", StatusCode::UNAUTHORIZED),
            ("history", StatusCode::FORBIDDEN),
        ] {
            let denied_q = Queue::new(driver).await;
            assert_ne!(denied_q.cfg.url, ro_q.cfg.url);
            let backend = denied_q.driver();
            denied_q.enqueue(match driver {
                Sabnzbd => json!({"version":"5.1.3"}),
                Nzbget => json!({"id":1,"result":"26.3"}),
            });
            if stage == "history" {
                denied_q.enqueue(match driver {
                    Sabnzbd => json!({"queue":{"slots":[]}}),
                    Nzbget => json!({"result":[],"id":1}),
                });
            }
            denied_q
                .state
                .lock()
                .unwrap()
                .responses
                .push_back((status, "superSecret".into()));

            for _ in 0..2 {
                let err = backend.add_transfer(request()).await.unwrap_err();
                assert!(!err.to_string().contains("superSecret"));
            }
            let err = backend.health_check().await.unwrap_err();
            assert!(!err.to_string().contains("superSecret"));
            assert!(backend.jobs().await.unwrap().is_empty());

            let expected = if stage == "queue" {
                vec!["version", "queue"]
            } else {
                vec!["version", "queue", "history"]
            };
            assert_eq!(request_kinds(driver, &denied_q), expected);

            // Read-only sibling remains independently usable while denied peer is suspended.
            ro_q.readable();
            ro.health_check().await.unwrap();
            let ro_err = ro.add_transfer(request()).await.unwrap_err();
            assert!(!ro_err.to_string().contains("superSecret"));
            assert!(ro.jobs().await.unwrap().is_empty());
        }

        assert_eq!(
            request_kinds(driver, &ro_q),
            vec![
                "version", "queue", "history", "version", "queue", "history", "version", "queue",
                "history",
            ]
        );
    }
}

#[tokio::test]
async fn ordinary_confirmation_holds_rotated_category_route_or_binding_and_preserves_sibling() {
    for driver in [Sabnzbd, Nzbget] {
        let mut queue = Queue::new(driver).await;
        queue.cfg.categories.push("movies".into());
        fs::create_dir_all(&queue.cfg.local_root).unwrap();
        let client = queue.driver();

        let add_job = |tag: &str, id: i64, bound: bool| {
            let queue = &queue;
            let client = &client;
            let tag = tag.to_owned();
            async move {
                let raw = std::str::from_utf8(NZB)
                    .unwrap()
                    .replace("Show", &format!("Show{tag}"));
                let hash = usenet_job_id(&queue.cfg.id, raw.as_bytes());
                let binding_id = if bound {
                    Some(bind_catalog_owner(queue, &queue.cfg.id, &hash).await)
                } else {
                    None
                };
                if !client
                    .reads_verified
                    .load(std::sync::atomic::Ordering::Acquire)
                {
                    queue.readable();
                }
                queue.enqueue(match driver {
                    Sabnzbd => json!({"status": true, "nzo_ids": [id.to_string()]}),
                    Nzbget => json!({"id": 1, "result": id}),
                });
                let mut req = request();
                req.category = Some("tv".into());
                req.source = TransferSource::NzbBytes(raw.into_bytes());
                req.usenet_binding_id = binding_id;
                let added = client.add_transfer(req).await.unwrap();
                let job = client
                    .jobs()
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|j| j.info.info_hash == added.id)
                    .unwrap();
                let dir = queue.cfg.local_root.join(&job.marker);
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join("clip.mkv"), b"abcdef").unwrap();
                let dest = format!("/remote/{}", job.marker);
                let row = match driver {
                    Sabnzbd => json!({
                        "nzo_id": id.to_string(),
                        "name": job.marker,
                        "category": "tv",
                        "storage": dest,
                        "status": "Completed",
                        "loaded": false,
                        "fail_message": ""
                    }),
                    Nzbget => json!({
                        "NZBID": id,
                        "NZBName": job.marker,
                        "Category": "tv",
                        "FinalDir": dest,
                        "Status": "SUCCESS/ALL",
                        "UnpackStatus": "SUCCESS"
                    }),
                };
                (added.id, job, row)
            }
        };

        // 1) Unchanged two-observation control.
        let (ctrl_hash, _, ctrl_row) = add_job("Ctrl", 41, false).await;
        queue.replies(json!([]), json!([ctrl_row]));
        assert!(client.poll_delta_completions().await.unwrap().is_empty());
        queue.replies(json!([]), json!([ctrl_row]));
        queue.replies(json!([]), json!([ctrl_row]));
        let done = client.poll_delta_completions().await.unwrap();
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].info_hash, ctrl_hash);
        assert!(matches!(
            queue.db.usenet_import(&ctrl_hash).await.unwrap(),
            monarr_db::UsenetImport::Ready(_)
        ));

        // 2) Category, route, and binding revision changes between Poll 1 and Poll 2
        //    hold only the rotated job, preserve its sibling, and cannot reconfirm
        //    from stale in-memory/checkpoint evidence when restored.
        for kind in ["category", "route", "binding"] {
            let bound = kind == "binding";
            let base_id = match kind {
                "category" => 50,
                "route" => 60,
                _ => 70,
            };
            let (target_hash, target_job, target_row) =
                add_job(&format!("{kind}T"), base_id, bound).await;
            let (sibling_hash, _, sibling_row) =
                add_job(&format!("{kind}S"), base_id + 1, false).await;

            // Poll 1: both observe Completed output and stage fingerprint.
            queue.replies(json!([]), json!([target_row, sibling_row]));
            assert!(client.poll_delta_completions().await.unwrap().is_empty());
            let staged = client
                .jobs()
                .await
                .unwrap()
                .into_iter()
                .find(|j| j.info.info_hash == target_hash)
                .unwrap();
            assert!(staged.fingerprint.is_some());

            // Deterministically mutate DB for target only.
            if kind == "binding" {
                use monarr_core::{CatalogItem, MediaKind};
                let now = Utc::now();
                let other_item = CatalogItem {
                    id: "other-series".into(),
                    kind: MediaKind::Tv,
                    title: "Other Ferry".into(),
                    year: None,
                    external_id: None,
                    monitored: true,
                    quality_profile: "default".into(),
                    root_path: queue._dir.path().join("tv-other"),
                    status: "wanted".into(),
                    metadata_json: json!({}),
                    created_at: now,
                    updated_at: now,
                };
                queue.db.upsert_catalog_item(&other_item).await.unwrap();
            }
            let h = target_hash.clone();
            let orig_route = target_job.route_digest.clone().unwrap();
            queue
                .db
                .with_conn(move |conn| {
                    match kind {
                        "category" => {
                            conn.execute(
                                "UPDATE usenet_jobs
                                 SET checkpoint=json_set(checkpoint,'$.submitted_category','tv','$.info.category','movies')
                                 WHERE info_hash=?1",
                                [&h],
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        }
                        "route" => {
                            conn.execute(
                                "UPDATE usenet_jobs
                                 SET checkpoint=json_set(checkpoint,'$.route_digest','rotated-route')
                                 WHERE info_hash=?1",
                                [&h],
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        }
                        _ => {
                            conn.execute(
                                "UPDATE transfer_bindings SET catalog_item_id='other-series' WHERE info_hash=?1",
                                [&h],
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        }
                    }
                    Ok(())
                })
                .await
                .unwrap();

            // Poll 2: preserved sibling completes; target is held and cleared.
            queue.replies(json!([]), json!([target_row, sibling_row]));
            queue.replies(json!([]), json!([sibling_row]));
            let done = client.poll_delta_completions().await.unwrap();
            assert_eq!(done.len(), 1);
            assert_eq!(done[0].info_hash, sibling_hash);
            assert!(matches!(
                queue.db.usenet_import(&sibling_hash).await.unwrap(),
                monarr_db::UsenetImport::Ready(_)
            ));
            assert!(matches!(
                queue.db.usenet_import(&target_hash).await.unwrap(),
                monarr_db::UsenetImport::Pending
            ));
            assert!(client.get_transfer(&sibling_hash).await.unwrap().is_some());
            assert!(client
                .list_transfers()
                .await
                .unwrap()
                .iter()
                .any(|t| t.info_hash == sibling_hash));
            let held = if kind == "route" {
                assert!(client.get_transfer(&target_hash).await.unwrap().is_none());
                assert!(!client
                    .jobs()
                    .await
                    .unwrap()
                    .iter()
                    .any(|j| j.info.info_hash == target_hash));
                let held = queue
                    .db
                    .usenet_checkpoints(&queue.cfg.id)
                    .await
                    .unwrap()
                    .into_iter()
                    .filter_map(|row| serde_json::from_value::<Job>(row).ok())
                    .find(|j| j.info.info_hash == target_hash)
                    .unwrap_or_else(|| panic!("expected held job for {kind}"));
                assert_eq!(held.route_digest.as_deref(), Some("rotated-route"));
                held
            } else {
                client
                    .jobs()
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|j| j.info.info_hash == target_hash)
                    .unwrap_or_else(|| panic!("expected held job for {kind}"))
            };
            assert_eq!(held.info.state, TransferState::Checking);
            assert!(held.fingerprint.is_none());
            assert!(held.local_content_sha256.is_none());

            // Restore DB input: target cannot confirm on a single observation.
            let h = target_hash.clone();
            queue
                .db
                .with_conn(move |conn| {
                    match kind {
                        "category" => {
                            conn.execute(
                                "UPDATE usenet_jobs
                                 SET checkpoint=json_set(checkpoint,'$.info.category','tv')
                                 WHERE info_hash=?1",
                                [&h],
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        }
                        "route" => {
                            conn.execute(
                                "UPDATE usenet_jobs
                                 SET checkpoint=json_set(checkpoint,'$.route_digest',?2)
                                 WHERE info_hash=?1",
                                monarr_db::rusqlite::params![h, orig_route],
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        }
                        _ => {
                            let restored_item = format!("series-{h}");
                            conn.execute(
                                "UPDATE transfer_bindings SET catalog_item_id=?2 WHERE info_hash=?1",
                                monarr_db::rusqlite::params![h, restored_item],
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        }
                    }
                    Ok(())
                })
                .await
                .unwrap();
            queue.replies(json!([]), json!([target_row]));
            assert!(client.poll_delta_completions().await.unwrap().is_empty());
            queue.replies(json!([]), json!([target_row]));
            queue.replies(json!([]), json!([target_row]));
            let restored = client.poll_delta_completions().await.unwrap();
            assert_eq!(restored.len(), 1);
            assert_eq!(restored[0].info_hash, target_hash);
        }

        // 3) Mid-Poll-2 DB binding change during confirm_ordinary holds target
        //    even after Poll 2's initial observation & file hash succeeded.
        let (mid_hash, _, mid_row) = add_job("MidBind", 80, true).await;
        let (sib_hash, _, sib_row) = add_job("MidSib", 81, false).await;
        queue.replies(json!([]), json!([mid_row, sib_row]));
        assert!(client.poll_delta_completions().await.unwrap().is_empty());

        queue.replies(json!([]), json!([mid_row, sib_row]));
        queue.replies(json!([]), json!([mid_row, sib_row]));
        let hook_db = queue.db.clone();
        let hook_hash = mid_hash.clone();
        let mut calls = 0usize;
        *queue.on_response.lock().await = Some(Box::new(move |_body| {
            calls += 1;
            let db = hook_db.clone();
            let h = hook_hash.clone();
            Box::pin(async move {
                // Fire on the confirm_ordinary observations_for_ids call (3rd HTTP call in Poll 2).
                if calls == 3 {
                    db.with_conn(move |conn| {
                        conn.execute(
                            "UPDATE transfer_bindings SET blocklisted=1 WHERE info_hash=?1",
                            [&h],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                        Ok(())
                    })
                    .await
                    .unwrap();
                }
            })
        }));
        let done = client.poll_delta_completions().await.unwrap();
        *queue.on_response.lock().await = None;
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].info_hash, sib_hash);
        assert!(matches!(
            queue.db.usenet_import(&mid_hash).await.unwrap(),
            monarr_db::UsenetImport::Pending
        ));
        let held = client
            .jobs()
            .await
            .unwrap()
            .into_iter()
            .find(|j| j.info.info_hash == mid_hash)
            .unwrap();
        assert_eq!(held.info.state, TransferState::Checking);
        assert!(held.fingerprint.is_none());
        assert!(held.local_content_sha256.is_none());
        assert!(queue.state.lock().unwrap().responses.is_empty());
    }
}

#[tokio::test]
async fn ordinary_confirmation_holds_ambiguous_binding_and_preserves_sibling() {
    use monarr_core::{CatalogItem, MediaKind};

    for driver in [Sabnzbd, Nzbget] {
        let queue = Queue::new(driver).await;
        fs::create_dir_all(&queue.cfg.local_root).unwrap();
        let client = queue.driver();

        let add_job = |tag: &str, id: i64, bound: bool| {
            let queue = &queue;
            let client = &client;
            let tag = tag.to_owned();
            async move {
                let raw = std::str::from_utf8(NZB)
                    .unwrap()
                    .replace("Show", &format!("Show{tag}"));
                let hash = usenet_job_id(&queue.cfg.id, raw.as_bytes());
                let binding_id = if bound {
                    Some(bind_catalog_owner(queue, &queue.cfg.id, &hash).await)
                } else {
                    None
                };
                if !client
                    .reads_verified
                    .load(std::sync::atomic::Ordering::Acquire)
                {
                    queue.readable();
                }
                queue.enqueue(match driver {
                    Sabnzbd => json!({"status": true, "nzo_ids": [id.to_string()]}),
                    Nzbget => json!({"id": 1, "result": id}),
                });
                let mut req = request();
                req.category = Some("tv".into());
                req.source = TransferSource::NzbBytes(raw.into_bytes());
                req.usenet_binding_id = binding_id;
                let added = client.add_transfer(req).await.unwrap();
                let job = client
                    .jobs()
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|j| j.info.info_hash == added.id)
                    .unwrap();
                let dir = queue.cfg.local_root.join(&job.marker);
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join("clip.mkv"), b"abcdef").unwrap();
                let dest = format!("/remote/{}", job.marker);
                let row = match driver {
                    Sabnzbd => json!({
                        "nzo_id": id.to_string(),
                        "name": job.marker,
                        "category": "tv",
                        "storage": dest,
                        "status": "Completed",
                        "loaded": false,
                        "fail_message": ""
                    }),
                    Nzbget => json!({
                        "NZBID": id,
                        "NZBName": job.marker,
                        "Category": "tv",
                        "FinalDir": dest,
                        "Status": "SUCCESS/ALL",
                        "UnpackStatus": "SUCCESS"
                    }),
                };
                (added.id, row)
            }
        };

        let (target_hash, target_row) = add_job("AmbTarget", 82, true).await;
        let (sibling_hash, sibling_row) = add_job("AmbSibling", 83, false).await;

        // Poll 1: both observe Completed output and stage fingerprint.
        queue.replies(json!([]), json!([target_row, sibling_row]));
        assert!(client.poll_delta_completions().await.unwrap().is_empty());

        // Seed a distinct valid CatalogItem and add a second binding for the same info_hash.
        let now = Utc::now();
        let other_item = CatalogItem {
            id: "other-series".into(),
            kind: MediaKind::Tv,
            title: "Other Ferry".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: queue._dir.path().join("tv-other"),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        queue.db.upsert_catalog_item(&other_item).await.unwrap();
        let h = target_hash.clone();
        let extra_id = format!("nzb-other-{target_hash}");
        let stamp = now.to_rfc3339();
        queue
            .db
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO transfer_bindings (id, info_hash, catalog_item_id, release_title, created_at, updated_at)
                     VALUES (?1, ?2, 'other-series', 'Other Ferry', ?3, ?3)",
                    monarr_db::rusqlite::params![extra_id, h, stamp],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .unwrap();

        // Poll 2: preserved sibling completes; ambiguous target is held and cleared.
        queue.replies(json!([]), json!([target_row, sibling_row]));
        queue.replies(json!([]), json!([sibling_row]));
        let done = client.poll_delta_completions().await.unwrap();
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].info_hash, sibling_hash);
        assert!(matches!(
            queue.db.usenet_import(&sibling_hash).await.unwrap(),
            monarr_db::UsenetImport::Ready(_)
        ));
        assert!(matches!(
            queue.db.usenet_import(&target_hash).await.unwrap(),
            monarr_db::UsenetImport::Pending
        ));
        let held = client
            .jobs()
            .await
            .unwrap()
            .into_iter()
            .find(|j| j.info.info_hash == target_hash)
            .unwrap();
        assert_eq!(held.info.state, TransferState::Checking);
        assert!(held
            .info
            .error_message
            .as_deref()
            .unwrap()
            .contains("ambiguous transfer binding"));
        assert!(held.fingerprint.is_none());
        assert!(held.local_content_sha256.is_none());

        // Removing the duplicate binding restores single ownership; target still needs 2 observations.
        let extra_id = format!("nzb-other-{target_hash}");
        queue
            .db
            .with_conn(move |conn| {
                conn.execute("DELETE FROM transfer_bindings WHERE id=?1", [&extra_id])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .unwrap();
        queue.replies(json!([]), json!([target_row]));
        assert!(client.poll_delta_completions().await.unwrap().is_empty());
        queue.replies(json!([]), json!([target_row]));
        queue.replies(json!([]), json!([target_row]));
        let restored = client.poll_delta_completions().await.unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].info_hash, target_hash);
        assert!(queue.state.lock().unwrap().responses.is_empty());
    }
}

#[tokio::test]
async fn ordinary_nzbget_holds_withdrawn_processing_grant_before_receipt_and_preserves_sibling() {
    use monarr_core::{UsenetJobEdit, UsenetJobOperation};

    let queue = Queue::new(Nzbget).await;
    fs::create_dir_all(&queue.cfg.local_root).unwrap();
    let client = queue.driver();

    let add_nzbget = |tag: &str, id: i64| {
        let queue = &queue;
        let client = &client;
        let tag = tag.to_owned();
        async move {
            let raw = std::str::from_utf8(NZB)
                .unwrap()
                .replace("Show", &format!("Show{tag}"));
            if !client
                .reads_verified
                .load(std::sync::atomic::Ordering::Acquire)
            {
                queue.readable();
            }
            queue.enqueue(json!({"id": 1, "result": id}));
            let mut req = request();
            req.source = TransferSource::NzbBytes(raw.into_bytes());
            let added = client.add_transfer(req).await.unwrap();
            let job = client
                .jobs()
                .await
                .unwrap()
                .into_iter()
                .find(|j| j.info.info_hash == added.id)
                .unwrap();
            let dir = queue.cfg.local_root.join(&job.marker);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("clip.mkv"), b"abcdef").unwrap();
            (added.id, job)
        }
    };

    let (target_hash, target_job) = add_nzbget("ProcTarget", 91).await;
    let (sibling_hash, sibling_job) = add_nzbget("ProcSibling", 92).await;

    let failed = json!({
        "ID": 91, "NZBID": 91, "Name": target_job.marker, "NZBName": target_job.marker,
        "DupeKey": target_job.marker, "Kind": "NZB", "URL": "", "Category": "tv",
        "NZBFilename": format!("{}.nzb", target_job.marker),
        "DestDir": format!("/remote/{}", target_job.marker), "FinalDir": "",
        "FileCount": 1, "FileSizeHi": 0, "FileSizeLo": 6, "RemainingFileCount": 0,
        "RetryData": true, "TotalArticles": 1, "SuccessArticles": 1, "FailedArticles": 0,
        "Health": 1000, "Deleted": false, "DeleteStatus": "NONE", "MarkStatus": "NONE",
        "ExParStatus": "NONE", "ParStatus": "NONE", "MoveStatus": "NONE",
        "ScriptStatus": "NONE", "ScriptStatuses": [],
        "Parameters": [{"Name": "*Unpack:", "Value": "yes"}],
        "UnpackStatus": "FAILURE", "Status": "FAILURE/UNPACK", "HistoryTime": 1780000000
    });
    queue.replies(json!([]), json!([failed]));
    assert!(client.poll_delta_completions().await.unwrap().is_empty());

    let mut running = failed.clone();
    running["Status"] = json!("UNPACKING");
    running["UnpackStatus"] = json!("NONE");
    for key in ["ActiveDownloads", "RemainingSizeLo", "RemainingSizeHi"] {
        running[key] = json!(0);
    }
    queue.enqueue(json!({"result": "26.3", "id": 1}));
    queue.replies(json!([]), json!([failed]));
    queue.enqueue(json!({"result": true, "id": 1}));
    queue.replies(json!([running]), json!([]));
    client
        .queue_job(
            &target_hash,
            Some(UsenetJobEdit {
                generation: target_job.info.added_at,
                remote_id: target_job.remote_id.clone(),
                operation: UsenetJobOperation::RetryProcessing,
            }),
        )
        .await
        .unwrap();

    let mut target_done = failed.clone();
    target_done["Status"] = json!("SUCCESS/UNPACK");
    target_done["UnpackStatus"] = json!("SUCCESS");
    target_done["HistoryTime"] = json!(1780000001);
    let sibling_done = json!({
        "NZBID": 92, "NZBName": sibling_job.marker, "Category": "tv",
        "FinalDir": format!("/remote/{}", sibling_job.marker),
        "Status": "SUCCESS/ALL", "UnpackStatus": "SUCCESS"
    });

    // Poll 1: both observe completed output.
    queue.replies(json!([]), json!([target_done, sibling_done]));
    assert!(client.poll_delta_completions().await.unwrap().is_empty());

    // Withdraw processing grant in DB between Poll 1 and Poll 2.
    let h = target_hash.clone();
    queue
        .db
        .with_conn(move |conn| {
            conn.execute(
                "UPDATE usenet_jobs
                 SET checkpoint=json_set(checkpoint,'$.processing.claimed',json('false'))
                 WHERE info_hash=?1",
                [&h],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();

    // Poll 2: preserved sibling completes; target is held and cannot confirm.
    queue.replies(json!([]), json!([target_done, sibling_done]));
    queue.replies(json!([]), json!([sibling_done]));
    let done = client.poll_delta_completions().await.unwrap();
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].info_hash, sibling_hash);
    assert!(matches!(
        queue.db.usenet_import(&target_hash).await.unwrap(),
        monarr_db::UsenetImport::Pending
    ));
    let held = client
        .jobs()
        .await
        .unwrap()
        .into_iter()
        .find(|j| j.info.info_hash == target_hash)
        .unwrap();
    assert_eq!(held.info.state, TransferState::Checking);
    assert!(held.fingerprint.is_none());
    assert!(held.local_content_sha256.is_none());

    // Restore processing grant: cannot reconfirm on a single observation; needs 2.
    let h = target_hash.clone();
    queue
        .db
        .with_conn(move |conn| {
            conn.execute(
                "UPDATE usenet_jobs
                 SET checkpoint=json_set(checkpoint,'$.processing.claimed',json('true'))
                 WHERE info_hash=?1",
                [&h],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    queue.replies(json!([]), json!([target_done]));
    assert!(client.poll_delta_completions().await.unwrap().is_empty());
    queue.replies(json!([]), json!([target_done]));
    queue.replies(json!([]), json!([target_done]));
    let restored = client.poll_delta_completions().await.unwrap();
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].info_hash, target_hash);
    assert!(queue.state.lock().unwrap().responses.is_empty());
}

mod edits_test;
