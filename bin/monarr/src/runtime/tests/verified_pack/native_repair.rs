//! P07 regression: native PAR2 repair exhaustion -> restart recovery -> single alternative grab & import.
use super::*;
use monarr_core::{
    config::{IndexerConfig, IndexerKind, MediaConfig},
    CatalogNode, CatalogNodeKind, Module, NodeStatus, SecretString, TransferBindingState,
    TransferSource, TransferState,
};
#[cfg(feature = "media-movies")]
use monarr_media::MovieMediaModule;
use monarr_media::TvMediaModule;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

const BAD_RELEASE_TITLE: &str = "Night.Ferry.S01E01.1080p.WEB-DL-BAD";
const ALT_RELEASE_TITLE: &str = "Night.Ferry.S01E01.1080p.WEB-DL-ALT";
const BAD_MEDIA_NAME: &str = "Night.Ferry.S01E01.1080p.WEB-DL.mkv";
const ALT_MEDIA_NAME: &str = "Night.Ferry.S01E01.1080p.WEB-DL-ALT.mkv";

const BAD_MOVIE_RELEASE_TITLE: &str = "Night.Ferry.2024.1080p.WEB-DL-BAD";
const ALT_MOVIE_RELEASE_TITLE: &str = "Night.Ferry.2024.1080p.WEB-DL-ALT";
const BAD_MOVIE_MEDIA_NAME: &str = "Night.Ferry.2024.1080p.WEB-DL.mkv";
const ALT_MOVIE_MEDIA_NAME: &str = "Night.Ferry.2024.1080p.WEB-DL-ALT.mkv";
const EXPECTED_EXHAUSTION_REASON: &str = "insufficient independent PAR2 recovery blocks";

fn require_native_par2_tools() -> PathBuf {
    let worker = std::env::var_os("MONARR_TEST_WORKER_BIN")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p.is_file())
        .expect(
            "set MONARR_TEST_WORKER_BIN to the absolute path of a usenet-enabled monarr binary",
        );
    let par2_ok = Command::new("par2")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok();
    assert!(par2_ok, "local `par2` generator binary is required on PATH");
    worker
}

fn nzb_file_xml(subject: &str, parts: &[(u32, usize, &str)]) -> String {
    let mut xml = format!(
        r#"<file subject="{subject}" poster="fixture"><groups><group>alt.test</group></groups><segments>"#
    );
    for (number, bytes, msg_id) in parts {
        xml.push_str(&format!(
            r#"<segment bytes="{bytes}" number="{number}">{msg_id}</segment>"#
        ));
    }
    xml.push_str("</segments></file>");
    xml
}

fn yenc_article(msg_id: &str, filename: &str, bytes: &[u8]) -> Vec<u8> {
    let length = bytes.len();
    let crc = monarr_usenet::yenc::crc32(bytes);
    let mut reply =
        format!("222 0 <{msg_id}> body\r\n=ybegin line=128 size={length} name={filename}\r\n")
            .into_bytes();
    for line in bytes.chunks(64) {
        for &byte in line {
            let encoded = byte.wrapping_add(42);
            if matches!(encoded, 0 | 9 | 10 | 13 | 32 | 46 | 61) {
                reply.extend([b'=', encoded.wrapping_add(64)]);
            } else {
                reply.push(encoded);
            }
        }
        reply.extend(b"\r\n");
    }
    reply.extend(format!("=yend size={length} crc32={crc:08x}\r\n.\r\n").as_bytes());
    reply
}

async fn serve_nntp_articles(
    listener: TcpListener,
    articles: BTreeMap<String, Vec<u8>>,
    stop: CancellationToken,
) {
    loop {
        let (socket, _) = tokio::select! {
            res = listener.accept() => match res {
                Ok(pair) => pair,
                Err(_) => break,
            },
            _ = stop.cancelled() => break,
        };
        let (reader, mut writer) = socket.into_split();
        let mut lines = BufReader::new(reader).lines();
        if writer.write_all(b"200 ready\r\n").await.is_err() {
            continue;
        }
        loop {
            let line = tokio::select! {
                res = lines.next_line() => match res {
                    Ok(Some(l)) => l,
                    _ => break,
                },
                _ = stop.cancelled() => break,
            };
            if line.eq_ignore_ascii_case("QUIT") {
                let _ = writer.write_all(b"205 bye\r\n").await;
                break;
            }
            if let Some(msg_id) = line
                .strip_prefix("BODY <")
                .and_then(|s| s.strip_suffix('>'))
            {
                if let Some(payload) = articles.get(msg_id) {
                    if writer.write_all(payload).await.is_err() {
                        break;
                    }
                } else {
                    let _ = writer.write_all(b"430 no such article\r\n").await;
                }
            } else {
                let _ = writer.write_all(b"500 unknown command\r\n").await;
            }
        }
    }
}

struct LoopbackFeedSpec<'a> {
    bad_title: &'a str,
    alt_title: &'a str,
    category: &'a str,
    bad_nzb: Option<String>,
    alt_nzb: String,
    phase2: Arc<AtomicBool>,
    alt_fetches: Arc<AtomicUsize>,
    bad_fetches: Arc<AtomicUsize>,
}

async fn serve_newznab_loopback_feed(
    listener: TcpListener,
    spec: LoopbackFeedSpec<'_>,
    stop: CancellationToken,
) {
    let addr = listener.local_addr().unwrap();
    let phase1_feed = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:newznab="http://www.newznab.com/DTD/2010/feeds/attributes/">
  <channel>
    <item>
      <title>{}</title>
      <guid>bad-1</guid>
      <link>http://{addr}/get/bad-1</link>
      <enclosure url="http://{addr}/get/bad-1" length="1048576000" type="application/x-nzb"/>
      <newznab:attr name="category" value="{}"/>
    </item>
  </channel>
</rss>"#,
        spec.bad_title, spec.category
    );
    let phase2_feed = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:newznab="http://www.newznab.com/DTD/2010/feeds/attributes/">
  <channel>
    <item>
      <title>{}</title>
      <guid>bad-1</guid>
      <link>http://{addr}/get/bad-1</link>
      <enclosure url="http://{addr}/get/bad-1" length="1048576000" type="application/x-nzb"/>
      <newznab:attr name="category" value="{}"/>
    </item>
    <item>
      <title>{}</title>
      <guid>alt-1</guid>
      <link>http://{addr}/get/alt-1</link>
      <enclosure url="http://{addr}/get/alt-1" length="1048576000" type="application/x-nzb"/>
      <newznab:attr name="category" value="{}"/>
    </item>
  </channel>
</rss>"#,
        spec.bad_title, spec.category, spec.alt_title, spec.category
    );

    loop {
        let (socket, _) = tokio::select! {
            res = listener.accept() => match res {
                Ok(pair) => pair,
                Err(_) => break,
            },
            _ = stop.cancelled() => break,
        };
        let mut conn = BufReader::new(socket);
        let mut req_line = String::new();
        if conn.read_line(&mut req_line).await.unwrap_or(0) == 0 {
            continue;
        }
        loop {
            let mut line = String::new();
            if conn.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                break;
            }
        }
        let path = req_line
            .split_whitespace()
            .nth(1)
            .unwrap_or("")
            .split('?')
            .next()
            .unwrap_or("");
        let is_phase2 = spec.phase2.load(Ordering::SeqCst);
        let (status, content_type, body) = if path == "/api" {
            let xml = if is_phase2 {
                phase2_feed.as_str()
            } else {
                phase1_feed.as_str()
            };
            ("200 OK", "application/xml", xml)
        } else if path == "/get/alt-1" {
            spec.alt_fetches.fetch_add(1, Ordering::SeqCst);
            ("200 OK", "application/x-nzb", spec.alt_nzb.as_str())
        } else if path == "/get/bad-1" {
            if !is_phase2 {
                if let Some(ref nzb) = spec.bad_nzb {
                    ("200 OK", "application/x-nzb", nzb.as_str())
                } else {
                    spec.bad_fetches.fetch_add(1, Ordering::SeqCst);
                    ("404 Not Found", "text/plain", "blocklisted release")
                }
            } else {
                spec.bad_fetches.fetch_add(1, Ordering::SeqCst);
                ("404 Not Found", "text/plain", "blocklisted release")
            }
        } else {
            ("404 Not Found", "text/plain", "not found")
        };
        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = conn.get_mut().write_all(resp.as_bytes()).await;
    }
}

async fn serve_newznab_loopback(
    listener: TcpListener,
    alt_nzb: String,
    alt_fetches: Arc<AtomicUsize>,
    bad_fetches: Arc<AtomicUsize>,
    stop: CancellationToken,
) {
    serve_newznab_loopback_feed(
        listener,
        LoopbackFeedSpec {
            bad_title: BAD_RELEASE_TITLE,
            alt_title: ALT_RELEASE_TITLE,
            category: "5000",
            bad_nzb: None,
            alt_nzb,
            phase2: Arc::new(AtomicBool::new(true)),
            alt_fetches,
            bad_fetches,
        },
        stop,
    )
    .await;
}

fn configure_tv_automation(manager: &MediaManager, root: &Path, download_dir: &Path) {
    let tv_root = root.join("tv");
    let movie_root = root.join("movies");
    fs::create_dir_all(&tv_root).expect("create tv_root");
    fs::create_dir_all(&movie_root).expect("create movie_root");
    fs::create_dir_all(download_dir).expect("create download_dir");

    manager.update_media_config(MediaConfig {
        tv_root: tv_root.clone(),
        movie_root: movie_root.clone(),
        tv_automation_enabled: true,
        tv_automation_dry_run: false,
        auto_import_on_complete: true,
        rss_sync_interval_secs: 3600,
        tv_metadata_refresh_interval_secs: 86400,
        metadata_backfill_enabled: false,
        ..Default::default()
    });
    manager.set_storage_media_roots(vec![tv_root, movie_root]);
    manager.set_storage_download_roots(vec![download_dir.to_path_buf()]);
}

