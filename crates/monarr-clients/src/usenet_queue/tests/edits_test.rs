use super::*;
use monarr_core::{QueueEdge, UsenetJobEdit, UsenetJobOperation as Op};

fn cmd(job: &Job, operation: Op) -> UsenetJobEdit {
    UsenetJobEdit {
        generation: job.info.added_at,
        remote_id: job.remote_id.clone(),
        operation,
    }
}
fn version(queue: &Queue) {
    queue.enqueue(match queue.cfg.driver {
        Sabnzbd => json!({"version":"5.1.3"}),
        Nzbget => json!({"result":"26.3","id":1}),
    });
}
async fn prepare(driver: UsenetQueueDriver) -> (Queue, UsenetQueueBackend, Job) {
    let mut queue = Queue::new(driver).await;
    queue.cfg.categories.push("movies".into());
    fs::create_dir_all(&queue.cfg.local_root).unwrap();
    let client = queue.driver();
    queue.readable();
    queue.enqueue(match driver {
        Sabnzbd => json!({"status":true,"nzo_ids":["Mixed"]}),
        Nzbget => json!({"result":29,"id":1}),
    });
    let mut req = request();
    req.category = Some("tv".into());
    client.add_transfer(req).await.unwrap();
    let job = client.jobs().await.unwrap().remove(0);
    (queue, client, job)
}
fn row(job: &Job, priority: i32, cat: &str) -> Value {
    match job.driver {
        Sabnzbd => json!({"nzo_id":"Mixed","filename":job.marker,"cat":cat,"status":"Paused",
            "priority":if priority==1{"High"}else{"Normal"}}),
        Nzbget => {
            json!({"NZBID":29,"NZBName":job.marker,"Category":cat,"Status":"PAUSED","MaxPriority":priority})
        }
    }
}
fn members(queue: &Queue, rev: bool) {
    match queue.cfg.driver {
        Sabnzbd => {
            let mut list = vec![
                json!({"nzf_id":"first","status":"active"}),
                json!({"nzf_id":"second","status":"active"}),
            ];
            if rev {
                list.reverse();
            }
            queue.enqueue(json!({"files":list}));
        }
        Nzbget => {
            let mut list = vec![
                json!({"ID":7,"NZBID":29,"Paused":false}),
                json!({"ID":9,"NZBID":29,"Paused":false}),
            ];
            if rev {
                list.reverse();
            }
            queue.enqueue(json!({"result":list,"id":1}));
        }
    }
}
#[tokio::test]
async fn queue_edit_scopes_order_priority_files_and_category_across_lost_replies() {
    for driver in [Sabnzbd, Nzbget] {
        let (queue, client, job) = prepare(driver).await;
        let hash = &job.info.info_hash;
        let priority = cmd(&job, Op::Priority { value: 1 });
        let mut stale = priority.clone();
        stale.generation -= chrono::Duration::seconds(1);
        assert!(client.queue_job(hash, Some(stale)).await.is_err());
        assert!(client
            .queue_job(
                hash,
                Some(cmd(
                    &job,
                    Op::Category {
                        value: "outside".into()
                    }
                ))
            )
            .await
            .is_err());
        assert_eq!(queue.state.lock().unwrap().requests.len(), 4);
        let mut before = row(&job, 0, "tv");
        let mut after = row(&job, 1, "tv");
        if driver == Sabnzbd {
            before["status"] = json!("Queued");
            after["status"] = json!("Queued");
        }
        version(&queue);
        queue.replies(json!([before]), json!([]));
        queue
            .state
            .lock()
            .unwrap()
            .responses
            .push_back((StatusCode::BAD_GATEWAY, "lost".into()));
        queue.replies(json!([after]), json!([]));
        let report = client.queue_job(hash, Some(priority)).await.unwrap();
        assert_eq!(report["priority"], 1);
        assert!(!report.to_string().contains(&job.marker));

        let sibling = match driver {
            Sabnzbd => {
                json!({"nzo_id":"other","priority":"High","filename":format!("monarr_{}","b".repeat(32)),"cat":"movies","status":"Paused"})
            }
            Nzbget => {
                json!({"NZBID":30,"MaxPriority":1,"NZBName":format!("monarr_{}","b".repeat(32)),"Category":"movies","Status":"PAUSED"})
            }
        };
        version(&queue);
        queue.replies(json!([sibling, after]), json!([]));
        queue.enqueue(json!({"status":true,"result":true}));
        queue.replies(json!([after, sibling]), json!([]));
        let moved = client
            .queue_job(
                hash,
                Some(cmd(
                    &job,
                    Op::Move {
                        position: QueueEdge::Top,
                    },
                )),
            )
            .await
            .unwrap();
        assert_eq!(moved["position"], 0);
        let file_id = if driver == Sabnzbd { "second" } else { "9" };
        version(&queue);
        queue.replies(json!([after]), json!([]));
        members(&queue, false);
        queue.enqueue(json!({"status":true,"result":true}));
        queue.replies(json!([after]), json!([]));
        members(&queue, true);
        let moved = client
            .queue_job(
                hash,
                Some(cmd(
                    &job,
                    Op::MoveFile {
                        file_id: file_id.into(),
                        position: QueueEdge::Top,
                    },
                )),
            )
            .await
            .unwrap();
        assert_eq!(moved["files"][0]["id"], file_id);

        version(&queue);
        queue.replies(json!([after]), json!([]));
        queue.enqueue(json!({"status":true,"result":true}));
        queue.replies(json!([]), json!([]));
        let category = cmd(
            &job,
            Op::Category {
                value: "movies".into(),
            },
        );
        assert!(client.queue_job(hash, Some(category)).await.is_err());
        drop(client);
        let restarted = queue.driver();
        assert_eq!(
            restarted.jobs().await.unwrap()[0]
                .pending_category
                .as_deref(),
            Some("movies")
        );
        queue.replies(json!([row(&job, 1, "movies")]), json!([]));
        assert!(restarted.poll_delta_completions().await.unwrap().is_empty());
        let receipt = restarted.jobs().await.unwrap().remove(0);
        assert_eq!(receipt.info.category.as_deref(), Some("movies"));
        assert_eq!(receipt.submitted_category.as_deref(), Some("tv"));
        assert!(receipt.pending_category.is_none());
        let state = queue.state.lock().unwrap();
        assert!(state.responses.is_empty());
        let requests = state
            .requests
            .iter()
            .map(|t| t.2.as_str())
            .collect::<Vec<_>>();
        let verbs = match driver {
            Sabnzbd => [
                "name=priority",
                "mode=switch",
                "mode=move_nzf_bulk",
                "mode=change_cat",
            ],
            Nzbget => [
                "GroupSetPriority",
                "GroupMoveTop",
                "FileMoveTop",
                "GroupSetCategory",
            ],
        };
        for verb in verbs {
            let calls: Vec<_> = requests.iter().filter(|body| body.contains(verb)).collect();
            assert_eq!(calls.len(), 1, "{verb}");
            if driver == Sabnzbd {
                assert!(calls[0].contains("value=Mixed"));
            } else {
                let wire: Value = serde_json::from_str(calls[0]).unwrap();
                assert_eq!(
                    wire["params"][2],
                    if verb == "FileMoveTop" {
                        json!([9])
                    } else {
                        json!([29])
                    }
                );
            }
        }
    }
}

