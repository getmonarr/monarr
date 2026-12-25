//! Authenticated compatibility search through the daemon into one selected queue.
use super::*;
use monarr_core::{
    config::{IndexerConfig, IndexerKind},
    CatalogNode, CatalogNodeKind, NodeStatus, TransferBackend,
};
use std::sync::Mutex as StdMutex;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

const TORRENT_HASH: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const NZB: &str = r#"<nzb><file subject="part-1" poster="fixture"><groups><group>alt.test</group></groups><segments><segment bytes="9" number="1">1@fixture</segment></segments></file></nzb>"#;

#[derive(Default)]
struct Observations {
    unexpected: usize,
    downloads: usize,
    torrent_adds: Vec<String>,
}

async fn serve_fixture(listener: tokio::net::TcpListener, observed: Arc<StdMutex<Observations>>) {
    let base = format!("http://{}", listener.local_addr().unwrap());
    while let Ok((stream, _)) = listener.accept().await {
        let mut conn = BufReader::new(stream);
        let mut first = String::new();
        if conn.read_line(&mut first).await.unwrap() == 0 {
            continue;
        }
        let mut length = 0;
        loop {
            let mut line = String::new();
            if conn.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                break;
            }
            if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = n.trim().parse::<usize>().unwrap();
            }
        }
        assert!(length < 64 * 1024);
        let mut body = vec![0; length];
        conn.read_exact(&mut body).await.unwrap();
        let body = String::from_utf8(body).unwrap();
        let path = first.split_ascii_whitespace().nth(1).unwrap();
        let reply = if path.starts_with("/indexer?") {
            format!(
                r#"<rss><channel><item><title>Night.Ferry.S01E01.1080p.WEB-DL-GRP</title><guid>upstream-private</guid><link>{base}/file?apikey=document-private</link><size>1800000000</size></item></channel></rss>"#
            )
        } else if path.starts_with("/torznab?")
            || path.starts_with("/changed?")
            || path.starts_with("/protected?")
        {
            let tracker = if path.starts_with("/protected?") {
                "&amp;tr=https%3A%2F%2Ftracker.broadcasthe.net%2Fannounce"
            } else {
                ""
            };
            let advertised = if path.starts_with("/changed?") {
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            } else {
                TORRENT_HASH
            };
            format!(
                r#"<rss><channel><item><title>Night.Ferry.S01E02</title><guid>tor-private</guid><link>magnet:?xt=urn:btih:{TORRENT_HASH}{tracker}</link><torznab:attr name="infohash" value="{advertised}" /><size>1800000000</size></item></channel></rss>"#
            )
        } else if path == "/api/v2/torrents/add" {
            observed.lock().unwrap().torrent_adds.push(body);
            json!({"success_count":1,"failure_count":0,"pending_count":0,"added_torrent_ids":[TORRENT_HASH]}).to_string()
        } else if path.starts_with("/api/v2/torrents/info") {
            "[]".to_owned()
        } else if path.starts_with("/api/v2/sync/maindata?rid=") {
            json!({"full_update":true,"rid":1,"torrents":{}}).to_string()
        } else if path == "/api/v2/app/preferences" {
            json!({"current_network_interface":"","current_interface_address":"","anonymous_mode":false}).to_string()
        } else if path == "/api/v2/app/networkInterfaceList" {
            "[]".to_owned()
        } else if path == "/api/v2/transfer/info" {
            json!({"connection_status":"connected"}).to_string()
        } else if path == "/api/v2/app/buildInfo" {
            json!({"libtorrent":"2.0.11"}).to_string()
        } else if path == "/api/v2/app/webapiVersion" {
            "2.16.0".to_owned()
        } else if path == "/api/v2/app/version" {
            "v5.3.1".to_owned()
        } else if path == "/file?apikey=document-private" {
            observed.lock().unwrap().downloads += 1;
            NZB.to_owned()
        } else {
            eprintln!("unexpected request to {}", path.split('?').next().unwrap());
            observed.lock().unwrap().unexpected += 1;
            "{}".into()
        };
        let packet = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
            reply.len()
        );
        conn.write_all(packet.as_bytes()).await.unwrap();
    }
}

async fn verify_prowlarr_history(
    http: &reqwest::Client,
    service: &str,
    release: &Value,
    hash: &str,
) {
    let url = format!("{service}/prowlarr/api/v1/history");
    let get = |path: &str| {
        http.get(format!("{url}{path}"))
            .header("X-Api-Key", "test-web-admin")
    };
    assert_eq!(http.get(&url).send().await.unwrap().status(), 401);
    for bad in [
        "?page=0",
        "?pageSize=1&pageSize=10",
        "?sortKey=title",
        "?eventType=broken",
        "?indexerIds=1,invalid",
        "/since?date=oops",
        "/indexer",
        "/indexer?indexerId=1&indexerId=2",
    ] {
        assert_eq!(get(bad).send().await.unwrap().status(), 400, "{bad}");
    }
    let read = |request: reqwest::RequestBuilder| async move {
        let row = request
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        for sensitive in [
            "private",
            "apikey",
            "http://",
            "test-target",
            QUEUE_TEST_KEY,
            "test-web-admin",
        ] {
            assert!(!row.to_string().contains(sensitive));
        }
        row
    };
    let first = read(get("?page=1&pageSize=1")).await;
    assert_eq!(first["totalRecords"], 2);
    assert_eq!(first["records"].as_array().unwrap().len(), 1);
    let grab = &first["records"][0];
    assert_eq!(grab["eventType"], "releaseGrabbed");
    assert_eq!(grab["downloadId"], hash);
    assert_eq!(grab["data"]["grabTitle"], release["title"]);
    let provider = &release["indexerId"];
    assert_eq!(grab["indexerId"], *provider);
    let second = read(get("?page=2&pageSize=1")).await;
    let search = &second["records"][0];
    assert_eq!(search["eventType"], "indexerQuery");
    assert_eq!(search["data"]["queryResults"], "1");
    assert_ne!(grab["id"], search["id"]);
    let since = read(get("/since").query(&[("date", search["date"].as_str().unwrap())])).await;
    assert_eq!(since, json!([search, grab]));
    assert_eq!(
        read(get(&format!(
            "/indexer?indexerId={provider}&eventType=releaseGrabbed&limit=1"
        )))
        .await,
        json!([grab])
    );
    let filtered = read(get(&format!(
        "?downloadId={hash}&indexerIds={provider}&eventType=1&eventType=2&successful=true"
    )))
    .await;
    assert_eq!(filtered["records"], json!([grab]));
    assert_eq!(read(get("?successful=false")).await["totalRecords"], 0);
    assert_eq!(read(get("?indexerIds=1")).await["totalRecords"], 0);
    let stats_url = format!("{service}/prowlarr/api/v1/indexerstats");
    let stats = |path: &str| {
        http.get(format!("{stats_url}{path}"))
            .header("X-Api-Key", "test-web-admin")
    };
    assert_eq!(http.get(&stats_url).send().await.unwrap().status(), 401);
    for bad in [
        "?protocols=usenet,unknown",
        "?startDate=oops",
        "?tags=7,,9",
        "?indexers=1&indexers=2",
        "?startDate=2026-01-02T00:00:00Z&endDate=2026-01-01T00:00:00Z",
    ] {
        assert_eq!(stats(bad).send().await.unwrap().status(), 400, "{bad}");
    }
    let summary = read(stats(&format!("?protocols=usenet&indexers={provider}"))).await;
    assert_eq!(summary["indexers"].as_array().unwrap().len(), 1);
    let row = &summary["indexers"][0];
    assert_eq!(row["indexerId"], *provider);
    assert_eq!(row["indexerName"], "Fixture");
    assert_eq!(row["numberOfQueries"], 1);
    assert_eq!(row["numberOfGrabs"], 1);
    assert_eq!(row["numberOfFailedGrabs"], 0);
    assert_eq!(summary["userAgents"][0]["numberOfQueries"], 1);
    assert_eq!(summary["hosts"][0]["numberOfGrabs"], 1);
    let at = grab["date"].as_str().unwrap();
    let at_grab = read(stats("").query(&[("startDate", at), ("endDate", at)])).await;
    assert_eq!(at_grab["indexers"][0]["numberOfGrabs"], 1);
    assert_eq!(at_grab["indexers"][0]["numberOfQueries"], 0);
    for miss in ["?protocols=torrent", "?indexers=1", "?tags=no-such-tag"] {
        assert_eq!(
            read(stats(miss)).await,
            json!({"indexers":[],"userAgents":[],"hosts":[]})
        );
    }
}