#[cfg(feature = "media-movies")]
fn configure_movie_automation(manager: &MediaManager, root: &Path, download_dir: &Path) {
    let tv_root = root.join("tv");
    let movie_root = root.join("movies");
    fs::create_dir_all(&tv_root).expect("create tv_root");
    fs::create_dir_all(&movie_root).expect("create movie_root");
    fs::create_dir_all(download_dir).expect("create download_dir");

    manager.update_media_config(MediaConfig {
        tv_root: tv_root.clone(),
        movie_root: movie_root.clone(),
        movie_automation_enabled: true,
        movie_automation_dry_run: false,
        auto_import_on_complete: true,
        rss_sync_interval_secs: 3600,
        metadata_backfill_enabled: false,
        ..Default::default()
    });
    manager.set_storage_media_roots(vec![tv_root, movie_root]);
    manager.set_storage_download_roots(vec![download_dir.to_path_buf()]);
}

fn build_par2_nzb_for_media(
    fixture_dir: &Path,
    media_name: &str,
    corrupt_slices: usize,
) -> Result<(String, BTreeMap<String, Vec<u8>>)> {
    let payload: Vec<u8> = (0..128u8)
        .map(|i| i.wrapping_mul(3).wrapping_add(1))
        .collect();
    let media_path = fixture_dir.join(media_name);
    fs::write(&media_path, &payload)?;

    let status = Command::new("par2")
        .args(["create", "-q", "-s32", "-c1", "release.par2", media_name])
        .current_dir(fixture_dir)
        .status()?;
    assert!(status.success(), "local par2 create failed");

    // Corrupt `corrupt_slices` 32-byte slices when only 1 recovery block (-c1) exists.
    let mut damaged = payload;
    for slice in 0..corrupt_slices.min(4) {
        damaged[slice * 32] ^= 0xff;
    }
    let mut articles = BTreeMap::new();
    articles.insert(
        "bad-media@fixture".to_string(),
        yenc_article("bad-media@fixture", media_name, &damaged),
    );
    let mut xml = format!(
        "<nzb>{}",
        nzb_file_xml(media_name, &[(1, damaged.len(), "bad-media@fixture")])
    );

    let mut par_entries = Vec::new();
    for entry in fs::read_dir(fixture_dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".par2") {
            par_entries.push((name, entry.path()));
        }
    }
    par_entries.sort_by(|a, b| a.0.cmp(&b.0));
    assert!(
        par_entries.len() >= 2,
        "expected index and recovery .par2 files"
    );

    for (idx, (name, path)) in par_entries.into_iter().enumerate() {
        let bytes = fs::read(&path)?;
        let msg_id = format!("par-{idx}@fixture");
        articles.insert(msg_id.clone(), yenc_article(&msg_id, &name, &bytes));
        xml.push_str(&nzb_file_xml(&name, &[(1, bytes.len(), &msg_id)]));
    }
    xml.push_str("</nzb>");
    Ok((xml, articles))
}

fn build_irreparable_par2_nzb(fixture_dir: &Path) -> Result<(String, BTreeMap<String, Vec<u8>>)> {
    build_par2_nzb_for_media(fixture_dir, BAD_MEDIA_NAME, 4)
}

#[derive(Debug)]
struct Par2ExhaustionOutcome {
    tool: &'static str,
    state: TransferState,
    client_state: Option<String>,
    tracker_status: Option<String>,
    media_files_count: usize,
    import_pending: bool,
    exhausted_listed: bool,
}