#[tokio::test]
async fn queue_edit_rejects_foreign_members_and_unverified_changes() {
    let (queue, client, job) = prepare(Nzbget).await;
    let hash = &job.info.info_hash;
    let before = row(&job, 0, "tv");
    version(&queue);
    queue.replies(json!([before]), json!([]));
    queue.enqueue(json!({"result":[{"ID":9,"NZBID":30,"Paused":false}]}));
    let edit = cmd(
        &job,
        Op::PauseFile {
            file_id: "9".into(),
        },
    );
    assert!(client.queue_job(hash, Some(edit.clone())).await.is_err());
    assert!(queue
        .state
        .lock()
        .unwrap()
        .requests
        .iter()
        .all(|r| !r.2.contains("editqueue")));
    version(&queue);
    queue.replies(json!([before]), json!([]));
    members(&queue, false);
    queue.enqueue(json!({"result":true}));
    queue.replies(json!([before]), json!([]));
    members(&queue, false);
    assert!(client.queue_job(hash, Some(edit)).await.is_err());
    assert_eq!(
        queue
            .state
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|r| r.2.contains("FilePause"))
            .count(),
        1
    );
    let mut redirected = queue.cfg.clone();
    redirected.url.push_str("different/");
    let changed = UsenetQueueBackend::new(redirected, queue.db.clone()).unwrap();
    assert!(changed.queue_job(hash, None).await.is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn queue_mount_replacement_holds_before_confirmation_and_offline_replay() {
    for driver in [Sabnzbd, Nzbget] {
        let (queue, client, job) = prepare(driver).await;
        let hash = &job.info.info_hash;
        let marker = &job.marker;
        let root = &queue.cfg.local_root;
        let old = root.with_extension("old");
        let dir = root.join(marker);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("A.mkv"), b"abcdef").unwrap();
        let dest = format!("/remote/{marker}");
        let completed = match driver {
            Sabnzbd => json!({"nzo_id":"Mixed","name":marker,"category":"tv","storage":dest,
                "status":"Completed","loaded":false,"fail_message":""}),
            Nzbget => json!({"NZBID":29,"NZBName":marker,"Category":"tv","FinalDir":dest,
                "Status":"SUCCESS/ALL","UnpackStatus":"SUCCESS"}),
        };
        let replace = || {
            fs::rename(root, &old).unwrap();
            fs::create_dir(root).unwrap();
            // The file and the directory immediately containing it keep their inodes.
            fs::rename(old.join(marker), &dir).unwrap();
        };
        let restore = || {
            fs::rename(&dir, old.join(marker)).unwrap();
            fs::remove_dir(root).unwrap();
            fs::rename(&old, root).unwrap();
        };
        queue.replies(json!([]), json!([completed]));
        assert!(client.poll_delta_completions().await.unwrap().is_empty());
        replace();
        for _ in 0..2 {
            queue.replies(json!([]), json!([completed]));
            assert!(client.poll_delta_completions().await.unwrap().is_empty());
            let held = client.get_transfer(hash).await.unwrap().unwrap();
            assert!(held.error_message.unwrap_or_default().contains("mount"));
        }
        restore();
        for n in [0, 1] {
            queue.replies(json!([]), json!([completed]));
            if n == 1 {
                queue.replies(json!([]), json!([completed]));
            }
            assert_eq!(client.poll_delta_completions().await.unwrap().len(), n);
        }
        let info = client.get_transfer(hash).await.unwrap().unwrap();
        crate::recheck_verified_output(&queue.db, &info, None)
            .await
            .unwrap();
        replace();
        assert!(queue.db.usenet_import(hash).await.is_err());
        assert!(crate::recheck_verified_output(&queue.db, &info, None)
            .await
            .is_err());
        restore();
        crate::recheck_verified_output(&queue.db, &info, None)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn queue_edit_inspection_and_owned_file_pause_require_readback() {
    let (queue, client, job) = prepare(Nzbget).await;
    let hash = &job.info.info_hash;
    let before = row(&job, 0, "tv");
    version(&queue);
    queue.replies(json!([before]), json!([]));
    members(&queue, false);
    let report = client.queue_job(hash, None).await.unwrap();
    assert_eq!(report["files"][1]["paused"], false);
    assert_eq!(report["generation"], json!(job.info.added_at));
    assert_eq!(report["remote_id"], "29");
    assert!(!report.to_string().contains(&job.marker));
    version(&queue);
    queue.replies(json!([before]), json!([]));
    members(&queue, false);
    let foreign = cmd(
        &job,
        Op::PauseFile {
            file_id: "8".into(),
        },
    );
    assert!(client.queue_job(hash, Some(foreign)).await.is_err());
    assert_eq!(queue.state.lock().unwrap().requests.len(), 12);
    version(&queue);
    queue.replies(json!([before]), json!([]));
    members(&queue, false);
    queue.enqueue(json!({"result":true}));
    queue.replies(json!([before]), json!([]));
    queue.enqueue(
        json!({"result":[{"ID":7,"NZBID":29,"Paused":false},{"ID":9,"NZBID":29,"Paused":true}]}),
    );
    let edit = cmd(
        &job,
        Op::PauseFile {
            file_id: "9".into(),
        },
    );
    let report = client.queue_job(hash, Some(edit)).await.unwrap();
    assert_eq!(report["files"][1]["paused"], true);
    let state = queue.state.lock().unwrap();
    let commands = state
        .requests
        .iter()
        .filter(|r| r.2.contains("editqueue"))
        .collect::<Vec<_>>();
    assert_eq!(commands.len(), 1);
    assert_eq!(
        serde_json::from_str::<Value>(&commands[0].2).unwrap()["params"],
        json!(["FilePause", "", [9]])
    );
}

#[tokio::test]
async fn queue_edit_paused_sab_never_sends_an_implicit_resume() {
    let (queue, client, job) = prepare(Sabnzbd).await;
    let hash = &job.info.info_hash;
    let paused = row(&job, 0, "tv");
    version(&queue);
    queue.replies(json!([paused]), json!([]));
    members(&queue, false);
    let view = client.queue_job(hash, None).await.unwrap();
    let actions = view["actions"].as_array().unwrap();
    assert!(actions.contains(&json!("resume")));
    for action in ["priority", "category"] {
        assert!(!actions.contains(&json!(action)));
    }
    for op in [
        Op::Priority { value: 1 },
        Op::Category {
            value: "movies".into(),
        },
    ] {
        version(&queue);
        queue.replies(json!([paused]), json!([]));
        let error = client
            .queue_job(hash, Some(cmd(&job, op)))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("resume a paused SABnzbd job"));
    }
    let state = queue.state.lock().unwrap();
    assert_eq!(state.requests.len(), 14);
    assert!(state.requests.iter().all(|q| !q.2.contains("name=priority")
        && !q.2.contains("mode=change_cat")
        && !q.2.contains("name=resume")));
    assert!(state.responses.is_empty());
}

async fn failed_unpack() -> (Queue, UsenetQueueBackend, Job, Value) {
    let (queue, client, job) = prepare(Nzbget).await;
    let dir = queue.cfg.local_root.join(&job.marker);
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("pack.rar"), b"packed").unwrap();
    let history = json!({
        "ID":29, "NZBID":29, "Name":job.marker, "NZBName":job.marker, "DupeKey":job.marker,
        "Kind":"NZB", "URL":"", "Category":"tv", "NZBFilename":format!("{}.nzb",job.marker),
        "DestDir":format!("/remote/{}",job.marker), "FinalDir":"",
        "FileCount":1, "FileSizeHi":0, "FileSizeLo":6, "RemainingFileCount":0, "RetryData":true,
        "TotalArticles":1, "SuccessArticles":1, "FailedArticles":0, "Health":1000,
        "Deleted":false, "DeleteStatus":"NONE", "MarkStatus":"NONE", "ExParStatus":"NONE",
        "ParStatus":"NONE", "MoveStatus":"NONE", "ScriptStatus":"NONE", "ScriptStatuses":[],
        "Parameters":[{"Name":"*Unpack:","Value":"yes"}], "UnpackStatus":"FAILURE",
        "Status":"FAILURE/UNPACK", "HistoryTime":1780000000
    });
    queue.replies(json!([]), json!([history]));
    assert!(client.poll_delta_completions().await.unwrap().is_empty());
    let failed = client.jobs().await.unwrap().remove(0);
    assert_eq!(failed.info.state, TransferState::Error);
    (queue, client, failed, history)
}