#[tokio::test]
async fn prowlarr_grab_binds_native_usenet_queue() -> Result<()> {
    run_grab(Grab::Catalog).await
}

#[tokio::test]
async fn prowlarr_standalone_grab_selects_numeric_client_and_rejects_invalid_targets() -> Result<()>
{
    run_grab(Grab::Numeric).await
}

#[tokio::test]
async fn prowlarr_standalone_grab_honors_default_and_reuses_confirmed_job() -> Result<()> {
    run_grab(Grab::Default).await
}

#[tokio::test]
async fn prowlarr_standalone_torrent_uses_cached_magnet_and_selected_owner() -> Result<()> {
    run_grab(Grab::Torrent).await
}

#[tokio::test]
async fn prowlarr_standalone_torrent_refuses_changed_provider_hash_before_add() -> Result<()> {
    run_grab(Grab::Changed).await
}

#[tokio::test]
async fn prowlarr_standalone_torrent_keeps_protected_tracker_in_catalog_review() -> Result<()> {
    run_grab(Grab::Protected).await
}

enum Grab {
    Protected,
    Changed,
    Torrent,
    Catalog,
    Numeric,
    Default,
}

async fn run_grab(mode: Grab) -> Result<()> {
    let tmp = TempDirGuard::new("monarr-prowlarr-grab");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let observed = Arc::new(StdMutex::new(Observations::default()));
    let peer = tokio::spawn(serve_fixture(listener, observed.clone()));
    let mut cfg = native_queue_config(&tmp);
    // The globe collector probes every registered client version at startup.
    // Isolate the grab so the only queue requests are its own preflight and add.
    cfg.globe.enabled = false;
    cfg.general.lock_runtime_mutations = false;
    cfg.modules.indexers = true;
    cfg.modules.media_tv = true;
    cfg.media.tv_root = tmp.0.join("tv");
    cfg.web.auth_bypass_local_lan = false;
    cfg.web.usenet_compat.enabled = false;
    let torrent = matches!(mode, Grab::Torrent | Grab::Changed | Grab::Protected);
    if torrent {
        cfg.modules.bt_external = true;
        cfg.clients.qbittorrent = Some(monarr_core::config::QbittorrentConfig {
            id: Some("manual".into()),
            url: base.to_owned(),
            read_only: false,
            ..Default::default()
        });
    }
    cfg.indexers.push(IndexerConfig {
        id: "fixture".into(),
        name: "Fixture".into(),
        kind: if torrent {
            IndexerKind::Torznab
        } else {
            IndexerKind::Newznab
        },
        url: format!(
            "{base}/{}",
            if matches!(mode, Grab::Protected) {
                "protected"
            } else if matches!(mode, Grab::Changed) {
                "changed"
            } else if torrent {
                "torznab"
            } else {
                "indexer"
            }
        ),
        categories: vec![5000],
        burst: 16,
        ..Default::default()
    });
    let _nntp = queue_test_provider(&mut cfg).await;
    cfg.usenet.default_instance = if matches!(mode, Grab::Default) {
        Some("usenet".into())
    } else {
        None
    };
    let rt = MonarrRuntime::build(cfg).await?;
    let item = rt
        .media
        .add_item(AddCatalogRequest {
            kind: MediaKind::Tv,
            title: "Night Ferry".into(),
            year: Some(2024),
            external_id: None,
            quality_profile: None,
            monitored: true,
            root_path: None,
        })
        .await?;
    let now = chrono::Utc::now();
    rt.db
        .upsert_catalog_node(&CatalogNode {
            id: "episode".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Episode".into(),
            monitored: true,
            air_or_release_at: Some(now - chrono::Duration::days(1)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({"runtime":45}),
            created_at: now,
            updated_at: now,
        })
        .await?;
    let (service, cancel, server) =
        serve_queue(&rt, tokio::net::TcpListener::bind("127.0.0.1:0").await?);
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .unwrap();
    let url = format!("{service}/prowlarr/api/v1/search");
    let releases: Value = http
        .get(&url)
        .bearer_auth("test-web-admin")
        .query(&[
            ("query", "Night Ferry"),
            ("indexerIds", "fixture"),
            ("type", "tvsearch"),
        ])
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(releases.as_array().unwrap().len(), 1);
    assert!(!releases.to_string().contains("private"));
    let mut request = json!({"guid":releases[0]["guid"],"indexerId":releases[0]["indexerId"],
        "catalogItemId":item.id,"nodeIds":["episode"],"downloadClientId":"usenet",
        "protocol":"torrent","downloadUrl":format!("{base}/forged")});
    let post = |body: &Value| http.post(&url).bearer_auth("test-web-admin").json(body);
    if torrent {
        let clients: Value = http
            .get(format!("{service}/prowlarr/api/v1/downloadclient"))
            .bearer_auth("test-web-admin")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let rows = clients.as_array().unwrap();
        let selected = rows.iter().find(|row| row["name"] == "manual").unwrap();
        let nzb = rows.iter().find(|row| row["name"] == "usenet").unwrap();
        let mut standalone = json!({"guid":request["guid"],"indexerId":request["indexerId"],
            "downloadClientId":nzb["id"], "downloadUrl":"magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"});
        assert!(!post(&standalone)
            .send()
            .await
            .unwrap()
            .status()
            .is_success());
        standalone["downloadClientId"] = selected["id"].clone();
        let response = post(&standalone).send().await.unwrap();
        let code = response.status();
        let result: Value = response.json().await.unwrap();
        if matches!(mode, Grab::Changed | Grab::Protected) {
            let expected = if matches!(mode, Grab::Changed) {
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            } else {
                TORRENT_HASH
            };
            assert_eq!(releases[0]["infoHash"], expected);
            assert!(!code.is_success());
            assert!(observed.lock().unwrap().torrent_adds.is_empty());
            assert!(rt
                .db
                .torrent_attempts_for_hash(TORRENT_HASH)
                .await?
                .is_empty());
            cancel.cancel();
            server.await.unwrap()?;
            peer.abort();
            return Ok(());
        }
        assert!(code.is_success(), "{code} {result}");
        assert_eq!(result["receipt"]["instanceId"], "manual");
        assert_eq!(result["receipt"]["downloadClientId"], selected["id"]);
        assert!(!post(&standalone)
            .send()
            .await
            .unwrap()
            .status()
            .is_success());
        assert_eq!(
            rt.db.torrent_attempts_for_hash(TORRENT_HASH).await?.len(),
            1
        );
        assert!(rt
            .db
            .find_transfer_bindings_by_hash(TORRENT_HASH)
            .await?
            .is_empty());
        {
            let trace = observed.lock().unwrap();
            assert_eq!(trace.torrent_adds.len(), 1);
            assert!(trace.torrent_adds[0].contains(TORRENT_HASH));
            assert!(!trace.torrent_adds[0].contains("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
            assert_eq!(trace.unexpected, 0);
        }
        cancel.cancel();
        server.await.unwrap()?;
        peer.abort();
        return Ok(());
    }
    assert!(!post(&request).send().await.unwrap().status().is_success());
    {
        let trace = observed.lock().unwrap();
        assert_eq!(trace.downloads, 0);
        assert_eq!(trace.unexpected, 0);
    }
    assert!(rt.usenet.native_queue()?.list_transfers().await?.is_empty());
    assert!(rt
        .db
        .list_transfer_bindings_for_item(&item.id)
        .await?
        .is_empty());
    request["protocol"] = json!("usenet");
    if !matches!(mode, Grab::Catalog) {
        let clients = format!("{service}/prowlarr/api/v1/downloadclient");
        let get = |url: &str| http.get(url).header("X-Api-Key", "test-web-admin");
        assert_eq!(http.get(&clients).send().await.unwrap().status(), 401);
        let available: Value = get(&clients)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        for sensitive in [&base, QUEUE_TEST_KEY, "test-readonly", "password", "apikey"] {
            assert!(!available.to_string().contains(sensitive));
        }
        let target = available
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == "usenet")
            .unwrap();
        let id = target["id"].as_i64().unwrap();
        assert!((1..=i64::from(i32::MAX)).contains(&id));
        assert_eq!(target["protocol"], "usenet");
        assert_eq!(target["implementation"], "MonarrUsenet");
        let detail: Value = get(&format!("{clients}/{id}"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(&detail, target);
        let mut standalone = json!({"guid":request["guid"], "indexerId":request["indexerId"],
          "downloadClientId":id,"downloadUrl":format!("{base}/forged")});
        for (key, value) in [
            ("catalogItemId", Value::Null),
            ("catalog_item_id", json!("other")),
            ("catalogItemID", json!("other")),
            ("node_ids", json!(["episode"])),
            ("instance_id", json!("test-unused")),
            ("download_client_id", json!("test-unused")),
            ("catalogItemId", json!(" ")),
            ("nodeIds", json!(["episode"])),
            ("downloadClientId", json!("test-readonly")),
            ("downloadClientId", json!("sabnzbd")),
            ("downloadClientId", json!("nzbget")),
            ("downloadClientId", json!("test-target")),
            ("downloadClientId", json!(-1)),
            ("downloadClientId", json!(id.to_string())),
            ("downloadClientId", json!(true)),
            ("downloadClientId", json!(0)),
            ("category", json!(" ")),
            ("protocol", json!("torrent")),
        ] {
            let mut bad = standalone.clone();
            bad[key] = value;
            assert!(
                !post(&bad).send().await.unwrap().status().is_success(),
                "{key}"
            );
        }
        let bulk = |body: &Value| {
            http.post(format!("{url}/bulk"))
                .bearer_auth("test-web-admin")
                .json(body)
        };
        let mut expired = standalone.clone();
        expired["guid"] = json!("0".repeat(32));
        assert_eq!(post(&expired).send().await.unwrap().status(), 404);
        assert_eq!(bulk(&json!([expired])).send().await.unwrap().status(), 400);
        assert_eq!(
            bulk(&json!([standalone, request]))
                .send()
                .await
                .unwrap()
                .status(),
            400
        );
        assert_eq!(observed.lock().unwrap().downloads, 0);
        if matches!(mode, Grab::Default) {
            standalone
                .as_object_mut()
                .unwrap()
                .remove("downloadClientId");
        }
        let result = post(&standalone).send().await.unwrap();
        let status = result.status();
        let accepted: Value = result.json().await.unwrap();
        assert!(status.is_success(), "{status} {accepted}");
        assert_eq!(accepted["guid"], releases[0]["guid"]);
        assert_eq!(accepted["title"], releases[0]["title"]);
        assert_eq!(accepted["downloadUrl"], releases[0]["downloadUrl"]);
        assert_eq!(accepted["downloadClientId"], id);
        assert_eq!(accepted["receipt"]["downloadClientId"], id);
        assert_eq!(accepted["receipt"]["instanceId"], "usenet");
        assert!(!accepted.to_string().contains("private"));
        // A confirmed identical native add is idempotent. The native queue below
        // must contain exactly one job, and the caller must receive the same job.
        let replay: Value = post(&standalone)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(replay["receipt"], accepted["receipt"]);
        let subset: Value = bulk(&json!([expired, standalone]))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(subset, json!([accepted]));
        let hash = monarr_core::usenet_job_id("usenet", NZB.as_bytes());
        assert_eq!(accepted["receipt"]["jobId"], hash);
        assert_eq!(accepted["receipt"]["historyRecorded"], true);
        let history = rt.db.list_recent_grab_history(None, 10).await?;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].outcome, "standalone");
        assert_eq!(history[0].info_hash.as_deref(), Some(hash.as_str()));
        assert!(history[0].catalog_item_id.is_empty());
        if matches!(mode, Grab::Default) {
            verify_prowlarr_history(&http, &service, &releases[0], &hash).await;
        }
        let counters = monarr_indexers::telemetry::list_indexer_health_telemetry(&rt.db).await?;
        assert_eq!(
            counters
                .iter()
                .find(|r| r.indexer_id == "fixture")
                .unwrap()
                .total_grabs,
            1
        );
        assert!(rt
            .db
            .find_transfer_bindings_by_hash(&hash)
            .await?
            .is_empty());
        let native_jobs = rt.usenet.native_queue()?.list_transfers().await?;
        assert_eq!(native_jobs.len(), 1);
        assert_eq!(native_jobs[0].id, hash);
        assert_eq!(native_jobs[0].instance_id, "usenet");
        {
            let trace = observed.lock().unwrap();
            assert!(trace.downloads >= 1);
            assert_eq!(trace.unexpected, 0);
        }
        cancel.cancel();
        server.await.unwrap()?;
        peer.abort();
        return Ok(());
    }
    let response = post(&request).send().await.unwrap();
    let status = response.status();
    let receipt: Value = response.json().await.unwrap();
    assert!(status.is_success(), "grab returned {status}");
    assert_eq!(receipt["receipt"]["downloadClientId"], "usenet");
    assert_eq!(receipt["receipt"]["instanceId"], "usenet");
    assert!(!receipt.to_string().contains("private"));
    assert!(!post(&request).send().await.unwrap().status().is_success());
    assert_eq!(observed.lock().unwrap().downloads, 1);
    // A standalone retry cannot take credit for a catalog reservation.
    let unbound = json!({"guid":request["guid"], "indexerId":request["indexerId"],
                         "downloadClientId":"usenet"});
    assert!(!post(&unbound).send().await.unwrap().status().is_success());
    let native = rt.usenet.native_queue()?;
    let jobs = native.list_transfers().await?;
    assert_eq!(jobs.len(), 1);
    let hash = monarr_core::usenet_job_id("usenet", NZB.as_bytes());
    assert_eq!(jobs[0].id, hash);
    assert_eq!(jobs[0].info_hash, hash);
    assert_eq!(jobs[0].instance_id, "usenet");
    let bindings = rt.db.find_transfer_bindings_by_hash(&hash).await?;
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0].catalog_item_id, item.id);
    assert_eq!(
        bindings[0].id,
        receipt["receipt"]["jobId"].as_str().unwrap()
    );
    assert_eq!(bindings[0].node_ids, ["episode"]);
    {
        let trace = observed.lock().unwrap();
        assert_eq!(trace.downloads, 1);
        assert_eq!(trace.unexpected, 0);
    }
    let control = format!("{service}/api/v1/transfers/{hash}/usenet/usenet");
    assert_eq!(
        http.get(&control)
            .bearer_auth(QUEUE_TEST_KEY)
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    let view: Value = http
        .get(&control)
        .bearer_auth("test-web-admin")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(view["generation"], json!(jobs[0].added_at));
    assert_eq!(view["instance_id"], "usenet");
    assert_eq!(view["info_hash"], hash);
    assert_eq!(view["schedule"]["state"], "queued");
    assert_eq!(view["actions"], json!(["schedule", "pause"]));
    let mut command = json!({"generation":view["generation"], "remote_id":"another-job",
        "operation":{"action":"schedule","priority":1}});
    let edit = |body: &Value| http.post(&control).bearer_auth("test-web-admin").json(body);
    assert!(!edit(&command).send().await.unwrap().status().is_success());
    command.as_object_mut().unwrap().remove("remote_id");
    assert_eq!(
        http.post(&control)
            .json(&command)
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    let updated: Value = edit(&command)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(updated["schedule"]["priority"], 1);
    assert_eq!(updated["schedule"]["state"], "queued");
    assert_eq!(updated["actions"], json!(["schedule", "pause"]));
    assert_eq!(native.group_schedule(&hash).await?.priority, 1);
    assert_eq!(observed.lock().unwrap().unexpected, 0);
    cancel.cancel();
    server.await.unwrap()?;
    peer.abort();
    Ok(())
}

#[tokio::test]
async fn native_schedule_operator_route_honors_generation_pause_and_runtime_lock() -> Result<()> {
    use monarr_core::{AddTransferRequest, TransferBackend, TransferSource, TransferState};
    let tmp = TempDirGuard::new("monarr-schedule-operator");
    let mut cfg = native_queue_config(&tmp);
    cfg.web.auth_bypass_local_lan = false;
    cfg.general.lock_runtime_mutations = false;
    let rt = MonarrRuntime::build(cfg.clone()).await?;
    let engine = rt.usenet.native_queue()?;
    let mut req =
        AddTransferRequest::from_source(TransferSource::NzbBytes(NZB.as_bytes().to_owned()));
    req.paused = true;
    req.category = Some("tv".into());
    let info = engine.add_transfer(req).await?;
    let hash = &info.info_hash;
    let (service, cancel, server) =
        serve_queue(&rt, tokio::net::TcpListener::bind("127.0.0.1:0").await?);
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .unwrap();
    let url = format!("{service}/api/v1/transfers/{hash}/usenet/usenet");
    let read = || http.get(&url).bearer_auth("test-web-admin");
    let change = |cmd: &Value| http.post(&url).bearer_auth("test-web-admin").json(cmd);
    let view: Value = read()
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(view["schedule"]["state"], "paused");
    assert_eq!(view["actions"], json!(["schedule", "resume"]));
    assert_eq!(view["generation"], json!(info.added_at));
    let resume = chrono::Utc::now() + chrono::Duration::hours(1);
    let mut edit = json!({"generation": info.added_at-chrono::Duration::seconds(1),
        "operation":{"action":"schedule","priority":15,"resume_at":resume}});
    assert!(!change(&edit).send().await.unwrap().status().is_success());
    edit["generation"] = view["generation"].clone();
    rt.config.write().await.general.lock_runtime_mutations = true;
    let locked: Value = read()
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(locked["actions"], json!([]));
    assert_eq!(locked["schedule"]["editable"], false);
    assert!(!change(&edit).send().await.unwrap().status().is_success());
    assert_eq!(engine.group_schedule(hash).await?.priority, 0);
    rt.config.write().await.general.lock_runtime_mutations = false;
    let receipt: Value = change(&edit)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(receipt["schedule"]["priority"], 15);
    assert_eq!(receipt["schedule"]["resume_at"], json!(resume));
    assert_eq!(receipt["schedule"]["state"], "paused");
    assert_eq!(receipt["actions"], json!(["schedule", "resume"]));
    cancel.cancel();
    server.await.unwrap()?;
    rt.shutdown(std::time::Duration::from_secs(5)).await;
    drop(rt);
    let reopened = MonarrRuntime::build(cfg).await?;
    let restored = reopened.usenet.native_queue()?;
    let schedule = restored.group_schedule(hash).await?;
    assert_eq!((schedule.priority, schedule.resume_at), (15, Some(resume)));
    assert_eq!(
        restored.get_transfer(hash).await?.unwrap().state,
        TransferState::Paused
    );
    Ok(())
}

#[tokio::test]
async fn native_operator_pause_resume_route_honors_generation_time_gate_lock_and_auth() -> Result<()>
{
    use monarr_core::{AddTransferRequest, TransferBackend, TransferSource, TransferState};
    let tmp = TempDirGuard::new("monarr-operator-pause-resume");
    let mut cfg = native_queue_config(&tmp);
    cfg.web.auth_bypass_local_lan = false;
    cfg.general.lock_runtime_mutations = false;
    let rt = MonarrRuntime::build(cfg.clone()).await?;
    let engine = rt.usenet.native_queue()?;
    let mut req =
        AddTransferRequest::from_source(TransferSource::NzbBytes(NZB.as_bytes().to_owned()));
    req.paused = true;
    req.category = Some("tv".into());
    let info = engine.add_transfer(req).await?;
    let hash = &info.info_hash;
    let (service, cancel, server) =
        serve_queue(&rt, tokio::net::TcpListener::bind("127.0.0.1:0").await?);
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .unwrap();
    let url = format!("{service}/api/v1/transfers/{hash}/usenet/usenet");
    let read = || http.get(&url).bearer_auth("test-web-admin");
    let change = |cmd: &Value| http.post(&url).bearer_auth("test-web-admin").json(cmd);

    // Auth checks on GET and POST
    assert_eq!(http.get(&url).send().await.unwrap().status(), 401);
    assert_eq!(
        http.get(&url)
            .bearer_auth(QUEUE_TEST_KEY)
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    let resume_cmd = json!({"generation": info.added_at, "operation": {"action": "resume"}});
    assert_eq!(
        http.post(&url)
            .json(&resume_cmd)
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        http.post(&url)
            .bearer_auth(QUEUE_TEST_KEY)
            .json(&resume_cmd)
            .send()
            .await
            .unwrap()
            .status(),
        401
    );

    let view: Value = read()
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(view["instance_id"], "usenet");
    assert_eq!(view["info_hash"], *hash);
    assert_eq!(view["generation"], json!(info.added_at));
    assert_eq!(view["schedule"]["editable"], true);
    assert_eq!(view["schedule"]["state"], "paused");
    assert_eq!(view["actions"], json!(["schedule", "resume"]));

    // Reject remote_id, wrong action (pause while paused), unsupported action, and stale generation.
    for bad in [
        json!({"generation": info.added_at, "remote_id": "ext-1", "operation": {"action": "resume"}}),
        json!({"generation": info.added_at, "operation": {"action": "pause"}}),
        json!({"generation": info.added_at, "operation": {"action": "priority", "value": 2}}),
        json!({"generation": info.added_at - chrono::Duration::seconds(1), "operation": {"action": "resume"}}),
    ] {
        assert!(
            !change(&bad).send().await.unwrap().status().is_success(),
            "expected failure for {bad}"
        );
    }
    assert_eq!(
        engine.get_transfer(hash).await?.unwrap().state,
        TransferState::Paused
    );

    // Set a future time gate while paused; manual pause must remain intact.
    let resume_at = chrono::Utc::now() + chrono::Duration::hours(1);
    let scheduled: Value = change(&json!({
        "generation": info.added_at,
        "operation": {"action": "schedule", "priority": 7, "resume_at": resume_at}
    }))
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap()
    .json()
    .await
    .unwrap();
    assert_eq!(scheduled["schedule"]["priority"], 7);
    assert_eq!(scheduled["schedule"]["resume_at"], json!(resume_at));
    assert_eq!(scheduled["schedule"]["state"], "paused");
    assert_eq!(scheduled["actions"], json!(["schedule", "resume"]));

    // Runtime mutation lock blocks resume and hides actions.
    rt.config.write().await.general.lock_runtime_mutations = true;
    let locked: Value = read()
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(locked["actions"], json!([]));
    assert_eq!(locked["schedule"]["editable"], false);
    assert!(!change(&resume_cmd)
        .send()
        .await
        .unwrap()
        .status()
        .is_success());
    assert_eq!(
        engine.get_transfer(hash).await?.unwrap().state,
        TransferState::Paused
    );
    rt.config.write().await.general.lock_runtime_mutations = false;

    // Resume transitions to queued while preserving the time gate and priority.
    let resumed: Value = change(&resume_cmd)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(resumed["schedule"]["state"], "queued");
    assert_eq!(resumed["schedule"]["priority"], 7);
    assert_eq!(resumed["schedule"]["resume_at"], json!(resume_at));
    assert_eq!(resumed["actions"], json!(["schedule", "pause"]));
    assert_eq!(
        engine.get_transfer(hash).await?.unwrap().state,
        TransferState::Queued
    );

    // Reject wrong action (resume while queued) and stale generation on pause.
    let pause_cmd = json!({"generation": info.added_at, "operation": {"action": "pause"}});
    for bad in [
        resume_cmd.clone(),
        json!({"generation": info.added_at - chrono::Duration::seconds(1), "operation": {"action": "pause"}}),
    ] {
        assert!(
            !change(&bad).send().await.unwrap().status().is_success(),
            "expected failure for {bad}"
        );
    }

    // Runtime mutation lock blocks pause.
    rt.config.write().await.general.lock_runtime_mutations = true;
    assert!(!change(&pause_cmd)
        .send()
        .await
        .unwrap()
        .status()
        .is_success());
    assert_eq!(
        engine.get_transfer(hash).await?.unwrap().state,
        TransferState::Queued
    );
    rt.config.write().await.general.lock_runtime_mutations = false;

    // Pause transitions back to paused while preserving schedule.
    let paused: Value = change(&pause_cmd)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(paused["schedule"]["state"], "paused");
    assert_eq!(paused["schedule"]["priority"], 7);
    assert_eq!(paused["schedule"]["resume_at"], json!(resume_at));
    assert_eq!(paused["actions"], json!(["schedule", "resume"]));

    cancel.cancel();
    server.await.unwrap()?;
    rt.shutdown(std::time::Duration::from_secs(5)).await;
    drop(rt);
    let reopened = MonarrRuntime::build(cfg).await?;
    let restored = reopened.usenet.native_queue()?;
    let schedule = restored.group_schedule(hash).await?;
    assert_eq!(
        (schedule.priority, schedule.resume_at),
        (7, Some(resume_at))
    );
    assert_eq!(
        restored.get_transfer(hash).await?.unwrap().state,
        TransferState::Paused
    );
    Ok(())
}

#[tokio::test]
async fn prowlarr_native_protected_reference_delivery_and_compat_convergence() -> Result<()> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use monarr_core::TransferBackend;

    let tmp = TempDirGuard::new("monarr-prowlarr-native");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let observed = Arc::new(StdMutex::new(Observations::default()));
    let peer = tokio::spawn(serve_fixture(listener, observed.clone()));

    let mut cfg = native_queue_config(&tmp);
    cfg.globe.enabled = false;
    cfg.general.lock_runtime_mutations = false;
    cfg.modules.indexers = true;
    cfg.web.auth_bypass_local_lan = false;
    cfg.web.usenet_compat.verified_handoff = false;
    for id in ["revoked", "fixture"] {
        cfg.indexers.push(IndexerConfig {
            id: id.into(),
            name: id.into(),
            kind: IndexerKind::Newznab,
            url: format!("{base}/indexer"),
            categories: vec![5000],
            burst: 16,
            ..Default::default()
        });
    }

    let rt = MonarrRuntime::build(cfg.clone()).await?;
    let native = rt.usenet.native_queue()?;
    let (service, cancel, server) =
        serve_queue(&rt, tokio::net::TcpListener::bind("127.0.0.1:0").await?);
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .unwrap();

    let clients: Value = http
        .get(format!("{service}/prowlarr/api/v1/downloadclient"))
        .bearer_auth("test-web-admin")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let native_client = clients
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "usenet" && r["implementation"] == "MonarrUsenet")
        .unwrap();
    let native_client_id = native_client["id"].as_i64().unwrap();
    assert_eq!(native_client["protocol"], "usenet");

    let search = |indexer: &str, token: &str| {
        http.get(format!("{service}/prowlarr/api/v1/search"))
            .bearer_auth(token)
            .query(&[
                ("query", "Night Ferry"),
                ("indexerIds", indexer),
                ("type", "tvsearch"),
            ])
    };
    let grab = |token: &str, guid: &str, provider: &Value| {
        http.post(format!("{service}/prowlarr/api/v1/search"))
            .bearer_auth(token)
            .json(&json!({
                "guid": guid,
                "indexerId": provider,
                "downloadClientId": native_client_id,
                "protocol": "usenet",
                "category": "tv",
            }))
    };

    // 1. Revoked/disabled reference after search before fetch produces zero reads or queue adds.
    let revoked_releases: Value = search("revoked", "test-web-admin")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(revoked_releases.as_array().unwrap().len(), 1);
    assert!(!revoked_releases.to_string().contains("private"));
    rt.indexers
        .upsert_runtime_indexer(IndexerConfig {
            id: "revoked".into(),
            name: "revoked".into(),
            kind: IndexerKind::Newznab,
            url: format!("{base}/indexer"),
            categories: vec![5000],
            enabled: false,
            burst: 16,
            ..Default::default()
        })
        .await;
    let revoked_guid = revoked_releases[0]["guid"].as_str().unwrap();
    let revoked_provider = &revoked_releases[0]["indexerId"];
    assert_eq!(
        grab("test-web-admin", revoked_guid, revoked_provider)
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(
        http.get(format!(
            "{service}/prowlarr/api/v1/download/{revoked_provider}/{revoked_guid}"
        ))
        .bearer_auth("test-web-admin")
        .send()
        .await
        .unwrap()
        .status(),
        404
    );
    assert_eq!(observed.lock().unwrap().downloads, 0);
    assert!(native.list_transfers().await?.is_empty());

    // 2. Wrong principal on a separate selector produces zero reads or queue adds.
    let scoped_releases: Value = search("fixture", "test-web-admin")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(scoped_releases.as_array().unwrap().len(), 1);
    let scoped_guid = scoped_releases[0]["guid"].as_str().unwrap();
    let scoped_provider = &scoped_releases[0]["indexerId"];
    rt.live_web_cfg.write().await.auth_token = Some("wrong-web-admin".into());
    assert_eq!(
        grab("wrong-web-admin", scoped_guid, scoped_provider)
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(
        http.get(format!(
            "{service}/prowlarr/api/v1/download/{scoped_provider}/{scoped_guid}"
        ))
        .bearer_auth("wrong-web-admin")
        .send()
        .await
        .unwrap()
        .status(),
        404
    );
    rt.live_web_cfg.write().await.auth_token = Some("test-web-admin".into());
    assert_eq!(observed.lock().unwrap().downloads, 0);
    assert!(native.list_transfers().await?.is_empty());

    // 3. Independently authorized fresh reference -> primary native queue job.
    let fresh_releases: Value = search("fixture", "test-web-admin")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(fresh_releases.as_array().unwrap().len(), 1);
    assert!(!fresh_releases.to_string().contains("private"));
    let fresh_guid = fresh_releases[0]["guid"].as_str().unwrap();
    let fresh_provider = &fresh_releases[0]["indexerId"];
    let response = grab("test-web-admin", fresh_guid, fresh_provider)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let accepted: Value = response.json().await.unwrap();
    assert!(status.is_success(), "{status} {accepted}");

    let hash = monarr_core::usenet_job_id("usenet", NZB.as_bytes());
    assert_eq!(accepted["downloadClientId"], native_client_id);
    assert_eq!(accepted["receipt"]["downloadClientId"], native_client_id);
    assert_eq!(accepted["receipt"]["instanceId"], "usenet");
    assert_eq!(accepted["receipt"]["jobId"], hash);
    assert_eq!(accepted["receipt"]["historyRecorded"], true);
    for secret in [
        "private",
        "apikey",
        "http://",
        QUEUE_TEST_KEY,
        "test-web-admin",
    ] {
        assert!(!accepted.to_string().contains(secret));
    }

    let job = native.get_transfer(&hash).await?.unwrap();
    assert_eq!(job.id, hash);
    assert_eq!(job.info_hash, hash);
    assert_eq!(job.instance_id, "usenet");
    assert_eq!(job.category.as_deref(), Some("tv"));
    assert_eq!(native.list_transfers().await?.len(), 1);
    assert_eq!(observed.lock().unwrap().downloads, 1);

    // 4. Same bytes uploaded via native compatibility route converge to same job/fingerprint/category.
    let nzb_b64 = STANDARD.encode(NZB.as_bytes());
    let compat_append = |base_url: &str, id: &str| {
        http.post(format!("{base_url}/nzbget/jsonrpc"))
            .basic_auth("monarr", Some(QUEUE_TEST_KEY))
            .json(&json!({
                "id": id,
                "method": "append",
                "params": ["", nzb_b64, "tv", 0, false, false, "", 0, "SCORE", false, []]
            }))
    };
    let compat_first: Value = compat_append(&service, "compat-1")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let compat_id = compat_first["result"].as_i64().unwrap();
    assert!(compat_id > 0);
    assert_eq!(native.list_transfers().await?.len(), 1);
    assert_eq!(observed.lock().unwrap().downloads, 1);

    // 5. Full runtime shutdown and reopen preserves job, fingerprint, category and compat convergence.
    cancel.cancel();
    server.await.unwrap()?;
    rt.shutdown(std::time::Duration::from_secs(5)).await;
    drop(rt);

    let reopened = MonarrRuntime::build(cfg).await?;
    let restored = reopened.usenet.native_queue()?;
    let restored_jobs = restored.list_transfers().await?;
    assert_eq!(restored_jobs.len(), 1);
    assert_eq!(restored_jobs[0].id, hash);
    assert_eq!(restored_jobs[0].info_hash, hash);
    assert_eq!(restored_jobs[0].instance_id, "usenet");
    assert_eq!(restored_jobs[0].category.as_deref(), Some("tv"));

    let (reopened_service, reopened_cancel, reopened_server) = serve_queue(
        &reopened,
        tokio::net::TcpListener::bind("127.0.0.1:0").await?,
    );
    let compat_reopen: Value = compat_append(&reopened_service, "compat-reopen")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        compat_reopen,
        json!({"id": "compat-reopen", "result": compat_id})
    );

    let groups: Value = http
        .post(format!("{reopened_service}/nzbget/jsonrpc"))
        .basic_auth("monarr", Some(QUEUE_TEST_KEY))
        .json(&json!({"id": "groups", "method": "listgroups", "params": [0]}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(groups["result"].as_array().unwrap().len(), 1);
    assert_eq!(groups["result"][0]["NZBID"], compat_id);
    assert_eq!(groups["result"][0]["Category"], "tv");
    for secret in [
        "private",
        "apikey",
        "http://",
        QUEUE_TEST_KEY,
        "test-web-admin",
    ] {
        assert!(!groups.to_string().contains(secret));
    }

    assert_eq!(restored.list_transfers().await?.len(), 1);
    let history = reopened.db.list_recent_grab_history(None, 10).await?;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].outcome, "standalone");
    assert_eq!(history[0].info_hash.as_deref(), Some(hash.as_str()));
    let counters = monarr_indexers::telemetry::list_indexer_health_telemetry(&reopened.db).await?;
    assert_eq!(
        counters
            .iter()
            .find(|r| r.indexer_id == "fixture")
            .unwrap()
            .total_grabs,
        1
    );
    assert!(counters
        .iter()
        .find(|r| r.indexer_id == "revoked")
        .is_none_or(|r| r.total_grabs == 0));
    {
        let trace = observed.lock().unwrap();
        assert_eq!(trace.downloads, 1);
        assert_eq!(trace.unexpected, 0);
    }

    reopened_cancel.cancel();
    reopened_server.await.unwrap()?;
    reopened.shutdown(std::time::Duration::from_secs(5)).await;
    peer.abort();
    Ok(())
}

#[tokio::test]
async fn prowlarr_usenet_claim_serializes_concurrent_grabs_and_releases_denied_attempts(
) -> Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    let tmp = TempDirGuard::new("monarr-prowlarr-claim");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let downloads_1 = Arc::new(AtomicUsize::new(0));
    let downloads_2 = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());

    let peer = {
        let base = base.clone();
        let downloads_1 = downloads_1.clone();
        let downloads_2 = downloads_2.clone();
        let started = started.clone();
        let release = release.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let base = base.clone();
                let downloads_1 = downloads_1.clone();
                let downloads_2 = downloads_2.clone();
                let started = started.clone();
                let release = release.clone();
                tokio::spawn(async move {
                    let mut conn = BufReader::new(stream);
                    let mut first = String::new();
                    if conn.read_line(&mut first).await.unwrap() == 0 {
                        return;
                    }
                    loop {
                        let mut line = String::new();
                        if conn.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                            break;
                        }
                    }
                    let path = first.split_ascii_whitespace().nth(1).unwrap();
                    let reply = if path.starts_with("/indexer?") {
                        format!(
                            r#"<rss><channel><item><title>Night.Ferry.S01E01.1080p.WEB-DL-GRP</title><guid>upstream-private-1</guid><link>{base}/file-1?apikey=document-private</link><size>1800000000</size></item></channel></rss>"#
                        )
                    } else if path.starts_with("/indexer-2?") {
                        format!(
                            r#"<rss><channel><item><title>Night.Ferry.S01E02.1080p.WEB-DL-GRP</title><guid>upstream-private-2</guid><link>{base}/file-2?apikey=document-private</link><size>1800000000</size></item></channel></rss>"#
                        )
                    } else if path == "/file-1?apikey=document-private" {
                        downloads_1.fetch_add(1, Ordering::SeqCst);
                        started.notify_one();
                        release.notified().await;
                        NZB.to_owned()
                    } else if path == "/file-2?apikey=document-private" {
                        downloads_2.fetch_add(1, Ordering::SeqCst);
                        NZB.replace("part-1", "part-2")
                    } else {
                        "{}".to_owned()
                    };
                    let packet = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                        reply.len()
                    );
                    let _ = conn.write_all(packet.as_bytes()).await;
                });
            }
        })
    };

    let mut cfg = native_queue_config(&tmp);
    cfg.globe.enabled = false;
    cfg.general.lock_runtime_mutations = false;
    cfg.modules.indexers = true;
    cfg.modules.media_tv = true;
    cfg.media.tv_root = tmp.0.join("tv");
    cfg.web.auth_bypass_local_lan = false;
    cfg.web.usenet_compat.enabled = false;
    cfg.indexers.push(IndexerConfig {
        id: "fixture".into(),
        name: "Fixture".into(),
        kind: IndexerKind::Newznab,
        url: format!("{base}/indexer"),
        categories: vec![5000],
        burst: 16,
        ..Default::default()
    });
    cfg.indexers.push(IndexerConfig {
        id: "fixture-2".into(),
        name: "Fixture 2".into(),
        kind: IndexerKind::Newznab,
        url: format!("{base}/indexer-2"),
        categories: vec![5000],
        burst: 16,
        ..Default::default()
    });
    let _nntp = queue_test_provider(&mut cfg).await;
    let rt = MonarrRuntime::build(cfg).await?;
    let item = rt
        .media
        .add_item(AddCatalogRequest {
            kind: MediaKind::Tv,
            title: "Night Ferry".into(),
            year: Some(2024),
            external_id: None,
            quality_profile: None,
            monitored: true,
            root_path: None,
        })
        .await?;
    let now = chrono::Utc::now();
    rt.db
        .upsert_catalog_node(&CatalogNode {
            id: "episode".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Episode".into(),
            monitored: true,
            air_or_release_at: Some(now - chrono::Duration::days(1)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({"runtime":45}),
            created_at: now,
            updated_at: now,
        })
        .await?;

    let (service, cancel, server) =
        serve_queue(&rt, tokio::net::TcpListener::bind("127.0.0.1:0").await?);
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .unwrap();
    let search_url = format!("{service}/prowlarr/api/v1/search");
    let releases: Value = http
        .get(&search_url)
        .bearer_auth("test-web-admin")
        .query(&[
            ("query", "Night Ferry"),
            ("indexerIds", "fixture,fixture-2"),
            ("type", "tvsearch"),
        ])
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let rows = releases.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let r1 = rows
        .iter()
        .find(|r| r["title"].as_str().unwrap().contains("S01E01"))
        .unwrap();
    let r2 = rows
        .iter()
        .find(|r| r["title"].as_str().unwrap().contains("S01E02"))
        .unwrap();

    let post = |body: &Value| {
        http.post(&search_url)
            .bearer_auth("test-web-admin")
            .json(body)
    };

    // Denied catalog attempt must release the claim unused.
    let denied = json!({
        "guid": r1["guid"],
        "indexerId": r1["indexerId"],
        "catalogItemId": item.id,
        "nodeIds": ["episode"],
        "downloadClientId": "missing-client",
        "protocol": "usenet",
    });
    assert!(!post(&denied).send().await.unwrap().status().is_success());
    assert_eq!(downloads_1.load(Ordering::SeqCst), 0);

    // Start an in-flight catalog grab on r1 and wait until it reaches the provider download.
    let catalog_r1 = json!({
        "guid": r1["guid"],
        "indexerId": r1["indexerId"],
        "catalogItemId": item.id,
        "nodeIds": ["episode"],
        "downloadClientId": "usenet",
        "protocol": "usenet",
    });
    let in_flight = {
        let http = http.clone();
        let search_url = search_url.clone();
        let catalog_r1 = catalog_r1.clone();
        tokio::spawn(async move {
            http.post(&search_url)
                .bearer_auth("test-web-admin")
                .json(&catalog_r1)
                .send()
                .await
                .unwrap()
        })
    };
    started.notified().await;

    // Concurrent grab on the same guid is rejected without leaking secrets.
    let standalone_r1 = json!({
        "guid": r1["guid"],
        "indexerId": r1["indexerId"],
        "downloadClientId": "usenet",
        "protocol": "usenet",
    });
    let concurrent_resp = post(&standalone_r1).send().await.unwrap();
    assert!(!concurrent_resp.status().is_success());
    let concurrent_body = concurrent_resp.text().await.unwrap();
    for secret in [
        "private",
        "apikey",
        "http://",
        QUEUE_TEST_KEY,
        "test-web-admin",
    ] {
        assert!(!concurrent_body.contains(secret));
    }

    // Other guids remain unaffected while r1 is in-flight.
    let standalone_r2 = json!({
        "guid": r2["guid"],
        "indexerId": r2["indexerId"],
        "downloadClientId": "usenet",
        "protocol": "usenet",
    });
    assert!(post(&standalone_r2)
        .send()
        .await
        .unwrap()
        .status()
        .is_success());

    release.notify_one();
    let bound_resp = in_flight.await.unwrap();
    assert!(bound_resp.status().is_success());

    // After bound success, unbound replay on r1 is rejected without fetching the provider again.
    assert!(!post(&standalone_r1)
        .send()
        .await
        .unwrap()
        .status()
        .is_success());
    assert_eq!(downloads_1.load(Ordering::SeqCst), 1);
    assert_eq!(downloads_2.load(Ordering::SeqCst), 1);

    cancel.cancel();
    server.await.unwrap()?;
    rt.shutdown(std::time::Duration::from_secs(5)).await;
    peer.abort();
    Ok(())
}