async fn run_par2_helper_exhaustion_check(
    bad_doc: &str,
    bad_articles: &BTreeMap<String, Vec<u8>>,
    par2_tool: &'static str,
) -> Result<Par2ExhaustionOutcome> {
    let tmp = TempDirGuard::new("monarr-par2-compare");
    let root = tmp.0.canonicalize()?;

    let mut cfg = native_queue_config_at(&root);
    cfg.usenet.processing.enabled = true;
    cfg.usenet.processing.repair = true;
    cfg.usenet.verify_par2 = true;
    cfg.usenet.processing.par2_bin = par2_tool.into();
    cfg.usenet.processing.archive_bin = "monarr-archive".into();
    let nntp_listener = queue_test_provider(&mut cfg).await;
    let nntp_stop = CancellationToken::new();
    let nntp_task = tokio::spawn(serve_nntp_articles(
        nntp_listener,
        bad_articles.clone(),
        nntp_stop.clone(),
    ));

    let (db, manager, engine, _) = native_importer_with_indexers(&root, &cfg.usenet, &[]).await?;
    configure_tv_automation(&manager, &root, &cfg.usenet.download_dir);

    let item = manager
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
    fs::create_dir_all(&item.root_path)?;

    let now = chrono::Utc::now();
    let episode = CatalogNode {
        id: "episode-1".into(),
        catalog_item_id: item.id.clone(),
        parent_node_id: None,
        node_kind: CatalogNodeKind::Episode,
        index_number: Some(1),
        secondary_index: Some(1),
        title: "Episode 1".into(),
        monitored: true,
        air_or_release_at: Some(now - chrono::Duration::days(1)),
        status: NodeStatus::Wanted,
        cutoff_met: false,
        domain_meta: json!({}),
        created_at: now,
        updated_at: now,
    };
    db.upsert_catalog_node(&episode).await?;

    let hash = monarr_core::usenet_job_id("usenet", bad_doc.as_bytes());
    let mut binding = snatched_binding(&item, std::slice::from_ref(&episode), &hash);
    binding.indexer_id = Some("loopback".into());
    binding.release_title = BAD_RELEASE_TITLE.into();
    db.bind_usenet_intent("usenet", &binding).await?;

    let mut req =
        AddTransferRequest::from_source(TransferSource::NzbBytes(bad_doc.as_bytes().to_vec()));
    req.category = Some("tv".into());
    req.usenet_binding_id = Some(binding.id.clone());
    assert_eq!(engine.add_transfer(req).await?.info_hash, hash);

    let usenet_stop = CancellationToken::new();
    let usenet_task = tokio::spawn({
        let run_engine = engine.clone();
        let run_stop = usenet_stop.clone();
        async move { run_engine.run(run_stop).await }
    });
    let err_info = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Some(info) = engine.get_transfer(&hash).await.unwrap() {
                if info.state == TransferState::Error {
                    break info;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("par2 comparison queue did not reach TransferState::Error");

    let media_files_count = db.list_media_files(None).await?.len();
    let import_pending = matches!(
        db.usenet_import(&hash).await?,
        monarr_db::UsenetImport::Pending
    );
    let exhausted_listed = db
        .list_exhausted_video_repairs()
        .await?
        .iter()
        .any(|(_, b)| b.id == binding.id);

    usenet_stop.cancel();
    usenet_task.await.unwrap()?;
    nntp_stop.cancel();
    let _ = nntp_task.await;

    Ok(Par2ExhaustionOutcome {
        tool: par2_tool,
        state: err_info.state,
        client_state: err_info.client_state,
        tracker_status: err_info.tracker_status,
        media_files_count,
        import_pending,
        exhausted_listed,
    })
}

#[tokio::test]
#[ignore = "requires local par2, MONARR_TEST_WORKER_BIN, and platform process isolation"]
async fn native_repair_exhaustion_reopens_and_imports_one_alternative() -> Result<()> {
    let worker_bin = require_native_par2_tools();

    let tmp = TempDirGuard::new("monarr-native-repair");
    let root = tmp.0.canonicalize()?;
    let fixture_tmp = TempDirGuard::new("monarr-native-repair-fixture");
    let fixture_dir = fixture_tmp.0.canonicalize()?;

    let (bad_doc, bad_articles) = build_irreparable_par2_nzb(&fixture_dir)?;

    // External "par2" helper comparison check on the same irreparable PAR2 NZB.
    let external_outcome =
        run_par2_helper_exhaustion_check(&bad_doc, &bad_articles, "par2").await?;
    assert_eq!(external_outcome.tool, "par2");
    assert_eq!(external_outcome.state, TransferState::Error);
    assert_eq!(
        external_outcome.client_state.as_deref(),
        Some("repair_exhausted")
    );
    assert_eq!(
        external_outcome.tracker_status.as_deref(),
        Some(EXPECTED_EXHAUSTION_REASON)
    );
    assert_eq!(external_outcome.media_files_count, 0);
    assert!(external_outcome.import_pending);
    assert!(external_outcome.exhausted_listed);

    // Phase 1: Built-in native `monarr-par2` worker downloads damaged data + insufficient PAR2
    // via a confined worker_dir (invoking `worker_bin usenet-par2`) and persists TransferState::Error
    // with client_state = "repair_exhausted" and no publication.
    let worker_dir_guard = tempfile::Builder::new().prefix("mw-").tempdir_in("/tmp")?;
    let worker_dir = worker_dir_guard.path().canonicalize()?;
    let worker_stop = CancellationToken::new();
    let worker_task = spawn_mock_worker_socket(
        &worker_dir,
        MockWorkerBehavior::RealNative(worker_bin.clone()),
        worker_stop.clone(),
    )
    .await?;

    let mut cfg1 = native_queue_config_at(&root);
    cfg1.usenet.processing.enabled = true;
    cfg1.usenet.processing.repair = true;
    cfg1.usenet.verify_par2 = true;
    cfg1.usenet.processing.par2_bin = "monarr-par2".into();
    cfg1.usenet.processing.archive_bin = "monarr-archive".into();
    cfg1.usenet.processing.worker_dir = Some(worker_dir);
    let nntp1_listener = queue_test_provider(&mut cfg1).await;
    let nntp1_stop = CancellationToken::new();
    let nntp1_task = tokio::spawn(serve_nntp_articles(
        nntp1_listener,
        bad_articles,
        nntp1_stop.clone(),
    ));

    let (db, manager, engine, _) = native_importer_with_indexers(&root, &cfg1.usenet, &[]).await?;
    configure_tv_automation(&manager, &root, &cfg1.usenet.download_dir);

    let item = manager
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
    fs::create_dir_all(&item.root_path)?;

    let now = chrono::Utc::now();
    let aired_at = now - chrono::Duration::days(1);
    let episode = CatalogNode {
        id: "episode-1".into(),
        catalog_item_id: item.id.clone(),
        parent_node_id: None,
        node_kind: CatalogNodeKind::Episode,
        index_number: Some(1),
        secondary_index: Some(1),
        title: "Episode 1".into(),
        monitored: true,
        air_or_release_at: Some(aired_at),
        status: NodeStatus::Wanted,
        cutoff_met: false,
        domain_meta: json!({}),
        created_at: now,
        updated_at: now,
    };
    db.upsert_catalog_node(&episode).await?;

    let hash1 = monarr_core::usenet_job_id("usenet", bad_doc.as_bytes());
    let mut binding1 = snatched_binding(&item, std::slice::from_ref(&episode), &hash1);
    binding1.indexer_id = Some("loopback".into());
    binding1.release_title = BAD_RELEASE_TITLE.into();
    db.bind_usenet_intent("usenet", &binding1).await?;

    let mut request1 =
        AddTransferRequest::from_source(TransferSource::NzbBytes(bad_doc.into_bytes()));
    request1.category = Some("tv".into());
    request1.usenet_binding_id = Some(binding1.id.clone());
    assert_eq!(engine.add_transfer(request1).await?.info_hash, hash1);

    let usenet1_stop = CancellationToken::new();
    let usenet1_task = tokio::spawn({
        let run_engine = engine.clone();
        let run_stop = usenet1_stop.clone();
        async move { run_engine.run(run_stop).await }
    });

    let err_info = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Some(info) = engine.get_transfer(&hash1).await.unwrap() {
                if info.state == TransferState::Error {
                    break info;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("native queue did not reach TransferState::Error after PAR2 exhaustion");

    let native_outcome = Par2ExhaustionOutcome {
        tool: "monarr-par2",
        state: err_info.state,
        client_state: err_info.client_state.clone(),
        tracker_status: err_info.tracker_status.clone(),
        media_files_count: db.list_media_files(None).await?.len(),
        import_pending: matches!(
            db.usenet_import(&hash1).await?,
            monarr_db::UsenetImport::Pending
        ),
        exhausted_listed: db
            .list_exhausted_video_repairs()
            .await?
            .iter()
            .any(|(_, b)| b.id == binding1.id),
    };
    assert_eq!(native_outcome.tool, "monarr-par2");
    assert_eq!(native_outcome.state, external_outcome.state);
    assert_eq!(
        native_outcome.client_state.as_deref(),
        Some("repair_exhausted"),
        "unexpected client_state; tracker_status={:?}",
        native_outcome.tracker_status
    );
    assert_eq!(native_outcome.client_state, external_outcome.client_state);
    assert_eq!(
        native_outcome.tracker_status.as_deref(),
        Some(EXPECTED_EXHAUSTION_REASON)
    );
    assert_eq!(
        native_outcome.tracker_status,
        external_outcome.tracker_status
    );
    assert_eq!(native_outcome.media_files_count, 0);
    assert_eq!(
        native_outcome.media_files_count,
        external_outcome.media_files_count
    );
    assert!(native_outcome.import_pending);
    assert_eq!(
        native_outcome.import_pending,
        external_outcome.import_pending
    );
    assert!(native_outcome.exhausted_listed);
    assert_eq!(
        native_outcome.exhausted_listed,
        external_outcome.exhausted_listed
    );

    usenet1_stop.cancel();
    usenet1_task.await.unwrap()?;
    worker_stop.cancel();
    let _ = worker_task.await;
    drop(worker_dir_guard);
    nntp1_stop.cancel();
    let _ = nntp1_task.await;
    drop((manager, db, engine));

    // Phase 2: Reopen same DB, start TvMediaModule so its reconcile timer recovers
    // the failed binding, blocklists the exhausted release, grabs one eligible
    // alternative from the loopback Newznab provider, and imports it.
    let alt_payload = b"alternative playable payload 1".to_vec();
    let alt_doc = format!(
        "<nzb>{}</nzb>",
        nzb_file_xml(
            ALT_MEDIA_NAME,
            &[(1, alt_payload.len(), "alt-media@fixture")]
        )
    );
    let hash2 = monarr_core::usenet_job_id("usenet", alt_doc.as_bytes());
    assert_ne!(hash1, hash2);

    let mut alt_articles = BTreeMap::new();
    alt_articles.insert(
        "alt-media@fixture".to_string(),
        yenc_article("alt-media@fixture", ALT_MEDIA_NAME, &alt_payload),
    );

    let mut cfg2 = native_queue_config_at(&root);
    cfg2.usenet.processing.enabled = true;
    cfg2.usenet.processing.repair = true;
    cfg2.usenet.verify_par2 = true;
    cfg2.usenet.processing.par2_bin = "monarr-par2".into();
    cfg2.usenet.processing.archive_bin = "monarr-archive".into();
    let nntp2_listener = queue_test_provider(&mut cfg2).await;
    let nntp2_stop = CancellationToken::new();
    let nntp2_task = tokio::spawn(serve_nntp_articles(
        nntp2_listener,
        alt_articles,
        nntp2_stop.clone(),
    ));

    let indexer_listener = TcpListener::bind("127.0.0.1:0").await?;
    let indexer_addr = indexer_listener.local_addr()?;
    let alt_fetches = Arc::new(AtomicUsize::new(0));
    let bad_fetches = Arc::new(AtomicUsize::new(0));
    let indexer_stop = CancellationToken::new();
    let indexer_task = tokio::spawn(serve_newznab_loopback(
        indexer_listener,
        alt_doc,
        Arc::clone(&alt_fetches),
        Arc::clone(&bad_fetches),
        indexer_stop.clone(),
    ));

    let indexer_cfg = IndexerConfig {
        id: "loopback".into(),
        name: "Loopback Newznab".into(),
        url: format!("http://{indexer_addr}/api"),
        kind: IndexerKind::Newznab,
        categories: vec![5000],
        burst: 30,
        requests_per_minute: 120,
        ..Default::default()
    };

    let (db, manager, engine, _) =
        native_importer_with_indexers(&root, &cfg2.usenet, &[indexer_cfg]).await?;
    configure_tv_automation(&manager, &root, &cfg2.usenet.download_dir);

    let failed_checkpoint = engine
        .get_transfer(&hash1)
        .await?
        .expect("reopened DB must retain exhausted transfer checkpoint");
    assert_eq!(failed_checkpoint.state, TransferState::Error);
    assert_eq!(
        failed_checkpoint.client_state.as_deref(),
        Some("repair_exhausted")
    );

    let usenet2_stop = CancellationToken::new();
    let usenet2_task = tokio::spawn({
        let run_engine = engine.clone();
        let run_stop = usenet2_stop.clone();
        async move { run_engine.run(run_stop).await }
    });

    let tv_module = TvMediaModule::new(Arc::new(manager.clone()));
    let tv_stop = CancellationToken::new();
    let tv_task = tokio::spawn({
        let run_stop = tv_stop.clone();
        async move { tv_module.run(run_stop).await }
    });

    if tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let files = db.list_media_files(Some(item.id.clone())).await.unwrap();
            let alt_bindings = db.find_transfer_bindings_by_hash(&hash2).await.unwrap();
            if files.len() == 1
                && alt_bindings.len() == 1
                && alt_bindings[0].state == TransferBindingState::Imported
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .is_err()
    {
        let files_count = db
            .list_media_files(Some(item.id.clone()))
            .await
            .map(|v| v.len())
            .unwrap_or(0);
        let grabs_count = db
            .list_grab_history_for_item(&item.id)
            .await
            .map(|v| v.len())
            .unwrap_or(0);
        let bindings_diag = db
            .list_transfer_bindings_for_item(&item.id)
            .await
            .map(|bs| {
                bs.into_iter()
                    .map(|b| {
                        format!(
                            "{}:{}:{:?}:bl={}:reason={:?}",
                            b.id, b.info_hash, b.state, b.blocklisted, b.blocklist_reason
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let queue_diag = engine
            .list_transfers()
            .await
            .map(|ts| {
                ts.into_iter()
                    .map(|t| {
                        format!(
                            "{}:{:?}:cs={:?}:ts={:?}",
                            t.info_hash, t.state, t.client_state, t.tracker_status
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        panic!(
            "TvMediaModule reconcile did not grab and import replacement release \
             (files={files_count}, grabs={grabs_count}, bad_fetches={}, alt_fetches={}, \
             bindings={bindings_diag:?}, queue={queue_diag:?})",
            bad_fetches.load(Ordering::SeqCst),
            alt_fetches.load(Ordering::SeqCst),
        );
    }

    tv_stop.cancel();
    tv_task.await.unwrap()?;
    usenet2_stop.cancel();
    usenet2_task.await.unwrap()?;
    indexer_stop.cancel();
    let _ = indexer_task.await;
    nntp2_stop.cancel();
    let _ = nntp2_task.await;

    assert_eq!(bad_fetches.load(Ordering::SeqCst), 0);
    assert_eq!(alt_fetches.load(Ordering::SeqCst), 1);

    let all_bindings = db.list_transfer_bindings_for_item(&item.id).await?;
    assert_eq!(all_bindings.len(), 2);
    let exhausted_binding = all_bindings
        .iter()
        .find(|b| b.id == binding1.id)
        .expect("missing original binding");
    assert_eq!(exhausted_binding.state, TransferBindingState::Blocklisted);
    assert!(exhausted_binding.blocklisted);
    assert_eq!(
        exhausted_binding.blocklist_reason.as_deref(),
        Some("repair_exhausted")
    );
    let replacement_binding = all_bindings
        .iter()
        .find(|b| b.info_hash == hash2)
        .expect("missing replacement binding");
    assert_eq!(replacement_binding.release_title, ALT_RELEASE_TITLE);
    assert_eq!(replacement_binding.state, TransferBindingState::Imported);

    let media_files = db.list_media_files(Some(item.id.clone())).await?;
    assert_eq!(media_files.len(), 1);
    let published = &media_files[0];
    assert!(published.path.starts_with(root.join("tv")));
    assert_eq!(fs::read(&published.path)?, alt_payload);
    let details = db
        .get_media_file_details(&published.id)
        .await?
        .expect("missing media file details");
    assert_eq!(details.node_ids, vec![episode.id.clone()]);
    let nodes = db.list_catalog_nodes(&item.id).await?;
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].status, NodeStatus::Available);

    let grabs = db.list_grab_history_for_item(&item.id).await?;
    assert_eq!(grabs.len(), 3);
    let failed_grabs: Vec<_> = grabs.iter().filter(|g| g.outcome == "failed").collect();
    assert_eq!(failed_grabs.len(), 1);
    assert_eq!(failed_grabs[0].info_hash.as_deref(), Some(hash1.as_str()));
    assert_eq!(failed_grabs[0].reason.as_deref(), Some("repair_exhausted"));
    assert_eq!(
        failed_grabs[0].node_id.as_deref(),
        Some(episode.id.as_str())
    );
    assert!(
        db.is_release_blocklisted(Some(&hash1), BAD_RELEASE_TITLE)
            .await?
    );
    let item_id_for_bl = item.id.clone();
    let scoped_blocklist_count: i64 = db
        .with_conn(move |conn| {
            conn.query_row(
                "SELECT count(*) FROM blocklist_entries WHERE catalog_item_id = ?1",
                [&item_id_for_bl],
                |r| r.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;
    assert_eq!(scoped_blocklist_count, 1);

    let persisted_err = engine
        .get_transfer(&hash1)
        .await?
        .expect("original error checkpoint missing after replacement");
    assert_eq!(persisted_err.state, TransferState::Error);
    assert_eq!(
        persisted_err.client_state.as_deref(),
        Some("repair_exhausted")
    );
    drop((manager, db, engine));

    // Phase 3: Second restart offline; wait past the 2s reconcile tick to prove no replay.
    let mut cfg3 = native_queue_config_at(&root);
    cfg3.usenet.servers.clear();
    let (db, manager, engine, _) = native_importer_with_indexers(&root, &cfg3.usenet, &[]).await?;
    configure_tv_automation(&manager, &root, &cfg3.usenet.download_dir);

    let tv_module3 = TvMediaModule::new(Arc::new(manager.clone()));
    let tv3_stop = CancellationToken::new();
    let tv3_task = tokio::spawn({
        let run_stop = tv3_stop.clone();
        async move { tv_module3.run(run_stop).await }
    });
    tokio::time::sleep(Duration::from_millis(2600)).await;
    tv3_stop.cancel();
    tv3_task.await.unwrap()?;

    assert!(db.list_exhausted_video_repairs().await?.is_empty());
    assert!(engine.poll_delta_completions().await?.is_empty());
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);

    let files_after = db.list_media_files(Some(item.id.clone())).await?;
    assert_eq!(files_after.len(), 1);
    assert_eq!(files_after[0].id, published.id);
    assert_eq!(fs::read(&files_after[0].path)?, alt_payload);
    assert_eq!(db.list_transfer_bindings_for_item(&item.id).await?.len(), 2);
    assert_eq!(db.list_grab_history_for_item(&item.id).await?.len(), 3);
    assert_eq!(
        engine
            .get_transfer(&hash1)
            .await?
            .unwrap()
            .client_state
            .as_deref(),
        Some("repair_exhausted")
    );

    Ok(())
}

#[cfg(feature = "media-movies")]
#[tokio::test]
#[ignore = "requires local par2, MONARR_TEST_WORKER_BIN, and platform process isolation"]
async fn native_movie_repair_exhaustion_reopens_and_imports_one_alternative() -> Result<()> {
    let worker_bin = require_native_par2_tools();

    let tmp = TempDirGuard::new("monarr-native-movie-repair");
    let root = tmp.0.canonicalize()?;
    let fixture_tmp = TempDirGuard::new("monarr-native-movie-repair-fixture");
    let fixture_dir = fixture_tmp.0.canonicalize()?;

    let (bad_doc, bad_articles) = build_par2_nzb_for_media(&fixture_dir, BAD_MOVIE_MEDIA_NAME, 4)?;

    // Phase 1: Single-version Movie downloads damaged data + insufficient PAR2 via `monarr-par2`
    // in a confined worker_dir and persists TransferState::Error with client_state = "repair_exhausted".
    let worker_dir_guard = tempfile::Builder::new().prefix("mw-").tempdir_in("/tmp")?;
    let worker_dir = worker_dir_guard.path().canonicalize()?;
    let worker_stop = CancellationToken::new();
    let worker_task = spawn_mock_worker_socket(
        &worker_dir,
        MockWorkerBehavior::RealNative(worker_bin),
        worker_stop.clone(),
    )
    .await?;

    let mut cfg1 = native_queue_config_at(&root);
    cfg1.usenet.processing.enabled = true;
    cfg1.usenet.processing.repair = true;
    cfg1.usenet.verify_par2 = true;
    cfg1.usenet.processing.par2_bin = "monarr-par2".into();
    cfg1.usenet.processing.archive_bin = "monarr-archive".into();
    cfg1.usenet.processing.worker_dir = Some(worker_dir);
    let nntp1_listener = queue_test_provider(&mut cfg1).await;
    let nntp1_stop = CancellationToken::new();
    let nntp1_task = tokio::spawn(serve_nntp_articles(
        nntp1_listener,
        bad_articles,
        nntp1_stop.clone(),
    ));

    let (db, manager, engine, _) = native_importer_with_indexers(&root, &cfg1.usenet, &[]).await?;
    configure_movie_automation(&manager, &root, &cfg1.usenet.download_dir);

    let now = chrono::Utc::now();
    let mut item = manager
        .add_item(AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Night Ferry".into(),
            year: Some(2024),
            external_id: Some("tt9990001".into()),
            quality_profile: None,
            monitored: true,
            root_path: None,
        })
        .await?;
    item.metadata_json = json!({
        "imdb_id": "tt9990001",
        "digital_release": (now - chrono::Duration::days(30)).to_rfc3339(),
    });
    db.upsert_catalog_item(&item).await?;
    fs::create_dir_all(&item.root_path)?;

    let hash1 = monarr_core::usenet_job_id("usenet", bad_doc.as_bytes());
    let mut binding1 = snatched_binding(&item, &[], &hash1);
    binding1.indexer_id = Some("loopback".into());
    binding1.release_title = BAD_MOVIE_RELEASE_TITLE.into();
    db.bind_usenet_intent("usenet", &binding1).await?;

    let mut request1 =
        AddTransferRequest::from_source(TransferSource::NzbBytes(bad_doc.into_bytes()));
    request1.category = Some("movies".into());
    request1.usenet_binding_id = Some(binding1.id.clone());
    assert_eq!(engine.add_transfer(request1).await?.info_hash, hash1);

    let usenet1_stop = CancellationToken::new();
    let usenet1_task = tokio::spawn({
        let run_engine = engine.clone();
        let run_stop = usenet1_stop.clone();
        async move { run_engine.run(run_stop).await }
    });

    let err_info = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Some(info) = engine.get_transfer(&hash1).await.unwrap() {
                if info.state == TransferState::Error {
                    break info;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("native movie queue did not reach TransferState::Error after PAR2 exhaustion");

    assert_eq!(err_info.client_state.as_deref(), Some("repair_exhausted"));
    assert_eq!(
        err_info.tracker_status.as_deref(),
        Some(EXPECTED_EXHAUSTION_REASON)
    );
    assert!(db.list_media_files(None).await?.is_empty());
    assert!(matches!(
        db.usenet_import(&hash1).await?,
        monarr_db::UsenetImport::Pending
    ));

    usenet1_stop.cancel();
    usenet1_task.await.unwrap()?;
    worker_stop.cancel();
    let _ = worker_task.await;
    drop(worker_dir_guard);
    nntp1_stop.cancel();
    let _ = nntp1_task.await;
    drop((manager, db, engine));

    // Phase 2: Reopen same DB, start MovieMediaModule -> blocklists bad movie release,
    // grabs 1 alternative from loopback Newznab, and imports it into movies root.
    let alt_payload = b"alternative playable movie payload 1".to_vec();
    let alt_doc = format!(
        "<nzb>{}</nzb>",
        nzb_file_xml(
            ALT_MOVIE_MEDIA_NAME,
            &[(1, alt_payload.len(), "alt-movie@fixture")]
        )
    );
    let hash2 = monarr_core::usenet_job_id("usenet", alt_doc.as_bytes());
    assert_ne!(hash1, hash2);

    let mut alt_articles = BTreeMap::new();
    alt_articles.insert(
        "alt-movie@fixture".to_string(),
        yenc_article("alt-movie@fixture", ALT_MOVIE_MEDIA_NAME, &alt_payload),
    );

    let mut cfg2 = native_queue_config_at(&root);
    cfg2.usenet.processing.enabled = true;
    cfg2.usenet.processing.repair = true;
    cfg2.usenet.verify_par2 = true;
    cfg2.usenet.processing.par2_bin = "monarr-par2".into();
    cfg2.usenet.processing.archive_bin = "monarr-archive".into();
    let nntp2_listener = queue_test_provider(&mut cfg2).await;
    let nntp2_stop = CancellationToken::new();
    let nntp2_task = tokio::spawn(serve_nntp_articles(
        nntp2_listener,
        alt_articles,
        nntp2_stop.clone(),
    ));

    let indexer_listener = TcpListener::bind("127.0.0.1:0").await?;
    let indexer_addr = indexer_listener.local_addr()?;
    let alt_fetches = Arc::new(AtomicUsize::new(0));
    let bad_fetches = Arc::new(AtomicUsize::new(0));
    let indexer_stop = CancellationToken::new();
    let indexer_task = tokio::spawn(serve_newznab_loopback_feed(
        indexer_listener,
        LoopbackFeedSpec {
            bad_title: BAD_MOVIE_RELEASE_TITLE,
            alt_title: ALT_MOVIE_RELEASE_TITLE,
            category: "2000",
            bad_nzb: None,
            alt_nzb: alt_doc,
            phase2: Arc::new(AtomicBool::new(true)),
            alt_fetches: Arc::clone(&alt_fetches),
            bad_fetches: Arc::clone(&bad_fetches),
        },
        indexer_stop.clone(),
    ));

    let indexer_cfg = IndexerConfig {
        id: "loopback".into(),
        name: "Loopback Newznab".into(),
        url: format!("http://{indexer_addr}/api"),
        kind: IndexerKind::Newznab,
        categories: vec![2000],
        burst: 30,
        requests_per_minute: 120,
        ..Default::default()
    };

    let (db, manager, engine, _) =
        native_importer_with_indexers(&root, &cfg2.usenet, &[indexer_cfg]).await?;
    configure_movie_automation(&manager, &root, &cfg2.usenet.download_dir);

    let usenet2_stop = CancellationToken::new();
    let usenet2_task = tokio::spawn({
        let run_engine = engine.clone();
        let run_stop = usenet2_stop.clone();
        async move { run_engine.run(run_stop).await }
    });

    let movie_module = MovieMediaModule::new(Arc::new(manager.clone()));
    let movie_stop = CancellationToken::new();
    let movie_task = tokio::spawn({
        let run_stop = movie_stop.clone();
        async move { movie_module.run(run_stop).await }
    });

    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let files = db.list_media_files(Some(item.id.clone())).await.unwrap();
            let alt_bindings = db.find_transfer_bindings_by_hash(&hash2).await.unwrap();
            if files.len() == 1
                && alt_bindings.len() == 1
                && alt_bindings[0].state == TransferBindingState::Imported
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("MovieMediaModule reconcile did not grab and import replacement release");

    movie_stop.cancel();
    movie_task.await.unwrap()?;
    usenet2_stop.cancel();
    usenet2_task.await.unwrap()?;
    indexer_stop.cancel();
    let _ = indexer_task.await;
    nntp2_stop.cancel();
    let _ = nntp2_task.await;

    assert_eq!(bad_fetches.load(Ordering::SeqCst), 0);
    assert_eq!(alt_fetches.load(Ordering::SeqCst), 1);

    let all_bindings = db.list_transfer_bindings_for_item(&item.id).await?;
    assert_eq!(all_bindings.len(), 2);
    let exhausted_binding = all_bindings
        .iter()
        .find(|b| b.id == binding1.id)
        .expect("missing original movie binding");
    assert_eq!(exhausted_binding.state, TransferBindingState::Blocklisted);
    assert!(exhausted_binding.blocklisted);
    assert_eq!(
        exhausted_binding.blocklist_reason.as_deref(),
        Some("repair_exhausted")
    );
    let replacement_binding = all_bindings
        .iter()
        .find(|b| b.info_hash == hash2)
        .expect("missing replacement movie binding");
    assert_eq!(replacement_binding.release_title, ALT_MOVIE_RELEASE_TITLE);
    assert_eq!(replacement_binding.state, TransferBindingState::Imported);

    let media_files = db.list_media_files(Some(item.id.clone())).await?;
    assert_eq!(media_files.len(), 1);
    let published = &media_files[0];
    assert!(published.path.starts_with(root.join("movies")));
    assert_eq!(fs::read(&published.path)?, alt_payload);
    assert!(
        db.is_release_blocklisted(Some(&hash1), BAD_MOVIE_RELEASE_TITLE)
            .await?
    );
    drop((manager, db, engine));

    // Phase 3: Offline restart past 2s reconcile tick proves zero replay.
    let mut cfg3 = native_queue_config_at(&root);
    cfg3.usenet.servers.clear();
    let (db, manager, engine, _) = native_importer_with_indexers(&root, &cfg3.usenet, &[]).await?;
    configure_movie_automation(&manager, &root, &cfg3.usenet.download_dir);

    let movie_module3 = MovieMediaModule::new(Arc::new(manager.clone()));
    let movie3_stop = CancellationToken::new();
    let movie3_task = tokio::spawn({
        let run_stop = movie3_stop.clone();
        async move { movie_module3.run(run_stop).await }
    });
    tokio::time::sleep(Duration::from_millis(2600)).await;
    movie3_stop.cancel();
    movie3_task.await.unwrap()?;

    assert!(db.list_exhausted_video_repairs().await?.is_empty());
    assert!(engine.poll_delta_completions().await?.is_empty());
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    let files_after = db.list_media_files(Some(item.id.clone())).await?;
    assert_eq!(files_after.len(), 1);
    assert_eq!(files_after[0].id, published.id);
    assert_eq!(fs::read(&files_after[0].path)?, alt_payload);

    Ok(())
}

struct DaemonChildGuard(tokio::process::Child);

impl Drop for DaemonChildGuard {
    fn drop(&mut self) {
        let _ = self.0.start_kill();
    }
}

fn pick_free_port() -> Result<u16> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}

async fn stop_daemon(mut guard: DaemonChildGuard) -> Result<()> {
    if let Some(pid) = guard.0.id() {
        #[cfg(unix)]
        {
            let _ = Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .status();
        }
        #[cfg(not(unix))]
        {
            let _ = guard.0.start_kill();
        }
    }
    if tokio::time::timeout(Duration::from_secs(15), guard.0.wait())
        .await
        .is_err()
    {
        let _ = guard.0.start_kill();
        let _ = guard.0.wait().await;
    }
    Ok(())
}

async fn wait_for_daemon_ready(
    http: &reqwest::Client,
    base_url: &str,
    guard: &mut DaemonChildGuard,
    log_path: &Path,
) -> Result<()> {
    let url = format!("{base_url}/api/v1/transfers");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(status) = guard.0.try_wait()? {
            let log = fs::read_to_string(log_path).unwrap_or_default();
            panic!("daemon exited prematurely ({status}) before becoming ready; log:\n{log}");
        }
        if let Ok(resp) = http
            .get(&url)
            .header("X-Api-Key", "test-web-admin")
            .send()
            .await
        {
            if resp.status().is_success() {
                return Ok(());
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for daemon at {url}; log:\n{}",
            fs::read_to_string(log_path).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

struct DaemonConfigParams<'a> {
    data_dir: &'a Path,
    download_dir: &'a Path,
    tv_root: &'a Path,
    movie_root: &'a Path,
    staging_dir: &'a Path,
    web_port: u16,
    nntp_port: u16,
    indexer_port: u16,
    tv_automation_enabled: bool,
}

fn write_daemon_config_toml(path: &Path, params: &DaemonConfigParams<'_>) -> Result<()> {
    let q = |p: &Path| serde_json::to_string(&p.display().to_string()).unwrap();
    let toml = format!(
        r#"[general]
data_dir = {data_dir}
log_level = "info"
shutdown_timeout_secs = 5

[modules]
indexers = true
bt_external = false
usenet = true
media_tv = true
media_movies = false
media_subtitles = false
media_feeds = false
music_catalog = false
book_catalog = false
illustrated_catalog = false
crossseed = false
guardian = false
racer = false
transcode = false
integrity = false
collections = false
policy_sync = false
requests = false
retention = false
notifications = false
live_tv = false
horizon = false
mediaserver = false
plex = false
web = true
mcp = false

[web]
bind_addr = "127.0.0.1:{web_port}"
auth_bypass_local_lan = true
auth_token = "test-web-admin"
enable_ui = false
enable_mcp_http = false

[storage]
download_roots = [{download_dir}]
media_roots = [{tv_root}, {movie_root}]
staging_dir = {staging_dir}
import_mode = "copy"

[media]
tv_root = {tv_root}
movie_root = {movie_root}
tv_automation_enabled = {tv_automation_enabled}
tv_automation_dry_run = false
auto_import_on_complete = true
rss_sync_interval_secs = 3600
tv_metadata_refresh_interval_secs = 86400
metadata_backfill_enabled = false

[usenet]
download_dir = {download_dir}
verify_par2 = true
default_instance = "usenet"

[usenet.processing]
enabled = true
repair = true
par2_bin = "monarr-par2"
archive_bin = "monarr-archive"

[[usenet.servers]]
name = "local"
host = "127.0.0.1"
port = {nntp_port}
use_tls = false
connections = 1
priority = 0

[[indexers]]
id = "loopback"
name = "Loopback Newznab"
kind = "newznab"
url = "http://127.0.0.1:{indexer_port}/api"
categories = [5000]
burst = 30
requests_per_minute = 120
"#,
        data_dir = q(params.data_dir),
        download_dir = q(params.download_dir),
        tv_root = q(params.tv_root),
        movie_root = q(params.movie_root),
        staging_dir = q(params.staging_dir),
        web_port = params.web_port,
        tv_automation_enabled = params.tv_automation_enabled,
        nntp_port = params.nntp_port,
        indexer_port = params.indexer_port,
    );
    fs::write(path, toml)?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires local par2, MONARR_TEST_WORKER_BIN, and platform process isolation"]
async fn built_daemon_native_par2_helper_recovers_via_own_current_exe() -> Result<()> {
    let worker_bin = require_native_par2_tools();

    let tmp = TempDirGuard::new("monarr-daemon-par2");
    let root = tmp.0.canonicalize()?;
    let fixture_tmp = TempDirGuard::new("monarr-daemon-par2-fixture");
    let fixture_dir = fixture_tmp.0.canonicalize()?;

    let data_dir = root.join("data");
    let download_dir = root.join("downloads");
    let tv_root = root.join("tv");
    let movie_root = root.join("movies");
    let staging_dir = root.join("staging");
    for d in [
        &data_dir,
        &download_dir,
        &tv_root,
        &movie_root,
        &staging_dir,
    ] {
        fs::create_dir_all(d)?;
    }

    let (bad_doc, bad_articles) = build_irreparable_par2_nzb(&fixture_dir)?;
    let alt_payload = b"alternative playable daemon payload 1".to_vec();
    let alt_doc = format!(
        "<nzb>{}</nzb>",
        nzb_file_xml(
            ALT_MEDIA_NAME,
            &[(1, alt_payload.len(), "alt-daemon@fixture")]
        )
    );
    let hash1 = monarr_core::usenet_job_id("usenet", bad_doc.as_bytes());
    let hash2 = monarr_core::usenet_job_id("usenet", alt_doc.as_bytes());
    assert_ne!(hash1, hash2);

    let mut alt_articles = BTreeMap::new();
    alt_articles.insert(
        "alt-daemon@fixture".to_string(),
        yenc_article("alt-daemon@fixture", ALT_MEDIA_NAME, &alt_payload),
    );

    let nntp1_listener = TcpListener::bind("127.0.0.1:0").await?;
    let nntp1_port = nntp1_listener.local_addr()?.port();
    let nntp1_stop = CancellationToken::new();
    let nntp1_task = tokio::spawn(serve_nntp_articles(
        nntp1_listener,
        bad_articles,
        nntp1_stop.clone(),
    ));

    let nntp2_listener = TcpListener::bind("127.0.0.1:0").await?;
    let nntp2_port = nntp2_listener.local_addr()?.port();
    let nntp2_stop = CancellationToken::new();
    let nntp2_task = tokio::spawn(serve_nntp_articles(
        nntp2_listener,
        alt_articles,
        nntp2_stop.clone(),
    ));

    let indexer_listener = TcpListener::bind("127.0.0.1:0").await?;
    let indexer_addr = indexer_listener.local_addr()?;
    let phase2 = Arc::new(AtomicBool::new(false));
    let alt_fetches = Arc::new(AtomicUsize::new(0));
    let bad_fetches = Arc::new(AtomicUsize::new(0));
    let indexer_stop = CancellationToken::new();
    let indexer_task = tokio::spawn(serve_newznab_loopback_feed(
        indexer_listener,
        LoopbackFeedSpec {
            bad_title: BAD_RELEASE_TITLE,
            alt_title: ALT_RELEASE_TITLE,
            category: "5000",
            bad_nzb: Some(bad_doc),
            alt_nzb: alt_doc,
            phase2: Arc::clone(&phase2),
            alt_fetches: Arc::clone(&alt_fetches),
            bad_fetches: Arc::clone(&bad_fetches),
        },
        indexer_stop.clone(),
    ));

    // Phase 1: Spawn `monarr -c <toml1> serve` with MONARR_TEST_WORKER_BIN pointing to a
    // nonexistent path to prove the shipped daemon ignores it and resolves via `current_exe()`.
    let web_port1 = pick_free_port()?;
    let cfg1_path = root.join("config1.toml");
    write_daemon_config_toml(
        &cfg1_path,
        &DaemonConfigParams {
            data_dir: &data_dir,
            download_dir: &download_dir,
            tv_root: &tv_root,
            movie_root: &movie_root,
            staging_dir: &staging_dir,
            web_port: web_port1,
            nntp_port: nntp1_port,
            indexer_port: indexer_addr.port(),
            tv_automation_enabled: false,
        },
    )?;

    let log1_path = root.join("daemon1.log");
    let log1_out = fs::File::create(&log1_path)?;
    let log1_err = log1_out.try_clone()?;
    let child1 = tokio::process::Command::new(&worker_bin)
        .arg("-c")
        .arg(&cfg1_path)
        .arg("serve")
        .env(
            "MONARR_TEST_WORKER_BIN",
            "/nonexistent/must-be-ignored-by-daemon",
        )
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(log1_out))
        .stderr(std::process::Stdio::from(log1_err))
        .spawn()?;
    let mut daemon1 = DaemonChildGuard(child1);

    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let base1 = format!("http://127.0.0.1:{web_port1}");
    wait_for_daemon_ready(&http, &base1, &mut daemon1, &log1_path).await?;

    let item_resp: Value = http
        .post(format!("{base1}/api/v1/library"))
        .header("X-Api-Key", "test-web-admin")
        .json(&json!({
            "kind": "tv",
            "title": "Night Ferry",
            "year": 2024,
            "monitored": true,
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let item_id = item_resp["id"]
        .as_str()
        .expect("missing library item id")
        .to_owned();

    let ep_resp: Value = http
        .post(format!("{base1}/api/v1/library/{item_id}/nodes"))
        .header("X-Api-Key", "test-web-admin")
        .json(&json!({
            "node_kind": "episode",
            "index_number": 1,
            "secondary_index": 1,
            "title": "Episode 1",
            "monitored": true,
            "air_or_release_at": (chrono::Utc::now() - chrono::Duration::days(1)).to_rfc3339(),
            "status": "wanted",
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let node_id = ep_resp["id"]
        .as_str()
        .expect("missing episode node id")
        .to_owned();

    let grab_resp: Value = http
        .post(format!("{base1}/api/v1/library/{item_id}/grab"))
        .header("X-Api-Key", "test-web-admin")
        .json(&json!({
            "candidate": {
                "id": "bad-1",
                "indexer_id": "loopback",
                "indexer_name": "Loopback Newznab",
                "title": BAD_RELEASE_TITLE,
                "download_url": format!("http://{indexer_addr}/get/bad-1"),
                "info_hash": null,
                "size_bytes": 1048576000u64,
                "seeders": null,
                "leechers": null,
                "is_freeleech": false,
                "download_volume_factor": 1.0,
                "upload_volume_factor": 1.0,
                "published_at": null,
                "categories": [5000],
                "imdb_id": null,
                "tmdb_id": null,
                "tvdb_id": null,
                "protocol": "usenet",
                "extra": {}
            },
            "node_ids": [node_id],
            "category": "tv",
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(grab_resp["info_hash"].as_str(), Some(hash1.as_str()));

    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let body: Value = http
                .get(format!("{base1}/api/v1/transfers"))
                .header("X-Api-Key", "test-web-admin")
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            let found = body["transfers"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|t| t["info_hash"].as_str() == Some(hash1.as_str()));
            if let Some(t) = found {
                if t["state"].as_str() == Some("error") {
                    assert_eq!(t["client_state"].as_str(), Some("repair_exhausted"));
                    assert_eq!(
                        t["tracker_status"].as_str(),
                        Some(EXPECTED_EXHAUSTION_REASON)
                    );
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("daemon1 did not persist repair_exhausted over /api/v1/transfers");

    stop_daemon(daemon1).await?;
    nntp1_stop.cancel();
    let _ = nntp1_task.await;

    // Phase 2: Restart daemon with loopback Newznab alternative enabled (`tv_automation_enabled = true`)
    // and MONARR_TEST_WORKER_BIN still pointing to a nonexistent path.
    phase2.store(true, Ordering::SeqCst);
    let web_port2 = pick_free_port()?;
    let cfg2_path = root.join("config2.toml");
    write_daemon_config_toml(
        &cfg2_path,
        &DaemonConfigParams {
            data_dir: &data_dir,
            download_dir: &download_dir,
            tv_root: &tv_root,
            movie_root: &movie_root,
            staging_dir: &staging_dir,
            web_port: web_port2,
            nntp_port: nntp2_port,
            indexer_port: indexer_addr.port(),
            tv_automation_enabled: true,
        },
    )?;

    let log2_path = root.join("daemon2.log");
    let log2_out = fs::File::create(&log2_path)?;
    let log2_err = log2_out.try_clone()?;
    let child2 = tokio::process::Command::new(&worker_bin)
        .arg("-c")
        .arg(&cfg2_path)
        .arg("serve")
        .env(
            "MONARR_TEST_WORKER_BIN",
            "/nonexistent/must-be-ignored-by-daemon",
        )
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(log2_out))
        .stderr(std::process::Stdio::from(log2_err))
        .spawn()?;
    let mut daemon2 = DaemonChildGuard(child2);

    let base2 = format!("http://127.0.0.1:{web_port2}");
    wait_for_daemon_ready(&http, &base2, &mut daemon2, &log2_path).await?;

    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let nodes: Value = http
                .get(format!("{base2}/api/v1/library/{item_id}/nodes"))
                .header("X-Api-Key", "test-web-admin")
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            let available = nodes.as_array().is_some_and(|arr| {
                arr.len() == 1 && arr[0]["status"].as_str() == Some("available")
            });
            if available && alt_fetches.load(Ordering::SeqCst) == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("daemon2 did not grab alternative and import to library");

    let transfers2: Value = http
        .get(format!("{base2}/api/v1/transfers"))
        .header("X-Api-Key", "test-web-admin")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let t_list = transfers2["transfers"].as_array().expect("transfers array");
    let t_alt = t_list
        .iter()
        .find(|t| t["info_hash"].as_str() == Some(hash2.as_str()))
        .expect("missing alternative transfer");
    assert_eq!(t_alt["state"].as_str(), Some("completed"));

    stop_daemon(daemon2).await?;
    indexer_stop.cancel();
    let _ = indexer_task.await;
    nntp2_stop.cancel();
    let _ = nntp2_task.await;

    assert_eq!(bad_fetches.load(Ordering::SeqCst), 0);
    assert_eq!(alt_fetches.load(Ordering::SeqCst), 1);

    let db = Database::open(&data_dir.join("monarr.db"))?;
    let media_files = db.list_media_files(Some(item_id.clone())).await?;
    assert_eq!(media_files.len(), 1);
    assert!(media_files[0].path.starts_with(&tv_root));
    assert_eq!(fs::read(&media_files[0].path)?, alt_payload);
    assert!(db.list_exhausted_video_repairs().await?.is_empty());

    Ok(())
}

#[cfg(unix)]
enum NntpFaultMode {
    Normal,
    RejectAuth481,
    RejectAuth502,
}

#[cfg(unix)]
async fn serve_nntp_with_fault(
    listener: TcpListener,
    articles: BTreeMap<String, Vec<u8>>,
    mode: NntpFaultMode,
    stop: CancellationToken,
) {
    loop {
        let (socket, _) = tokio::select! {
            res = listener.accept() => match res {
                Ok(pair) => pair,
                Err(_) => break,
            },
            _ = stop.cancelled() => break,
        };
        let (reader, mut writer) = socket.into_split();
        let mut lines = BufReader::new(reader).lines();
        if writer.write_all(b"200 ready\r\n").await.is_err() {
            continue;
        }
        loop {
            let line = tokio::select! {
                res = lines.next_line() => match res {
                    Ok(Some(l)) => l,
                    _ => break,
                },
                _ = stop.cancelled() => break,
            };
            if line.eq_ignore_ascii_case("QUIT") {
                let _ = writer.write_all(b"205 bye\r\n").await;
                break;
            }
            if line.starts_with("AUTHINFO USER ") {
                match mode {
                    NntpFaultMode::RejectAuth502 => {
                        let _ = writer.write_all(b"502 authentication rejected\r\n").await;
                    }
                    NntpFaultMode::RejectAuth481 | NntpFaultMode::Normal => {
                        let _ = writer.write_all(b"381 password required\r\n").await;
                    }
                }
            } else if line.starts_with("AUTHINFO PASS ") {
                match mode {
                    NntpFaultMode::RejectAuth481 => {
                        let _ = writer.write_all(b"481 authentication rejected\r\n").await;
                    }
                    NntpFaultMode::RejectAuth502 => {
                        let _ = writer.write_all(b"502 authentication rejected\r\n").await;
                    }
                    NntpFaultMode::Normal => {
                        let _ = writer.write_all(b"281 ok\r\n").await;
                    }
                }
            } else if let Some(msg_id) = line
                .strip_prefix("BODY <")
                .and_then(|s| s.strip_suffix('>'))
            {
                if let Some(payload) = articles.get(msg_id) {
                    if writer.write_all(payload).await.is_err() {
                        break;
                    }
                } else {
                    let _ = writer.write_all(b"430 no such article\r\n").await;
                }
            } else {
                let _ = writer.write_all(b"500 unknown command\r\n").await;
            }
        }
    }
}

#[cfg(unix)]
enum MockWorkerBehavior {
    HangForTimeout,
    ExitCode(u8),
    RealNative(PathBuf),
}

#[cfg(unix)]
async fn spawn_mock_worker_socket(
    worker_dir: &Path,
    behavior: MockWorkerBehavior,
    stop: CancellationToken,
) -> Result<tokio::task::JoinHandle<()>> {
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::AsyncReadExt;

    fs::create_dir_all(worker_dir)?;
    fs::set_permissions(worker_dir, fs::Permissions::from_mode(0o700))?;
    let listener = tokio::net::UnixListener::bind(worker_dir.join("worker.sock"))?;
    let root = worker_dir.to_path_buf();
    Ok(tokio::spawn(async move {
        loop {
            let (mut stream, _) = tokio::select! {
                res = listener.accept() => match res {
                    Ok(pair) => pair,
                    Err(_) => break,
                },
                _ = stop.cancelled() => break,
            };
            let mut reader = BufReader::new(&mut stream);
            let mut line = String::new();
            let _ = reader.read_line(&mut line).await;
            match &behavior {
                MockWorkerBehavior::HangForTimeout => {
                    tokio::select! {
                        _ = stop.cancelled() => {}
                        _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                    }
                }
                MockWorkerBehavior::ExitCode(code) => {
                    let _ = stream.write_all(&[0, 0, 0, 0, *code]).await;
                    let _ = stream.flush().await;
                }
                MockWorkerBehavior::RealNative(worker_bin) => {
                    let req: Value =
                        serde_json::from_str(line.trim()).expect("worker request JSON");
                    let dir = req["dir"].as_str().expect("worker request dir");
                    assert!(
                        dir.starts_with(".processing-") && !dir.contains(['/', '\\']),
                        "unexpected worker dir {dir}"
                    );
                    let tool = req["tool"].as_str().expect("worker request tool");
                    let args: Vec<String> = req["args"]
                        .as_array()
                        .expect("worker request args")
                        .iter()
                        .map(|v| v.as_str().expect("worker arg str").to_owned())
                        .collect();
                    let sub = match tool {
                        "monarr-par2" => Some("usenet-par2"),
                        "monarr-archive" => Some("usenet-archive"),
                        _ => None,
                    };
                    let mut cmd = if let Some(sub) = sub {
                        let mut c = tokio::process::Command::new(worker_bin);
                        c.arg(sub);
                        c
                    } else {
                        tokio::process::Command::new(tool)
                    };
                    let mut child = cmd
                        .env_clear()
                        .env("LC_ALL", "C")
                        .env("OMP_NUM_THREADS", "1")
                        .env("TOKIO_WORKER_THREADS", "1")
                        .env("MIMALLOC_DISALLOW_ARENA_ALLOC", "1")
                        .args(&args)
                        .current_dir(root.join(dir))
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::piped())
                        .stderr(std::process::Stdio::null())
                        .kill_on_drop(true)
                        .spawn()
                        .expect("spawn native worker helper");
                    let mut stdout = child.stdout.take().expect("helper stdout");
                    let mut frame = vec![0u8; 4 + 16 * 1024];
                    loop {
                        let n = stdout.read(&mut frame[4..]).await.unwrap_or(0);
                        if n == 0 {
                            let status = child.wait().await.expect("wait native worker helper");
                            let code = status.code().unwrap_or(255) as u8;
                            let _ = stream.write_all(&[0, 0, 0, 0, code]).await;
                            let _ = stream.flush().await;
                            break;
                        }
                        frame[..4].copy_from_slice(&(n as u32).to_be_bytes());
                        if stream.write_all(&frame[..4 + n]).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    }))
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires local par2, MONARR_TEST_WORKER_BIN, and platform process isolation"]
async fn par2_operational_faults_hold_without_exhaustion_or_replacement() -> Result<()> {
    let worker_bin = require_native_par2_tools();
    assert!(
        cfg!(unix),
        "worker_dir operational fault harness requires Unix"
    );

    enum FaultCase {
        NntpAuth481,
        NntpAuth502,
        ProcessingTimeout,
        MissingDownloadRoot,
        DisabledRepair,
        HelperExit3,
    }

    let fixture_tmp = TempDirGuard::new("monarr-par2-op-faults-fixture");
    let fixture_dir = fixture_tmp.0.canonicalize()?;
    // 1 damaged slice with -c1 so DisabledRepair exercises the repairable-but-disabled hold too.
    let (repairable_doc, repairable_articles) =
        build_par2_nzb_for_media(&fixture_dir, BAD_MEDIA_NAME, 1)?;

    let alt_payload = b"alternative payload that must never be grabbed".to_vec();
    let alt_doc = format!(
        "<nzb>{}</nzb>",
        nzb_file_xml(
            ALT_MEDIA_NAME,
            &[(1, alt_payload.len(), "alt-unused@fixture")]
        )
    );

    for case in [
        FaultCase::NntpAuth481,
        FaultCase::NntpAuth502,
        FaultCase::ProcessingTimeout,
        FaultCase::MissingDownloadRoot,
        FaultCase::DisabledRepair,
        FaultCase::HelperExit3,
    ] {
        let tmp = TempDirGuard::new("monarr-par2-op-fault");
        let root = tmp.0.canonicalize()?;
        let mut cfg = native_queue_config_at(&root);
        cfg.usenet.processing.enabled = true;
        cfg.usenet.processing.repair = !matches!(case, FaultCase::DisabledRepair);
        cfg.usenet.verify_par2 = true;
        cfg.usenet.processing.par2_bin = "monarr-par2".into();
        cfg.usenet.processing.archive_bin = "monarr-archive".into();
        if matches!(case, FaultCase::ProcessingTimeout) {
            cfg.usenet.processing.timeout_secs = 1;
        }

        let nntp_listener = queue_test_provider(&mut cfg).await;
        if matches!(case, FaultCase::NntpAuth481 | FaultCase::NntpAuth502) {
            cfg.usenet.servers[0].username = Some("baduser".into());
            cfg.usenet.servers[0].password = Some(SecretString::new("badpass"));
        }
        let nntp_mode = match case {
            FaultCase::NntpAuth481 => NntpFaultMode::RejectAuth481,
            FaultCase::NntpAuth502 => NntpFaultMode::RejectAuth502,
            _ => NntpFaultMode::Normal,
        };
        let nntp_stop = CancellationToken::new();
        let nntp_task = tokio::spawn(serve_nntp_with_fault(
            nntp_listener,
            repairable_articles.clone(),
            nntp_mode,
            nntp_stop.clone(),
        ));

        let worker_stop = CancellationToken::new();
        let mut worker_dir_guard = None;
        let worker_task = match case {
            FaultCase::ProcessingTimeout => {
                let g = tempfile::Builder::new().prefix("mw-").tempdir_in("/tmp")?;
                let wdir = g.path().canonicalize()?;
                cfg.usenet.processing.worker_dir = Some(wdir.clone());
                worker_dir_guard = Some(g);
                Some(
                    spawn_mock_worker_socket(
                        &wdir,
                        MockWorkerBehavior::HangForTimeout,
                        worker_stop.clone(),
                    )
                    .await?,
                )
            }
            FaultCase::HelperExit3 => {
                let g = tempfile::Builder::new().prefix("mw-").tempdir_in("/tmp")?;
                let wdir = g.path().canonicalize()?;
                cfg.usenet.processing.worker_dir = Some(wdir.clone());
                worker_dir_guard = Some(g);
                Some(
                    spawn_mock_worker_socket(
                        &wdir,
                        MockWorkerBehavior::ExitCode(3),
                        worker_stop.clone(),
                    )
                    .await?,
                )
            }
            FaultCase::DisabledRepair => {
                let g = tempfile::Builder::new().prefix("mw-").tempdir_in("/tmp")?;
                let wdir = g.path().canonicalize()?;
                cfg.usenet.processing.worker_dir = Some(wdir.clone());
                worker_dir_guard = Some(g);
                Some(
                    spawn_mock_worker_socket(
                        &wdir,
                        MockWorkerBehavior::RealNative(worker_bin.clone()),
                        worker_stop.clone(),
                    )
                    .await?,
                )
            }
            _ => None,
        };

        let indexer_listener = TcpListener::bind("127.0.0.1:0").await?;
        let indexer_addr = indexer_listener.local_addr()?;
        let alt_fetches = Arc::new(AtomicUsize::new(0));
        let bad_fetches = Arc::new(AtomicUsize::new(0));
        let indexer_stop = CancellationToken::new();
        let indexer_task = tokio::spawn(serve_newznab_loopback(
            indexer_listener,
            alt_doc.clone(),
            Arc::clone(&alt_fetches),
            Arc::clone(&bad_fetches),
            indexer_stop.clone(),
        ));
        let indexer_cfg = IndexerConfig {
            id: "loopback".into(),
            name: "Loopback Newznab".into(),
            url: format!("http://{indexer_addr}/api"),
            kind: IndexerKind::Newznab,
            categories: vec![5000],
            burst: 30,
            requests_per_minute: 120,
            ..Default::default()
        };

        let (db, manager, engine, _) =
            native_importer_with_indexers(&root, &cfg.usenet, &[indexer_cfg]).await?;
        configure_tv_automation(&manager, &root, &cfg.usenet.download_dir);

        let item = manager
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
        fs::create_dir_all(&item.root_path)?;

        let now = chrono::Utc::now();
        let episode = CatalogNode {
            id: "episode-1".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Episode 1".into(),
            monitored: true,
            air_or_release_at: Some(now - chrono::Duration::days(1)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_node(&episode).await?;

        let hash = monarr_core::usenet_job_id("usenet", repairable_doc.as_bytes());
        let mut binding = snatched_binding(&item, std::slice::from_ref(&episode), &hash);
        binding.indexer_id = Some("loopback".into());
        binding.release_title = BAD_RELEASE_TITLE.into();
        db.bind_usenet_intent("usenet", &binding).await?;

        let mut req = AddTransferRequest::from_source(TransferSource::NzbBytes(
            repairable_doc.as_bytes().to_vec(),
        ));
        req.category = Some("tv".into());
        req.usenet_binding_id = Some(binding.id.clone());
        let added = engine.add_transfer(req).await?;
        assert_eq!(added.info_hash, hash);

        if matches!(case, FaultCase::MissingDownloadRoot) {
            fs::remove_dir_all(&added.save_path)?;
        }

        let usenet_stop = CancellationToken::new();
        let usenet_task = tokio::spawn({
            let run_engine = engine.clone();
            let run_stop = usenet_stop.clone();
            async move { run_engine.run(run_stop).await }
        });

        let err_info = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Some(info) = engine.get_transfer(&hash).await.unwrap() {
                    if info.state == TransferState::Error {
                        break info;
                    }
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("operational fault did not settle into TransferState::Error");
        assert_eq!(
            err_info.client_state.as_deref(),
            Some("needs_attention"),
            "expected needs_attention, got {:?} ({:?})",
            err_info.client_state,
            err_info.tracker_status
        );

        assert!(db.list_exhausted_video_repairs().await?.is_empty());

        let tv_module = TvMediaModule::new(Arc::new(manager.clone()));
        let tv_stop = CancellationToken::new();
        let tv_task = tokio::spawn({
            let run_stop = tv_stop.clone();
            async move { tv_module.run(run_stop).await }
        });
        tokio::time::sleep(Duration::from_millis(2600)).await;
        tv_stop.cancel();
        tv_task.await.unwrap()?;

        assert_eq!(alt_fetches.load(Ordering::SeqCst), 0);
        assert_eq!(bad_fetches.load(Ordering::SeqCst), 0);
        assert!(db.list_exhausted_video_repairs().await?.is_empty());
        assert!(
            !db.is_release_blocklisted(Some(&hash), BAD_RELEASE_TITLE)
                .await?
        );
        assert!(db.list_media_files(Some(item.id.clone())).await?.is_empty());

        usenet_stop.cancel();
        usenet_task.await.unwrap()?;
        indexer_stop.cancel();
        let _ = indexer_task.await;
        nntp_stop.cancel();
        let _ = nntp_task.await;
        worker_stop.cancel();
        if let Some(t) = worker_task {
            let _ = t.await;
        }
        drop(worker_dir_guard);
    }

    // Missing library root: even if a PAR2 job exhausts repair, unavailable library root yields 0 claims.
    {
        let root_tmp = TempDirGuard::new("monarr-par2-missing-lib-root");
        let root = root_tmp.0.canonicalize()?;
        let irrep_tmp = TempDirGuard::new("monarr-par2-missing-lib-fixture");
        let irrep_dir = irrep_tmp.0.canonicalize()?;
        let (irrep_doc, irrep_articles) = build_irreparable_par2_nzb(&irrep_dir)?;

        let worker_dir_guard = tempfile::Builder::new().prefix("mw-").tempdir_in("/tmp")?;
        let worker_dir = worker_dir_guard.path().canonicalize()?;
        let worker_stop = CancellationToken::new();
        let worker_task = spawn_mock_worker_socket(
            &worker_dir,
            MockWorkerBehavior::RealNative(worker_bin),
            worker_stop.clone(),
        )
        .await?;

        let mut cfg = native_queue_config_at(&root);
        cfg.usenet.processing.enabled = true;
        cfg.usenet.processing.repair = true;
        cfg.usenet.verify_par2 = true;
        cfg.usenet.processing.par2_bin = "monarr-par2".into();
        cfg.usenet.processing.archive_bin = "monarr-archive".into();
        cfg.usenet.processing.worker_dir = Some(worker_dir);
        let nntp_listener = queue_test_provider(&mut cfg).await;
        let nntp_stop = CancellationToken::new();
        let nntp_task = tokio::spawn(serve_nntp_articles(
            nntp_listener,
            irrep_articles,
            nntp_stop.clone(),
        ));

        let indexer_listener = TcpListener::bind("127.0.0.1:0").await?;
        let indexer_addr = indexer_listener.local_addr()?;
        let alt_fetches = Arc::new(AtomicUsize::new(0));
        let bad_fetches = Arc::new(AtomicUsize::new(0));
        let indexer_stop = CancellationToken::new();
        let indexer_task = tokio::spawn(serve_newznab_loopback(
            indexer_listener,
            alt_doc,
            Arc::clone(&alt_fetches),
            Arc::clone(&bad_fetches),
            indexer_stop.clone(),
        ));
        let indexer_cfg = IndexerConfig {
            id: "loopback".into(),
            name: "Loopback Newznab".into(),
            url: format!("http://{indexer_addr}/api"),
            kind: IndexerKind::Newznab,
            categories: vec![5000],
            burst: 30,
            requests_per_minute: 120,
            ..Default::default()
        };

        let (db, manager, engine, _) =
            native_importer_with_indexers(&root, &cfg.usenet, &[indexer_cfg]).await?;
        configure_tv_automation(&manager, &root, &cfg.usenet.download_dir);

        let item = manager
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
        fs::create_dir_all(&item.root_path)?;
        let now = chrono::Utc::now();
        let episode = CatalogNode {
            id: "episode-1".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Episode 1".into(),
            monitored: true,
            air_or_release_at: Some(now - chrono::Duration::days(1)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_node(&episode).await?;

        let hash = monarr_core::usenet_job_id("usenet", irrep_doc.as_bytes());
        let mut binding = snatched_binding(&item, std::slice::from_ref(&episode), &hash);
        binding.indexer_id = Some("loopback".into());
        binding.release_title = BAD_RELEASE_TITLE.into();
        db.bind_usenet_intent("usenet", &binding).await?;

        let mut req =
            AddTransferRequest::from_source(TransferSource::NzbBytes(irrep_doc.into_bytes()));
        req.category = Some("tv".into());
        req.usenet_binding_id = Some(binding.id.clone());
        assert_eq!(engine.add_transfer(req).await?.info_hash, hash);

        let usenet_stop = CancellationToken::new();
        let usenet_task = tokio::spawn({
            let run_engine = engine.clone();
            let run_stop = usenet_stop.clone();
            async move { run_engine.run(run_stop).await }
        });
        let err_info = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Some(info) = engine.get_transfer(&hash).await.unwrap() {
                    if info.state == TransferState::Error {
                        break info;
                    }
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("missing library root job did not settle");
        assert_eq!(err_info.client_state.as_deref(), Some("repair_exhausted"));

        // Remove the library root before TvMediaModule runs reconcile -> 0 claims.
        fs::remove_dir_all(root.join("tv"))?;
        let tv_module = TvMediaModule::new(Arc::new(manager.clone()));
        let tv_stop = CancellationToken::new();
        let tv_task = tokio::spawn({
            let run_stop = tv_stop.clone();
            async move { tv_module.run(run_stop).await }
        });
        tokio::time::sleep(Duration::from_millis(2600)).await;
        tv_stop.cancel();
        tv_task.await.unwrap()?;

        assert_eq!(alt_fetches.load(Ordering::SeqCst), 0);
        assert_eq!(bad_fetches.load(Ordering::SeqCst), 0);
        assert!(
            !db.is_release_blocklisted(Some(&hash), BAD_RELEASE_TITLE)
                .await?
        );
        let grabs = db.list_grab_history_for_item(&item.id).await?;
        assert_eq!(grabs.len(), 1);
        assert_eq!(grabs[0].outcome, "snatched");
        assert_eq!(grabs[0].info_hash.as_deref(), Some(hash.as_str()));
        assert!(db.due_video_repair_intents(true).await?.is_empty());
        assert!(db.list_media_files(Some(item.id.clone())).await?.is_empty());

        usenet_stop.cancel();
        usenet_task.await.unwrap()?;
        worker_stop.cancel();
        let _ = worker_task.await;
        drop(worker_dir_guard);
        indexer_stop.cancel();
        let _ = indexer_task.await;
        nntp_stop.cancel();
        let _ = nntp_task.await;
    }

    Ok(())
}