#[tokio::test]
async fn queue_edit_retry_processing_requires_readback_and_never_replays_after_restart() {
    for lost_status in [
        Some("UNPACKING"),
        Some("MOVING"),
        Some("POST_UNPACK_RENAMING"),
        None,
    ] {
        let (mut queue, client, job, mut history) = failed_unpack().await;
        let hash = &job.info.info_hash;
        queue.enqueue(json!({"result":30,"id":1}));
        let mut sibling_req = request();
        sibling_req.source = TransferSource::NzbBytes(
            br#"<nzb><file subject="Show.S02"><segments><segment bytes="6" number="1">segment@example.org</segment></segments></file></nzb>"#
                .to_vec(),
        );
        sibling_req.category = Some("tv".into());
        client.add_transfer(sibling_req).await.unwrap();
        let sibling = client
            .jobs()
            .await
            .unwrap()
            .into_iter()
            .find(|j| j.info.info_hash != *hash)
            .unwrap();
        let sibling_hash = &sibling.info.info_hash;
        let sibling_dir = queue.cfg.local_root.join(&sibling.marker);
        fs::create_dir(&sibling_dir).unwrap();
        fs::write(sibling_dir.join("Show.S02E01.mkv"), b"sibling").unwrap();
        let sibling_history = json!({
            "ID":30, "NZBID":30, "Name":sibling.marker, "NZBName":sibling.marker, "DupeKey":sibling.marker,
            "Kind":"NZB", "URL":"", "Category":"tv", "NZBFilename":format!("{}.nzb", sibling.marker),
            "DestDir":format!("/remote/{}", sibling.marker), "FinalDir":format!("/remote/{}", sibling.marker),
            "FileCount":1, "FileSizeHi":0, "FileSizeLo":6, "RemainingFileCount":0, "RetryData":true,
            "TotalArticles":1, "SuccessArticles":1, "FailedArticles":0, "Health":1000,
            "Deleted":false, "DeleteStatus":"NONE", "MarkStatus":"NONE", "ExParStatus":"NONE",
            "ParStatus":"NONE", "MoveStatus":"NONE", "ScriptStatus":"NONE", "ScriptStatuses":[],
            "Parameters":[{"Name":"*Unpack:","Value":"yes"}], "UnpackStatus":"SUCCESS",
            "Status":"SUCCESS/UNPACK", "HistoryTime":1780000002
        });
        let edit = cmd(&job, Op::RetryProcessing);
        version(&queue);
        queue.replies(json!([]), json!([history, sibling_history]));
        let details = client.queue_job(hash, None).await.unwrap();
        assert_eq!(details["actions"], json!(["retry_processing"]));
        assert_eq!(details["client_state"], "FAILURE/UNPACK");
        assert_eq!(
            details["state_reason"],
            "external client failed to unpack the archive"
        );
        assert!(!details.to_string().contains(&job.marker));
        version(&queue);
        queue.replies(json!([]), json!([history, sibling_history]));
        if let Some(status) = lost_status {
            queue
                .state
                .lock()
                .unwrap()
                .responses
                .push_back((StatusCode::BAD_GATEWAY, "lost".into()));
            let mut running = history.clone();
            running["Status"] = json!(status);
            running["UnpackStatus"] = json!("NONE");
            for key in ["ActiveDownloads", "RemainingSizeLo", "RemainingSizeHi"] {
                running[key] = json!(0);
            }
            queue.replies(json!([running]), json!([sibling_history]));
            let view = client.queue_job(hash, Some(edit.clone())).await.unwrap();
            assert_eq!(view["state"], "checking");
            assert_eq!(view["actions"], json!([]));
            assert_eq!(view["client_state"], status);
            assert!(view["state_reason"].is_null());
        } else {
            // A positive reply and unchanged failed history prove nothing.
            queue.enqueue(json!({"id":1,"result":true}));
            queue.replies(json!([]), json!([history, sibling_history]));
            assert!(client.queue_job(hash, Some(edit.clone())).await.is_err());
        }
        let sibling_before_restart = client.get_transfer(sibling_hash).await.unwrap().unwrap();
        assert_eq!(sibling_before_restart.state, TransferState::Paused);
        assert!(sibling_before_restart.error_message.is_none());
        assert_eq!(sibling_before_restart.total_bytes, 6);
        assert_eq!(sibling_before_restart.downloaded_bytes, 0);
        // The fixture and backend share the exclusive SQLite writer.
        drop((client, queue.db));
        queue.db = Database::open(&queue._dir.path().join("test.db")).unwrap();
        let db = queue.db.clone();
        let client = queue.driver();
        assert!(client.queue_job(hash, Some(edit)).await.is_err());
        let before_changed = client
            .jobs()
            .await
            .unwrap()
            .into_iter()
            .find(|j| j.info.info_hash == *hash)
            .unwrap();
        let dir = queue.cfg.local_root.join(&job.marker);
        fs::write(dir.join("Show.S01E01.mkv"), b"unpacked").unwrap();
        history["Status"] = json!("SUCCESS/UNPACK");
        history["UnpackStatus"] = json!("SUCCESS");
        history["HistoryTime"] = json!(1780000001);
        let mut changed = history.clone();
        changed["SuccessArticles"] = json!(0);
        queue.replies(json!([]), json!([changed, sibling_history]));
        queue.replies(json!([]), json!([history, sibling_history]));
        queue.replies(json!([]), json!([history, sibling_history]));
        queue.replies(json!([]), json!([history, sibling_history]));
        queue.replies(json!([]), json!([history, sibling_history]));
        assert!(client.poll_delta_completions().await.unwrap().is_empty());
        let after_changed = client
            .jobs()
            .await
            .unwrap()
            .into_iter()
            .find(|j| j.info.info_hash == *hash)
            .unwrap();
        assert_eq!(
            after_changed.checkpoint().unwrap()["processing"],
            before_changed.checkpoint().unwrap()["processing"]
        );
        assert_eq!(after_changed.info.state, TransferState::Checking);
        assert_eq!(
            after_changed.info.error_message.as_deref(),
            Some("processing retry unconfirmed, inspect the original job")
        );
        let sibling_mid = client.get_transfer(sibling_hash).await.unwrap().unwrap();
        assert_eq!(sibling_mid.state, TransferState::Checking);
        assert_eq!(
            sibling_mid.client_state.as_deref(),
            Some("confirming_output")
        );
        assert!(sibling_mid.error_message.is_none());
        assert_eq!(sibling_mid.total_bytes, 6);
        assert_eq!(sibling_mid.downloaded_bytes, 0);
        let sibling_done = client.poll_delta_completions().await.unwrap();
        assert_eq!(sibling_done.len(), 1);
        assert_eq!(sibling_done[0].info_hash, *sibling_hash);
        let sibling_info = client.get_transfer(sibling_hash).await.unwrap().unwrap();
        assert_eq!(sibling_info.state, TransferState::Completed);
        assert!(sibling_info.error_message.is_none());
        crate::recheck_verified_output(&db, &sibling_info, None)
            .await
            .unwrap();
        let job_done = client.poll_delta_completions().await.unwrap();
        assert_eq!(job_done.len(), 1);
        assert_eq!(job_done[0].info_hash, *hash);
        let info = client.get_transfer(hash).await.unwrap().unwrap();
        assert_eq!(info.state, TransferState::Completed);
        crate::recheck_verified_output(&db, &info, None)
            .await
            .unwrap();
        let state = queue.state.lock().unwrap();
        assert!(state.responses.is_empty());
        let operations: Vec<_> = state
            .requests
            .iter()
            .map(|r| serde_json::from_str::<Value>(&r.2).unwrap())
            .filter(|r| r["method"] == "editqueue" || r["method"] == "append")
            .collect();
        assert_eq!(operations.len(), 3);
        assert_eq!(operations[0]["method"], "append");
        assert_eq!(operations[1]["method"], "append");
        assert_eq!(operations[2]["method"], "editqueue");
        assert_eq!(operations[2]["params"], json!(["HistoryProcess", "", [29]]));
    }
}

