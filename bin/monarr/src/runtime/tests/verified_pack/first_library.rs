//! Disposable P07-C trial. The indexer advertises release-size metadata
//! independently of the short generated video samples carried by NNTP.
use super::*;
use monarr_core::config::{IndexerConfig, IndexerKind};
use monarr_media::sonarr_radarr::InteractiveSearchRequest;
use std::{collections::BTreeMap, process::Command};
use tokio::net::TcpListener;

type Trial<T = ()> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

const SERIES: &str = "Night.Ferry.S01.1080p.WEB-DL-GRP";
const HD: &str = "Glass.Harbor.2023.1080p.WEB-DL-GRP";
const UHD: &str = "Glass.Harbor.2023.2160p.UHD.BluRay.REMUX-GRP";

struct Sample {
    name: &'static str,
    bytes: Vec<u8>,
    height: u32,
}

fn sample(
    root: &Path,
    name: &'static str,
    height: u32,
    color: &str,
    frequency: u32,
) -> Trial<Sample> {
    let dest = root.join(name);
    let size = match height {
        2160 => "3840x2160",
        1080 => "1920x1080",
        720 => "1280x720",
        _ => unreachable!(),
    };
    let status = Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("color=c={color}:s={size}:r=4:d=1"),
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency={frequency}:sample_rate=48000:duration=1"),
            "-c:v",
            "libx264",
            "-threads",
            "2",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-f",
            "matroska",
        ])
        .arg(&dest)
        .status()?;
    assert!(status.success(), "generating {name}");
    let bytes = fs::read(&dest)?;
    assert!((1024..1024 * 1024).contains(&bytes.len()));
    fs::remove_file(dest)?;
    Ok(Sample {
        name,
        bytes,
        height,
    })
}