#[tokio::test]
async fn prowlarr_standalone_grab_denies_when_native_usenet_disabled() -> Result<()> {
    let tmp = TempDirGuard::new("monarr-prowlarr-usenet-disabled");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let observed = Arc::new(StdMutex::new(Observations::default()));
    let peer = tokio::spawn(serve_fixture(listener, observed.clone()));

    let mut cfg = native_queue_config(&tmp);
    cfg.modules.usenet = false;
    cfg.modules.indexers = true;
    cfg.globe.enabled = false;
    cfg.general.lock_runtime_mutations = false;
    cfg.web.auth_bypass_local_lan = false;
    cfg.web.usenet_compat.enabled = false;
    cfg.indexers.push(IndexerConfig {
        id: "fixture".into(),
        name: "Fixture".into(),
        kind: IndexerKind::Newznab,
        url: format!("{base}/indexer"),
        categories: vec![5000],
        burst: 16,
        ..Default::default()
    });

    let rt = MonarrRuntime::build(cfg).await?;
    let (service, cancel, server) =
        serve_queue(&rt, tokio::net::TcpListener::bind("127.0.0.1:0").await?);
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .unwrap();

    let clients: Value = http
        .get(format!("{service}/prowlarr/api/v1/downloadclient"))
        .bearer_auth("test-web-admin")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(clients, json!([]));

    let search_url = format!("{service}/prowlarr/api/v1/search");
    let releases: Value = http
        .get(&search_url)
        .bearer_auth("test-web-admin")
        .query(&[
            ("query", "Night Ferry"),
            ("indexerIds", "fixture"),
            ("type", "tvsearch"),
        ])
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(releases.as_array().unwrap().len(), 1);

    for body in [
        json!({
            "guid": releases[0]["guid"],
            "indexerId": releases[0]["indexerId"],
            "protocol": "usenet",
        }),
        json!({
            "guid": releases[0]["guid"],
            "indexerId": releases[0]["indexerId"],
            "downloadClientId": "usenet",
            "protocol": "usenet",
        }),
    ] {
        assert!(!http
            .post(&search_url)
            .bearer_auth("test-web-admin")
            .json(&body)
            .send()
            .await
            .unwrap()
            .status()
            .is_success());
    }

    {
        let trace = observed.lock().unwrap();
        assert_eq!(trace.downloads, 0);
        assert_eq!(trace.unexpected, 0);
    }

    cancel.cancel();
    server.await.unwrap()?;
    rt.shutdown(std::time::Duration::from_secs(5)).await;
    peer.abort();
    Ok(())
}