#[tokio::test]
async fn queue_edit_retry_processing_refuses_redownload_ambiguity_and_unsafe_targets() {
    let (queue, client, job, history) = failed_unpack().await;
    let hash = &job.info.info_hash;
    let edit = cmd(&job, Op::RetryProcessing);
    let mut stale = edit.clone();
    stale.generation -= chrono::Duration::seconds(1);
    assert!(client.queue_job(hash, Some(stale)).await.is_err());
    let mut foreign = edit.clone();
    foreign.remote_id = Some("30".into());
    assert!(client.queue_job(hash, Some(foreign)).await.is_err());
    queue.enqueue(json!({"id":1,"result":"26.4"}));
    assert!(client.queue_job(hash, Some(edit.clone())).await.is_err());
    for (key, bad) in [
        ("ID", json!(30)),
        ("DupeKey", json!("other")),
        ("Category", json!("movies")),
        ("HistoryTime", json!(1780000001)),
        ("Status", json!("FAILURE/PAR")),
        ("RemainingFileCount", json!(1)),
        ("FailedArticles", json!(1)),
        ("SuccessArticles", Value::Null),
        ("Deleted", json!(true)),
        ("FileSizeLo", json!(7)),
        ("Parameters", json!([{"Name":"custom.py:", "Value":"yes"}])),
        ("DestDir", json!("/remote/shared")),
    ] {
        let mut row = history.clone();
        row[key] = bad;
        version(&queue);
        queue.replies(json!([]), json!([row]));
        assert!(
            client.queue_job(hash, Some(edit.clone())).await.is_err(),
            "{key}"
        );
    }
    version(&queue);
    queue.replies(json!([row(&job, 0, "tv")]), json!([history]));
    assert!(client.queue_job(hash, Some(edit.clone())).await.is_err());
    let dir = queue.cfg.local_root.join(&job.marker);
    fs::write(dir.join("unrelated"), b"keep").unwrap();
    version(&queue);
    queue.replies(json!([]), json!([history]));
    assert!(client.queue_job(hash, Some(edit.clone())).await.is_err());
    fs::remove_file(dir.join("unrelated")).unwrap();
    let previous = hash.clone();
    queue.db.with_conn(move |conn| {
        conn.execute(
            "INSERT INTO external_usenet_submissions(instance_id,info_hash,generation,state,updated_at)
             VALUES('queue-a', ?1, 'older', 'rejected', 'older')", [previous]
        ).unwrap();
        Ok(())
    }).await.unwrap();
    version(&queue);
    queue.replies(json!([]), json!([history]));
    assert!(client.queue_job(hash, Some(edit)).await.is_err());
    {
        let state = queue.state.lock().unwrap();
        assert!(state.responses.is_empty());
        assert!(state.requests.iter().all(|r| !r.2.contains("editqueue")));
    }
}