fn nzb(parts: &[(&str, &Sample)]) -> String {
    let mut xml = String::from("<nzb>");
    for (id, sample) in parts {
        xml.push_str(&format!(r#"<file subject="{}" poster="fixture"><groups><group>alt.test</group></groups><segments><segment bytes="{}" number="1">{id}@fixture</segment></segments></file>"#, sample.name, sample.bytes.len()));
    }
    xml.push_str("</nzb>");
    xml
}

fn article(id: &str, sample: &Sample) -> Vec<u8> {
    let length = sample.bytes.len();
    let crc = monarr_usenet::yenc::crc32(&sample.bytes);
    let mut reply = format!(
        "222 0 <{id}@fixture> body\r\n=ybegin line=128 size={length} name={}\r\n",
        sample.name
    )
    .into_bytes();
    // Escape NNTP dot prefixes too. Stay within the line bound after escaping.
    for line in sample.bytes.chunks(64) {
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

async fn provider(
    listener: TcpListener,
    mut articles: BTreeMap<&str, Vec<u8>>,
    stop: CancellationToken,
) -> Trial<u64> {
    let expected = articles.len();
    let mut wire = 0u64;
    loop {
        let (socket, _) = tokio::select! {
            result=listener.accept()=>result?,
            _=stop.cancelled()=>break,
        };
        let (input, mut output) = socket.into_split();
        let mut lines = BufReader::new(input).lines();
        output.write_all(b"200 ready\r\n").await?;
        loop {
            let line = tokio::select! {
                result=lines.next_line()=>result?,
                _=stop.cancelled()=>None,
            };
            let Some(line) = line else { break };
            if line == "QUIT" {
                break;
            }
            let id = line
                .strip_prefix("BODY <")
                .and_then(|s| s.strip_suffix("@fixture>"))
                .expect("unexpected NNTP command");
            let bytes = articles
                .remove(id)
                .unwrap_or_else(|| panic!("repeated or unexpected article {id}"));
            if bytes.starts_with(b"222 ") {
                // Count the entire body including the dot terminator, excluding the reply line.
                let start = bytes.iter().position(|&b| b == b'\n').unwrap() + 1;
                wire += (bytes.len() - start) as u64;
            }
            output.write_all(&bytes).await?;
        }
    }
    assert!(
        articles.is_empty(),
        "unrequested articles of {expected}: {:?}",
        articles.keys()
    );
    Ok(wire)
}

async fn indexer(
    listener: TcpListener,
    docs: BTreeMap<&str, String>,
    stop: CancellationToken,
) -> Trial {
    let addr = listener.local_addr()?;
    let mut downloaded = BTreeMap::new();
    let mut feed = String::from(
        r#"<rss version="2.0" xmlns:newznab="http://www.newznab.com/DTD/2010/feeds/attributes/"><channel>"#,
    );
    for (id, title, size) in [
        ("pack", SERIES, 8u64),
        ("hd", HD, 4),
        ("uhd", UHD, 32),
        ("other", "Wrong.Show.S01.2160p.WEB-DL-GRP", 12),
    ] {
        let url = format!("http://{addr}/get/{id}");
        feed.push_str(&format!(r#"<item><title>{title}</title><guid>{id}</guid><link>{url}</link><enclosure url="{url}" length="{}" type="application/x-nzb"/></item>"#,size<<30));
    }
    feed.push_str("</channel></rss>");
    let mut searches = 0;
    loop {
        let (socket, _) = tokio::select! {
            result=listener.accept()=>result?,
            _=stop.cancelled()=>break,
        };
        let mut input = BufReader::new(socket);
        let mut request = String::new();
        input.read_line(&mut request).await?;
        let path = request
            .split_whitespace()
            .nth(1)
            .unwrap()
            .split('?')
            .next()
            .unwrap();
        loop {
            let mut line = String::new();
            assert_ne!(input.read_line(&mut line).await?, 0);
            if line == "\r\n" {
                break;
            }
        }
        let (content_type, body) = if path == "/api" {
            searches += 1;
            ("application/xml", &feed)
        } else {
            let key = path.strip_prefix("/get/").expect("unknown indexer path");
            assert!(
                downloaded.insert(key.to_owned(), 1).is_none(),
                "duplicate NZB fetch"
            );
            (
                "application/x-nzb",
                docs.get(key).expect("unselected release was fetched"),
            )
        };
        let response=format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n{body}",body.len());
        input.get_mut().write_all(response.as_bytes()).await?;
    }
    assert!(searches >= 2);
    assert_eq!(downloaded.len(), docs.len());
    Ok(())
}

async fn select_release(
    manager: &MediaManager,
    item: &CatalogItem,
    title: &str,
    nodes: Vec<String>,
    doc: &str,
) -> Trial<TransferBinding> {
    let tv = item.kind == MediaKind::Tv;
    let report = manager
        .interactive_search(
            &item.id,
            InteractiveSearchRequest {
                season: tv.then_some(1),
                user_invoked: Some(true),
                include_youtube: Some(false),
                ..Default::default()
            },
        )
        .await?;
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(report
        .results
        .iter()
        .any(|r| r.candidate.title.starts_with("Wrong.") && !r.approved));
    let row = report
        .results
        .iter()
        .find(|r| r.candidate.title == title)
        .unwrap_or_else(|| panic!("no result for {title}: {:?}", report.results));
    assert!(
        row.approved && row.title_matched,
        "{title}: {:?}",
        row.rejections
    );
    assert_eq!(row.candidate.protocol, "usenet");
    let (targets, score) = manager
        .review_manual_grab(&item.id, &row.candidate, None, nodes, false)
        .await?;
    let binding = manager
        .grab_candidate_for_item(
            &item.id,
            targets,
            &row.candidate,
            &score,
            Some(if tv { "tv" } else { "movies" }.into()),
        )
        .await?;
    assert_eq!(binding.grab_score, Some(score.total_score));
    assert_eq!(binding.grab_cf_score, row.custom_format_score);
    let profile = manager
        .resolve_arr_quality_profile(item.kind, &item.quality_profile)
        .await;
    let base_score = profile
        .get_index(row.quality.quality, true)
        .index
        .saturating_mul(100);
    let persisted: monarr_scoring::ScoreExplanation =
        serde_json::from_value(binding.grab_explanation.clone())?;
    let revision = assert_policy_revision(row.policy_revision.as_deref());
    for explanation in [&score, &persisted] {
        assert_eq!(explanation.policy_revision.as_deref(), Some(revision));
        assert_eq!(explanation.profile, profile.name);
        assert_eq!(explanation.base_quality_score, base_score);
        assert_eq!(explanation.custom_format_score, row.custom_format_score);
        assert_eq!(
            explanation.total_score,
            base_score.saturating_add(row.custom_format_score)
        );
        assert_eq!(
            explanation
                .parsed
                .quality
                .as_ref()
                .map(|q| (q.quality, q.revision)),
            Some((row.quality.quality, row.quality.revision))
        );
        assert_eq!(explanation.parsed.quality_label, row.quality_label);
    }
    assert_eq!(
        binding.info_hash,
        monarr_core::usenet_job_id("usenet", doc.as_bytes())
    );
    assert_eq!(binding.indexer_id.as_deref(), Some("fixture"));
    Ok(binding)
}

use monarr_arr::ops::seerr::RequestsEngine;

async fn movie_requests(db: &Database, item: &CatalogItem) -> Trial<Vec<String>> {
    let requests = RequestsEngine::new(Default::default(), db.clone(), EventBus::default());
    let mut ids = Vec::new();
    for (name, uhd) in [("standard", false), ("cinema", true)] {
        let req = requests
            .submit_labeled_request(
                name,
                serde_json::from_value(json!({
                    "kind":"movie","title":item.title,"year":item.year,"is_4k":uhd,
                }))?,
            )
            .await?;
        assert_eq!(req.status, "pending");
        assert_eq!(req.catalog_item_id.as_ref(), Some(&item.id));
        assert_eq!(requests.approve_request(&req.id).await?.status, "approved");
        ids.push(req.id);
    }
    assert_ne!(ids[0], ids[1]);
    Ok(ids)
}

async fn play(root: &Path, outputs: &[(String, &Sample)], retired: Option<&str>) -> Trial {
    let mut cfg = test_monarr_config(root);
    cfg.general.db_path = Some(root.join("native.db"));
    cfg.media.tv_root = root.join("tv");
    cfg.media.movie_root = root.join("movies");
    cfg.storage.media_roots = vec![cfg.media.tv_root.clone(), cfg.media.movie_root.clone()];
    cfg.modules.mediaserver = true;
    cfg.globe.auto_detect_wan_home = false;
    cfg.web.auth_bypass_local_lan = false;
    let key = "first-library-local-test";
    cfg.web.auth_token = Some(key.into());
    cfg.web.assistant_url = Some("http://127.0.0.1:9".into());
    let rt = MonarrRuntime::build(cfg).await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let web = WebServerModule::with_live_config(
        WebAppState {
            cfg: rt.base_config.web.clone(),
            control: rt.clone(),
            mcp: None,
            events: rt.events.clone(),
        },
        Some(rt.mediaserver.clone().router()),
        rt.live_web_cfg.clone(),
    )
    .with_listener(Some(listener));
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let server = tokio::spawn(async move { monarr_core::Module::run(&web, token).await });
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()?;
    let base = format!("http://{addr}/media/Videos");
    if let Some(old) = retired {
        for resource in ["stream", "media-info"] {
            let response = http
                .get(format!("{base}/{old}/{resource}"))
                .bearer_auth(key)
                .send()
                .await?;
            assert_eq!(response.status(), 404, "superseded E01 {resource}");
        }
    }
    for (i, (id, sample)) in outputs.iter().enumerate() {
        let url = format!("{base}/{id}/stream");
        let denied = http.get(&url).send().await?;
        assert!(
            matches!(denied.status().as_u16(), 401 | 403),
            "anonymous playback {}",
            denied.status()
        );
        // The web player asks for metadata with its bearer credential. Its
        // media element sends only the returned cookie on subsequent reads.
        let info = http
            .get(format!("{base}/{id}/media-info"))
            .bearer_auth(key)
            .header("x-monarr-playback", "1")
            .send()
            .await?;
        assert_eq!(info.status(), 200);
        let cookie = info.headers()["set-cookie"]
            .to_str()?
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        assert!(cookie.starts_with("monarr_play="));
        let meta: Value = info.json().await?;
        assert_eq!(meta["id"], id.as_str());
        assert_eq!(meta["size_bytes"], sample.bytes.len() as u64);
        assert_eq!(
            meta["direct_play_url"],
            format!("/media/Videos/{id}/stream")
        );
        let other = &outputs[(i + 1) % outputs.len()].0;
        let wrong = http
            .get(format!("{base}/{other}/stream"))
            .header("Cookie", &cookie)
            .send()
            .await?;
        assert_eq!(wrong.status(), 401);
        let body = http.get(&url).header("Cookie", &cookie).send().await?;
        assert_eq!(body.status(), 200, "{}", sample.name);
        let bytes = body.bytes().await?;
        assert!(
            bytes.as_ref() == sample.bytes.as_slice(),
            "full playback {}",
            sample.name
        );
        let part = http
            .get(&url)
            .header("Cookie", &cookie)
            .header("Range", "bytes=123-778")
            .send()
            .await?;
        assert_eq!(part.status(), 206);
        assert_eq!(
            part.headers()["content-range"],
            format!("bytes 123-778/{}", sample.bytes.len())
        );
        assert!(part.bytes().await?.as_ref() == &sample.bytes[123..=778]);
        let invalid = http
            .get(&url)
            .bearer_auth(key)
            .header("Range", format!("bytes={}-", sample.bytes.len()))
            .send()
            .await?;
        assert_eq!(invalid.status(), 416);
        assert_eq!(
            invalid.headers()["content-range"],
            format!("bytes */{}", sample.bytes.len())
        );
        let path = root.join("response.mkv");
        fs::write(&path, bytes)?;
        let probe = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=height",
                "-of",
                "csv=p=0",
            ])
            .arg(&path)
            .output()?;
        assert!(probe.status.success());
        assert_eq!(
            std::str::from_utf8(&probe.stdout)?.trim().parse::<u32>()?,
            sample.height
        );
        let status = Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-xerror", "-threads", "2", "-i"])
            .arg(&path)
            .args(["-map", "0:v:0", "-map", "0:a:0", "-f", "null", "-"])
            .status()?;
        assert!(status.success(), "decoding {}", sample.name);
        fs::remove_file(path)?;
    }
    drop(http);
    cancel.cancel();
    server.await??;
    rt.shutdown(Duration::from_secs(5)).await;
    drop(rt);
    Ok(())
}

// Drop the first import reply after reading its complete body. Verify receiver
// observations against persisted delivery IDs, including after replay.
async fn deliver(
    db: &Database,
    files: &[&str],
    expected_requests: usize,
    previous: usize,
) -> Trial {
    use monarr_core::config::{NotificationChannelConfig, NotificationsModuleConfig};
    use std::collections::BTreeSet;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let cfg = NotificationsModuleConfig {
        dry_run: false,
        max_retries: 3,
        request_timeout_secs: 2,
        channels: vec![NotificationChannelConfig {
            name: "library".into(),
            kind: "webhook".into(),
            enabled: true,
            allow_local: true,
            target: format!("http://{}/library", listener.local_addr()?),
            webhook_secret: None,
        }],
        ..Default::default()
    };
    let mut events = Vec::new();
    for id in files {
        events.push(
            db.load_import_event(id)
                .await?
                .expect("missing committed effect"),
        );
    }
    let expected_total = files.len() + expected_requests;
    let engine = NotificationsEngine::new(cfg.clone(), db.clone(), EventBus::default());
    let stop = CancellationToken::new();
    let receive = async {
        let mut expected = BTreeMap::new();
        let mut import_count = 0usize;
        let mut request_messages = BTreeSet::new();
        let mut dropped = false;
        for _ in 0..expected_total {
            let (socket, _) = listener.accept().await.unwrap();
            let mut input = BufReader::new(socket);
            let body = if expected_requests == 0 {
                read_webhook(&mut input).await
            } else {
                read_webhook_payload(&mut input).await
            };
            let id = body["delivery_id"].as_str().unwrap().to_string();
            let event_kind = body["event_kind"].as_str().unwrap();
            let is_import = match event_kind {
                "file_imported" | "media_upgraded" => {
                    assert_eq!(body["message"], "Media file available");
                    import_count += 1;
                    true
                }
                "request_available" if expected_requests > 0 => {
                    let title = body["title"].as_str().unwrap();
                    let message = body["message"].as_str().unwrap();
                    assert!(title.starts_with("Request available: "), "{body}");
                    assert!(
                        message.starts_with("Request for ")
                            && message.ends_with(" is now available"),
                        "{body}"
                    );
                    let fields = body["fields"].as_array().unwrap();
                    assert_eq!(
                        fields
                            .iter()
                            .find(|f| f["name"] == "Status")
                            .map(|f| f["value"].as_str()),
                        Some(Some("available"))
                    );
                    assert_eq!(
                        fields
                            .iter()
                            .find(|f| f["name"] == "Actor")
                            .map(|f| f["value"].as_str()),
                        Some(Some("availability_sync"))
                    );
                    assert!(
                        request_messages.insert(message.to_owned()),
                        "duplicate request_available notification: {body}"
                    );
                    false
                }
                other => panic!("unexpected webhook event_kind {other}: {body}"),
            };
            let lost = previous == 0 && !dropped && is_import;
            if lost {
                dropped = true;
            }
            assert!(expected
                .insert(id, if lost { "uncertain" } else { "sent" })
                .is_none());
            if !lost {
                input
                    .get_mut()
                    .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                    .await
                    .unwrap();
            }
        }
        assert_eq!(import_count, files.len());
        assert_eq!(request_messages.len(), expected_requests);
        if expected_requests > 0 {
            for expected_msg in [
                "Request for Night Ferry (approved-s1) is now available",
                "Request for Glass Harbor (standard) is now available",
                "Request for Glass Harbor (cinema) is now available",
            ] {
                assert!(
                    request_messages.contains(expected_msg),
                    "missing request_available notification {expected_msg}: {request_messages:?}"
                );
            }
        }
        while !db.due_import_effects().await.unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        loop {
            let pending: i64 = db
                .with_conn(|conn| {
                    conn.query_row(
                        "SELECT count(*) FROM request_availability_effects WHERE state = 'pending'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))
                })
                .await
                .unwrap();
            if pending == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        stop.cancel();
        expected
    };
    let (result, expected) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(monarr_core::Module::run(&engine, stop.clone()), receive)
    })
    .await?;
    result?;
    drop(engine);
    for event in events {
        db.record_import_event(&event).await?;
    }
    assert!(db.due_import_effects().await?.is_empty());
    let restarted = NotificationsEngine::new(cfg, db.clone(), EventBus::default());
    let history = restarted.list_deliveries(None, 16).await?;
    assert_eq!(history.len(), previous + expected_total);
    assert_eq!(
        history.iter().filter(|d| d.status == "uncertain").count(),
        1
    );
    assert!(history.iter().all(|d| d.attempts == 1));
    for (id, status) in expected {
        assert_eq!(history.iter().find(|d| d.id == id).unwrap().status, status);
    }
    Ok(())
}

fn assert_policy_revision(revision: Option<&str>) -> &str {
    let revision = revision.expect("missing policy_revision");
    assert_eq!(revision.len(), 64, "policy_revision: {revision}");
    assert!(
        revision.bytes().all(|b| b.is_ascii_hexdigit()),
        "policy_revision: {revision}"
    );
    revision
}

async fn check_binding(
    db: &Database,
    binding: &TransferBinding,
    outputs: &[(Option<&str>, &Sample)],
) -> Trial<Vec<String>> {
    let rows = db
        .find_transfer_bindings_by_hash(&binding.info_hash)
        .await?;
    assert_eq!(rows.len(), 1);
    let grabs = db
        .list_grab_history_for_item(&binding.catalog_item_id)
        .await?;
    let history = grabs
        .iter()
        .find(|r| r.id == format!("usenet:{}", binding.id))
        .expect("matching history");
    assert_eq!(history.info_hash.as_ref(), Some(&binding.info_hash));
    assert_eq!(history.release_title, binding.release_title);
    assert_eq!(history.outcome, "snatched");
    assert_eq!(rows[0].grab_explanation, binding.grab_explanation);
    let persisted: monarr_scoring::ScoreExplanation =
        serde_json::from_value(rows[0].grab_explanation.clone())?;
    assert_policy_revision(persisted.policy_revision.as_deref());
    assert_eq!(rows[0].id, binding.id);
    assert_eq!(rows[0].state, TransferBindingState::Imported);
    let slots = db
        .list_transfer_file_bindings_by_hash(&binding.info_hash)
        .await?;
    assert_eq!(slots.len(), outputs.len());
    let mut ids = Vec::new();
    for (node, sample) in outputs {
        let slot = slots
            .iter()
            .find(|slot| slot.catalog_node_id.as_deref() == *node)
            .unwrap();
        let file = db
            .verified_media_file(slot.media_file_id.as_ref().unwrap())
            .await?
            .unwrap();
        assert_eq!(file.catalog_item_id, binding.catalog_item_id);
        assert_eq!((slot.dev, slot.ino), (Some(file.dev), Some(file.ino)));
        assert!(
            fs::read(&file.path)? == sample.bytes,
            "mapping {}",
            sample.name
        );
        assert!(file.quality_label.contains(&format!("{}p", sample.height)));
        ids.push(file.id);
    }
    Ok(ids)
}

#[tokio::test]
#[ignore = "requires FFmpeg with libx264 and FFprobe on PATH"]
async fn native_first_library_playback_after_restarts() -> Trial {
    run_library(false).await
}

#[tokio::test]
#[ignore = "requires FFmpeg, FFprobe, Info-ZIP, MONARR_TEST_WORKER_BIN and platform process isolation"]
async fn native_first_library_zip_with_damaged_second_member() -> Trial {
    run_library(true).await
}

fn packed(root: &Path, e1: &Sample, e2: &Sample) -> Trial<(Sample, Sample)> {
    fs::write(root.join(e1.name), &e1.bytes)?;
    fs::write(root.join(e2.name), &e2.bytes)?;
    let name = "season.zip";
    let created = Command::new("zip")
        .current_dir(root)
        .args(["-q", "-0", "-X", name, e1.name, e2.name])
        .status()?;
    assert!(created.success());
    let bytes = fs::read(root.join(name))?;
    for file in [name, e1.name, e2.name] {
        fs::remove_file(root.join(file))?;
    }
    let mut damaged = bytes.clone();
    // Keep the ZIP directory and first entry intact. NNTP will supply a
    // valid yEnc CRC for this copy. The second member must fail at unpack.
    let at = damaged
        .windows(e2.bytes.len())
        .position(|w| w == e2.bytes)
        .expect("stored second member");
    damaged[at + e2.bytes.len() - 1] ^= 1;
    Ok((
        Sample {
            name,
            bytes,
            height: 0,
        },
        Sample {
            name: "damaged.zip",
            bytes: damaged,
            height: 0,
        },
    ))
}

// Compare the actual bytes separately so a mismatch cannot dump media in a log.
fn identity(path: &Path) -> Trial<impl std::fmt::Debug + PartialEq> {
    let id = StorageEngine::inspect_file(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = fs::symlink_metadata(path)?;
        assert!(m.is_file());
        Ok((id, m.uid(), m.gid(), m.mode()))
    }
    #[cfg(not(unix))]
    Ok(id)
}

async fn run_library(archived: bool) -> Trial {
    let tmp = TempDirGuard::new("monarr-first-library");
    let root = tmp.0.canonicalize()?;
    let e1 = sample(
        &root,
        "Night.Ferry.S01E01.1080p.WEB-DL.mkv",
        1080,
        "red",
        440,
    )?;
    let e2 = sample(
        &root,
        "Night.Ferry.S01E02.1080p.WEB-DL.mkv",
        1080,
        "blue",
        500,
    )?;
    let hd = sample(
        &root,
        "Glass.Harbor.2023.1080p.WEB-DL.mkv",
        1080,
        "green",
        200,
    )?;
    let uhd = sample(
        &root,
        "Glass.Harbor.2023.2160p.UHD.BluRay.REMUX.mkv",
        2160,
        "orange",
        650,
    )?;
    let archives = archived.then(|| packed(&root, &e1, &e2)).transpose()?;
    let mut primary_articles =
        BTreeMap::from([("hd", article("hd", &hd)), ("uhd", article("uhd", &uhd))]);
    let (pack_doc, fill_id, fill_article) = if let Some((valid, bad)) = &archives {
        primary_articles.insert("damaged", article("damaged", bad));
        (
            nzb(&[("season", valid)]),
            "season",
            article("season", valid),
        )
    } else {
        primary_articles.insert("e1", article("e1", &e1));
        (nzb(&[("e2", &e2), ("e1", &e1)]), "e2", article("e2", &e2))
    };
    primary_articles.insert(fill_id, b"430 no such article\r\n".to_vec());
    let hd_doc = nzb(&[("hd", &hd)]);
    let uhd_doc = nzb(&[("uhd", &uhd)]);
    let mut cfg = native_queue_config_at(&root);
    cfg.usenet.processing.enabled = archived;
    cfg.usenet.processing.archive_bin = "monarr-archive".into();
    #[cfg(unix)]
    let _archive_worker = if archived {
        Some(super::super::archive_worker::attach(&mut cfg.usenet).await?)
    } else {
        None
    };
    let primary = queue_test_provider(&mut cfg).await;
    let spare = queue_test_provider(&mut cfg).await;
    cfg.usenet.servers[1].priority = 1;
    cfg.usenet.servers[1].name = "fill".into();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let source = IndexerConfig {
        id: "fixture".into(),
        name: "Fixture".into(),
        kind: IndexerKind::Newznab,
        url: format!("http://{}/api", listener.local_addr()?),
        ignore_env_proxy: Some(true),
        ..Default::default()
    };
    let stop = CancellationToken::new();
    let feed = tokio::spawn(indexer(
        listener,
        BTreeMap::from([
            ("pack", pack_doc.clone()),
            ("hd", hd_doc.clone()),
            ("uhd", uhd_doc.clone()),
        ]),
        stop.clone(),
    ));
    let (db, manager, engine, _) =
        native_importer_with_indexers(&root, &cfg.usenet, &[source]).await?;
    let (mut tv, mut episodes, _, pending) = seed_night_ferry_fixture(&db, &manager).await?;
    tv.quality_profile = if archived {
        "hd-bluray-web"
    } else {
        "uhd-remux"
    }
    .into();
    db.upsert_catalog_item(&tv).await?;
    for n in &mut episodes {
        n.status = NodeStatus::Wanted;
        db.upsert_catalog_node(n).await?;
    }
    let mut film = manager
        .add_item(AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Glass Harbor".into(),
            year: Some(2023),
            external_id: None,
            quality_profile: Some("uhd-remux".into()),
            monitored: true,
            root_path: None,
        })
        .await?;
    film.metadata_json["allow_dual_version"] = json!(true);
    db.upsert_catalog_item(&film).await?;
    let requests = movie_requests(&db, &film).await?;
    let pack = select_release(
        &manager,
        &tv,
        SERIES,
        episodes.iter().map(|n| n.id.clone()).collect(),
        &pack_doc,
    )
    .await?;
    let standard = select_release(&manager, &film, HD, vec![], &hd_doc).await?;
    let cinema = select_release(&manager, &film, UHD, vec![], &uhd_doc).await?;
    let mut hold = AddTransferRequest::from_source(TransferSource::NzbBytes(
        nzb(&[("paused", &e1)]).into_bytes(),
    ));
    hold.paused = true;
    let paused = engine.add_transfer(hold).await?;
    let sibling = paused.info_hash.clone();
    let damaged = if let Some((_, bad)) = &archives {
        let add = AddTransferRequest::from_source(TransferSource::NzbBytes(
            nzb(&[("damaged", bad)]).into_bytes(),
        ));
        Some((engine.add_transfer(add).await?.info_hash, bad))
    } else {
        None
    };
    let jobs = 4 + usize::from(archived);
    assert_eq!(engine.list_transfers().await?.len(), jobs);
    // Restart after the queue accepted the jobs. No indexer is available again.
    stop.cancel();
    feed.await??;
    drop((manager, db, engine));
    let (db, manager, engine, _) = native_importer(&root, &cfg.usenet).await?;
    let stop = CancellationToken::new();
    let first = tokio::spawn(provider(primary, primary_articles, stop.clone()));
    let backup = tokio::spawn(provider(
        spare,
        BTreeMap::from([(fill_id, fill_article)]),
        stop.clone(),
    ));
    let run_engine = engine.clone();
    let token = stop.clone();
    let worker =
        tokio::spawn(async move { monarr_core::Module::run(run_engine.as_ref(), token).await });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let rows = engine.list_transfers().await?;
        assert_eq!(rows.len(), jobs);
        let held = damaged.as_ref().is_none_or(|(hash, _)| {
            rows.iter()
                .any(|r| &r.info_hash == hash && r.state == TransferState::Error)
        });
        for row in &rows {
            if row.state == TransferState::Error {
                assert!(
                    damaged
                        .as_ref()
                        .is_some_and(|(hash, _)| &row.info_hash == hash),
                    "unexpected error: {:?}",
                    row.tracker_status
                );
            }
        }
        assert_eq!(
            rows.iter().find(|r| r.info_hash == sibling).unwrap().state,
            TransferState::Paused
        );
        if rows
            .iter()
            .filter(|r| {
                r.state == TransferState::Completed && r.client_state.as_deref() == Some("verified")
            })
            .count()
            == 3
            && held
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "NNTP verification timed out: {rows:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    stop.cancel();
    worker.await??;
    let status = engine.status().await;
    assert_eq!((status.completed_jobs, status.total_jobs), (3, jobs));
    assert_eq!(status.servers.len(), 2);
    for (name, wire, missing) in [("test", first.await??, 1), ("fill", backup.await??, 0)] {
        let server = status.servers.iter().find(|s| s.name == name).unwrap();
        assert!(wire > 0);
        assert_eq!(server.body_wire_bytes, wire);
        assert_eq!(server.missing_articles, missing);
        assert_eq!(server.corrupt_articles, 0);
    }
    assert!(db.list_media_files(None).await?.is_empty());
    drop((manager, db, engine));

    let (db, manager, engine, _) = native_importer(&root, &cfg.usenet).await?;
    if let Some((hash, bad)) = &damaged {
        let failed = engine.get_transfer(hash).await?.unwrap();
        assert_eq!(failed.state, TransferState::Error);
        assert_eq!(failed.client_state.as_deref(), Some("needs_attention"));
        assert!(
            failed
                .tracker_status
                .as_deref()
                .unwrap()
                .contains("archive extraction failed"),
            "{:?}",
            failed.tracker_status
        );
        // Reopening clears `files` on `TransferState::Error` while preserving the raw archive on disk.
        // Neither a staged first member nor a usable manifest may survive.
        let raw = failed.save_path.join(bad.name);
        assert!(failed.files.is_empty());
        assert_eq!(
            fs::read_dir(&failed.save_path)?
                .map(|r| r.unwrap().path())
                .collect::<Vec<_>>(),
            vec![raw.clone()]
        );
        assert!(fs::read(raw)? == bad.bytes);
        assert!(matches!(
            db.usenet_import(hash).await?,
            monarr_db::UsenetImport::Pending
        ));
        assert!(manager
            .process_completed_transfer(hash, &failed.save_path)
            .await?
            .is_empty());
    }
    let monarr_db::UsenetImport::Ready(info) = db.usenet_import(&pack.info_hash).await? else {
        panic!("missing verified season")
    };
    assert_eq!(info.files.len(), 2);
    let e02 = &info
        .files
        .iter()
        .find(|f| f.path.ends_with(e2.name))
        .unwrap()
        .path;
    let dest = SonarrDomain::plan_sonarr_import_path(
        &tv,
        &episodes[1..],
        e02,
        &manager.load_sonarr_naming().await,
        e02.file_stem().unwrap().to_str().unwrap(),
        &[],
    );
    assert!(dest.starts_with(&root));
    fs::create_dir_all(dest.parent().unwrap())?;
    fs::write(&dest, b"occupied")?;
    let other = dest.with_file_name("unrelated.mkv");
    fs::write(&other, b"unrelated")?;
    let original = identity(&other)?;
    manager.reconcile_pending_imports(None).await?;
    assert_eq!(fs::read(&dest)?, b"occupied");
    let partial = db.list_media_files(Some(tv.id.clone())).await?;
    assert_eq!(partial.len(), 1);
    assert!(fs::read(&partial[0].path)? == e1.bytes);
    let installed = identity(&partial[0].path)?;
    check_season_requests(&db, &tv.id, &pending, "partially_available").await?;
    drop((manager, db, engine));

    fs::remove_file(&dest)?;
    let (db, manager, engine, _) = native_importer(&root, &cfg.usenet).await?;
    manager.reconcile_pending_imports(None).await?;
    assert_eq!(identity(&partial[0].path)?, installed);
    assert!(fs::read(&dest)? == e2.bytes);
    assert_eq!(db.list_media_files(None).await?.len(), 4);
    assert!(db.pending_transfer_import_hashes().await?.is_empty());
    drop((manager, db, engine));

    let (db, manager, engine, _) = native_importer(&root, &cfg.usenet).await?;
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    check_season_requests(&db, &tv.id, &pending, "available").await?;
    let req = RequestsEngine::new(Default::default(), db.clone(), EventBus::default());
    for id in requests {
        assert_eq!(req.get_request(&id).await?.unwrap().status, "available");
    }
    drop(req);
    assert_eq!(db.list_grab_history_for_item(&tv.id).await?.len(), 1);
    assert_eq!(db.list_grab_history_for_item(&film.id).await?.len(), 2);
    assert_eq!(db.due_import_effects().await?.len(), 4);
    let tv_ids = check_binding(
        &db,
        &pack,
        &[(Some(&episodes[0].id), &e1), (Some(&episodes[1].id), &e2)],
    )
    .await?;
    assert_eq!(partial[0].id, tv_ids[0]);
    let hd_id = check_binding(&db, &standard, &[(None, &hd)])
        .await?
        .remove(0);
    let uhd_id = check_binding(&db, &cinema, &[(None, &uhd)])
        .await?
        .remove(0);
    deliver(&db, &[&tv_ids[0], &tv_ids[1], &hd_id, &uhd_id], 3, 0).await?;
    let second = identity(&dest)?;
    drop((manager, db, engine));
    play(
        &root,
        &[
            (tv_ids[0].clone(), &e1),
            (tv_ids[1].clone(), &e2),
            (hd_id.clone(), &hd),
            (uhd_id.clone(), &uhd),
        ],
        None,
    )
    .await?;
    let (db, manager, engine, _) = native_importer(&root, &cfg.usenet).await?;
    assert!(db.due_import_effects().await?.is_empty());
    // Both upgrades replace only E01. Crossing into 4K removes E01 from
    // the standard season request, even while both episodes remain playable.
    let (filename, height, season_after_upgrade) = if archived {
        ("Night.Ferry.S01E01.1080p.BluRay.mkv", 1080, "available")
    } else {
        (
            "Night.Ferry.S01E01.2160p.WEB-DL.mkv",
            2160,
            "partially_available",
        )
    };
    let upgrade = sample(&root, filename, height, "purple", 900)?;
    let src = root.join(upgrade.name);
    fs::write(&src, &upgrade.bytes)?;
    let seed = root.join("seed.mkv");
    fs::hard_link(&src, &seed)?;
    let seed_id = identity(&seed)?;
    let better = manager
        .import_file_for_item(&tv.id, &src, filename.strip_suffix(".mkv").unwrap(), None)
        .await?;
    assert_eq!(
        db.get_media_file_details(&better.media_file_id)
            .await?
            .unwrap()
            .node_ids,
        vec![episodes[0].id.clone()]
    );
    let late = sample(
        &root,
        "Glass.Harbor.2023.720p.WEB-DL.mkv",
        720,
        "white",
        150,
    )?;
    let path = root.join(late.name);
    fs::write(&path, &late.bytes)?;
    let original_late = identity(&path)?;
    let refused = manager
        .import_file_for_item(&film.id, &path, "Glass.Harbor.2023.720p.WEB-DL", None)
        .await;
    assert!(
        matches!(&refused,Err(monarr_core::MonarrError::Policy(reason)) if reason.contains("late downgrade")),
        "{refused:?}"
    );
    assert_eq!(identity(&path)?, original_late);
    assert!(fs::read(&path)? == late.bytes);
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    let active = db.list_media_files(None).await?;
    assert_eq!(active.len(), 4);
    let outputs = [
        (better.media_file_id, &upgrade),
        (tv_ids[1].clone(), &e2),
        (hd_id, &hd),
        (uhd_id, &uhd),
    ];
    for (id, _) in &outputs {
        assert!(active.iter().any(|f| &f.id == id));
    }
    let after = engine.get_transfer(&sibling).await?.unwrap();
    assert_eq!(after.state, TransferState::Paused);
    assert_eq!(after.save_path, paused.save_path);
    assert_eq!(after.id, paused.id);
    assert_eq!(after.downloaded_bytes, 0);
    assert!(fs::read_dir(&after.save_path)?.next().is_none());
    // The old pack completion must never restore the superseded E01.
    assert!(manager
        .process_completed_transfer(&pack.info_hash, &root)
        .await?
        .is_empty());
    assert_eq!(db.due_import_effects().await?, vec![outputs[0].0.clone()]);
    deliver(&db, &[&outputs[0].0], 0, 7).await?;
    if let Some((hash, _)) = &damaged {
        assert!(matches!(
            db.usenet_import(hash).await?,
            monarr_db::UsenetImport::Pending
        ));
        assert!(db
            .list_transfer_file_bindings_by_hash(hash)
            .await?
            .is_empty());
    }
    drop((manager, db, engine));
    play(&root, &outputs, Some(&tv_ids[0])).await?;
    let db = Database::open(&root.join("native.db"))?;
    let deliveries = NotificationsEngine::new(Default::default(), db.clone(), EventBus::default())
        .list_deliveries(None, 16)
        .await?;
    assert_eq!(deliveries.len(), 8);
    assert_eq!(
        deliveries
            .iter()
            .filter(|d| d.status == "sent" && d.attempts == 1)
            .count(),
        7
    );
    assert_eq!(
        deliveries
            .iter()
            .filter(|d| d.status == "uncertain" && d.attempts == 1)
            .count(),
        1
    );
    assert!(db.due_import_effects().await?.is_empty());
    check_season_requests(&db, &tv.id, &pending, season_after_upgrade).await?;
    assert_eq!(identity(&dest)?, second);
    assert_eq!(identity(&seed)?, seed_id);
    assert_eq!(identity(&src)?, seed_id);
    assert!(fs::read(&seed)? == upgrade.bytes);
    assert_eq!(identity(&other)?, original);
    assert_eq!(fs::read(other)?, b"unrelated");
    Ok(())
}