#[tokio::test]
async fn queue_edit_sab_failed_history_requires_fresh_owner_and_never_retries() {
    let (mut queue, client, job) = prepare(Sabnzbd).await;
    let hash = &job.info.info_hash;
    let history = json!({"nzo_id":"Mixed","name":job.marker,
        "nzb_name":format!("{}.nzb",job.marker),"category":"tv",
        "status":"Failed","retry":true,"loaded":false,"archive":false,"report":"",
        "password":"sensitive","fail_message":"sensitive","stage_log":["sensitive"],
        "path":"/sensitive","storage":"/sensitive"});
    queue.replies(json!([]), json!([history]));
    client.poll_delta_completions().await.unwrap();
    let failed = client.jobs().await.unwrap().remove(0);
    assert_eq!(failed.info.state, TransferState::Error);
    let original = failed.checkpoint().unwrap();
    assert!(!original.to_string().contains("sensitive"));
    for op in [Op::RetryProcessing, Op::Resume] {
        assert!(client.queue_job(hash, Some(cmd(&job, op))).await.is_err());
    }
    assert_eq!(queue.state.lock().unwrap().requests.len(), 6);
    version(&queue);
    queue.replies(json!([]), json!([history]));
    let view = client.queue_job(hash, None).await.unwrap();
    assert_eq!(view["state"], "error");
    assert_eq!(view["remote_id"], "Mixed");
    assert_eq!(view["client_state"], "Failed");
    assert!(view["state_reason"].is_null());
    assert_eq!(view["generation"], json!(job.info.added_at));
    assert_eq!(view["actions"], json!([]));
    assert!(view["files"].is_null());
    assert!(!view.to_string().contains("sensitive"));
    drop(client);
    queue.cfg.read_only = true;
    let client = queue.driver();
    version(&queue);
    queue.replies(json!([]), json!([history]));
    assert_eq!(client.queue_job(hash, None).await.unwrap(), view);
    queue.enqueue(json!({"version":"5.1.4"}));
    assert!(client.queue_job(hash, None).await.is_err());
    for (key, bad) in [
        ("loaded", json!(true)),
        ("nzo_id", json!("replaced")),
        ("name", json!("renamed")),
        ("nzb_name", json!("other.nzb")),
        ("category", json!("movies")),
        ("report", json!("future")),
        ("archive", json!(true)),
        ("status", json!("Extracting")),
    ] {
        let mut changed = history.clone();
        changed[key] = bad;
        version(&queue);
        queue.replies(json!([]), json!([changed]));
        assert!(client.queue_job(hash, None).await.is_err(), "{key}");
    }
    for (active, past) in [
        (json!([]), json!([])),
        (json!([row(&job, 0, "tv")]), json!([history])),
    ] {
        version(&queue);
        queue.replies(active, past);
        assert!(client.queue_job(hash, None).await.is_err());
    }
    queue
        .db
        .with_conn(|conn| {
            conn.execute(
                "UPDATE external_usenet_submissions SET remote_id='other'",
                [],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    version(&queue);
    queue.replies(json!([]), json!([history]));
    assert!(client.queue_job(hash, None).await.is_err());
    assert_eq!(
        client.jobs().await.unwrap()[0].checkpoint().unwrap(),
        original
    );
    let state = queue.state.lock().unwrap();
    assert!(state.responses.is_empty());
    assert!(state.requests[4..].iter().all(|r| matches!(
        r.2.split('&').next(),
        Some("mode=version" | "mode=queue" | "mode=history")
    )));
}
