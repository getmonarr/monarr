use super::*;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, Request, StatusCode};
use monarr_core::config::MediaServerConfig;
use monarr_mediaserver::MediaServerEngine;
use std::net::SocketAddr;
use std::process::Command;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tower::ServiceExt;

fn with_loopback(mut req: Request<Body>) -> Request<Body> {
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5000))));
    req
}

fn mp4_box(typ: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let len = (8 + payload.len()) as u32;
    let mut out = Vec::with_capacity(len as usize);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(typ);
    out.extend_from_slice(payload);
    out
}

fn mp4_full_box(typ: &[u8; 4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
    let mut inner = Vec::with_capacity(4 + payload.len());
    inner.push(version);
    inner.extend_from_slice(&flags.to_be_bytes()[1..4]);
    inner.extend_from_slice(payload);
    mp4_box(typ, &inner)
}

struct SyntheticMp4Fixture {
    bytes: Vec<u8>,
    fixture_kind: &'static str,
    is_real_ffmpeg_decode: bool,
}

fn synthetic_faststart_mp4_test_fixture() -> SyntheticMp4Fixture {
    let mut ftyp_payload = Vec::with_capacity(16);
    ftyp_payload.extend_from_slice(b"isom");
    ftyp_payload.extend_from_slice(&0x200u32.to_be_bytes());
    ftyp_payload.extend_from_slice(b"isommp41");
    let ftyp = mp4_box(b"ftyp", &ftyp_payload);

    let mut mvhd_payload = vec![0u8; 96];
    mvhd_payload[8..12].copy_from_slice(&1000u32.to_be_bytes()); // timescale
    mvhd_payload[12..16].copy_from_slice(&1000u32.to_be_bytes()); // duration (1s)
    mvhd_payload[16..20].copy_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    mvhd_payload[20..22].copy_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    mvhd_payload[32..36].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    mvhd_payload[48..52].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    mvhd_payload[64..68].copy_from_slice(&0x4000_0000u32.to_be_bytes());
    mvhd_payload[92..96].copy_from_slice(&2u32.to_be_bytes()); // next_track_id
    let mvhd = mp4_full_box(b"mvhd", 0, 0, &mvhd_payload);

    let mut tkhd_payload = vec![0u8; 80];
    tkhd_payload[8..12].copy_from_slice(&1u32.to_be_bytes()); // track_id = 1
    tkhd_payload[16..20].copy_from_slice(&1000u32.to_be_bytes()); // duration
    tkhd_payload[36..40].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    tkhd_payload[52..56].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    tkhd_payload[68..72].copy_from_slice(&0x4000_0000u32.to_be_bytes());
    tkhd_payload[72..76].copy_from_slice(&(160u32 << 16).to_be_bytes());
    tkhd_payload[76..80].copy_from_slice(&(120u32 << 16).to_be_bytes());
    let tkhd = mp4_full_box(b"tkhd", 0, 3, &tkhd_payload);

    let mut mdhd_payload = vec![0u8; 20];
    mdhd_payload[8..12].copy_from_slice(&1000u32.to_be_bytes());
    mdhd_payload[12..16].copy_from_slice(&1000u32.to_be_bytes());
    mdhd_payload[16..18].copy_from_slice(&0x55C4u16.to_be_bytes());
    let mdhd = mp4_full_box(b"mdhd", 0, 0, &mdhd_payload);

    let mut hdlr_payload = vec![0u8; 21];
    hdlr_payload[4..8].copy_from_slice(b"vide");
    let hdlr = mp4_full_box(b"hdlr", 0, 0, &hdlr_payload);
    let vmhd = mp4_full_box(b"vmhd", 0, 1, &[0u8; 8]);
    let url_box = mp4_full_box(b"url ", 0, 1, &[]);
    let mut dref_payload = 1u32.to_be_bytes().to_vec();
    dref_payload.extend_from_slice(&url_box);
    let dinf = mp4_box(b"dinf", &mp4_full_box(b"dref", 0, 0, &dref_payload));

    let sample_payload: Vec<u8> = (0..2048u32)
        .map(|i| ((i.wrapping_mul(37) ^ (i >> 3)) & 0xff) as u8)
        .collect();

    let mut avc1_payload = vec![0u8; 78];
    avc1_payload[6..8].copy_from_slice(&1u16.to_be_bytes()); // data_ref_index
    avc1_payload[24..26].copy_from_slice(&160u16.to_be_bytes());
    avc1_payload[26..28].copy_from_slice(&120u16.to_be_bytes());
    avc1_payload[28..32].copy_from_slice(&0x0048_0000u32.to_be_bytes());
    avc1_payload[32..36].copy_from_slice(&0x0048_0000u32.to_be_bytes());
    avc1_payload[40..42].copy_from_slice(&1u16.to_be_bytes());
    avc1_payload[74..76].copy_from_slice(&24u16.to_be_bytes());
    avc1_payload[76..78].copy_from_slice(&(-1i16).to_be_bytes());
    let avc1 = mp4_box(b"avc1", &avc1_payload);
    let mut stsd_payload = 1u32.to_be_bytes().to_vec();
    stsd_payload.extend_from_slice(&avc1);
    let stsd = mp4_full_box(b"stsd", 0, 0, &stsd_payload);

    let mut stts_payload = Vec::new();
    stts_payload.extend_from_slice(&1u32.to_be_bytes());
    stts_payload.extend_from_slice(&1u32.to_be_bytes());
    stts_payload.extend_from_slice(&1000u32.to_be_bytes());
    let stts = mp4_full_box(b"stts", 0, 0, &stts_payload);

    let mut stsc_payload = Vec::new();
    stsc_payload.extend_from_slice(&1u32.to_be_bytes());
    stsc_payload.extend_from_slice(&1u32.to_be_bytes());
    stsc_payload.extend_from_slice(&1u32.to_be_bytes());
    stsc_payload.extend_from_slice(&1u32.to_be_bytes());
    let stsc = mp4_full_box(b"stsc", 0, 0, &stsc_payload);

    let mut stsz_payload = Vec::new();
    stsz_payload.extend_from_slice(&(sample_payload.len() as u32).to_be_bytes());
    stsz_payload.extend_from_slice(&1u32.to_be_bytes());
    let stsz = mp4_full_box(b"stsz", 0, 0, &stsz_payload);

    let build_moov = |chunk_offset: u32| -> Vec<u8> {
        let mut stco_payload = Vec::new();
        stco_payload.extend_from_slice(&1u32.to_be_bytes());
        stco_payload.extend_from_slice(&chunk_offset.to_be_bytes());
        let stco = mp4_full_box(b"stco", 0, 0, &stco_payload);
        let stbl = mp4_box(
            b"stbl",
            &[stsd.clone(), stts.clone(), stsc.clone(), stsz.clone(), stco].concat(),
        );
        let minf = mp4_box(b"minf", &[vmhd.clone(), dinf.clone(), stbl].concat());
        let mdia = mp4_box(b"mdia", &[mdhd.clone(), hdlr.clone(), minf].concat());
        let trak = mp4_box(b"trak", &[tkhd.clone(), mdia].concat());
        mp4_box(b"moov", &[mvhd.clone(), trak].concat())
    };

    let tentative_moov = build_moov(0);
    let mdat_payload_offset = (ftyp.len() + tentative_moov.len() + 8) as u32;
    let moov = build_moov(mdat_payload_offset);
    let mdat = mp4_box(b"mdat", &sample_payload);

    let mut out = Vec::with_capacity(ftyp.len() + moov.len() + mdat.len());
    out.extend_from_slice(&ftyp);
    out.extend_from_slice(&moov);
    out.extend_from_slice(&mdat);
    SyntheticMp4Fixture {
        bytes: out,
        fixture_kind: "synthetic_faststart_mp4_test_fixture",
        is_real_ffmpeg_decode: false,
    }
}

fn generate_synthetic_mp4(dir: &Path) -> SyntheticMp4Fixture {
    let mp4_path = dir.join("synthetic-enclosure.mp4");
    match Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x120:rate=10",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100",
            "-t",
            "1",
            "-c:v",
            "mpeg4",
            "-q:v",
            "5",
            "-c:a",
            "aac",
            "-b:a",
            "64k",
            "-movflags",
            "+faststart",
        ])
        .arg(&mp4_path)
        .status()
    {
        Ok(status) => {
            assert!(status.success(), "ffmpeg synthetic mp4 generation failed");
            let bytes = std::fs::read(&mp4_path).unwrap();
            assert!(!bytes.is_empty(), "synthetic mp4 must not be empty");
            SyntheticMp4Fixture {
                bytes,
                fixture_kind: "real_ffmpeg_lavfi_mp4",
                is_real_ffmpeg_decode: true,
            }
        }
        Err(err)
            if err.kind() == std::io::ErrorKind::NotFound
                && std::env::var_os("MONARR_REQUIRE_FFMPEG").is_none() =>
        {
            synthetic_faststart_mp4_test_fixture()
        }
        Err(err) => panic!("ffmpeg must be available to generate synthetic enclosure: {err}"),
    }
}

#[tokio::test]
async fn p14_p15_authenticated_published_archive_playback_across_reopen_and_repoll() {
    let tmp = tempfile::tempdir().unwrap();
    let media_root = tmp.path().join("media-root");
    let fixture_dir = tmp.path().join("fixture");
    std::fs::create_dir_all(&media_root).unwrap();
    std::fs::create_dir_all(&fixture_dir).unwrap();

    let fixture = generate_synthetic_mp4(&fixture_dir);
    if std::env::var_os("MONARR_REQUIRE_FFMPEG").is_some() {
        assert!(
            fixture.is_real_ffmpeg_decode,
            "MONARR_REQUIRE_FFMPEG=1 must run against real ffmpeg media generation"
        );
    } else if !fixture.is_real_ffmpeg_decode {
        assert_eq!(fixture.fixture_kind, "synthetic_faststart_mp4_test_fixture");
    }
    let payload = Arc::new(fixture.bytes);
    let payload_len = payload.len();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://127.0.0.1:{}", addr.port());
    let base_srv = base.clone();
    let payload_srv = Arc::clone(&payload);

    let server_task = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let base = base_srv.clone();
            let payload = Arc::clone(&payload_srv);
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let has_etag = req.to_ascii_lowercase().contains("if-none-match: \"v1\"");

                if first_line.starts_with("GET /feed.xml") {
                    if has_etag {
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 304 Not Modified\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                    } else {
                        let body = format!(
                            r#"<?xml version="1.0" encoding="utf-8"?>
<rss version="2.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd">
  <channel>
    <title>Archive Show</title>
    <description>Synthetic FFmpeg Enclosure Feed</description>
    <item>
      <title>Archive Episode 01</title>
      <guid>ep-p14-p15</guid>
      <pubDate>Wed, 15 Apr 2026 12:00:00 +0000</pubDate>
      <enclosure url="{base}/ep1.mp4" length="{}" type="video/mp4" />
    </item>
  </channel>
</rss>"#,
                            payload.len()
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/rss+xml\r\nETag: \"v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                } else if first_line.starts_with("GET /ep1.mp4") {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(&payload).await;
                }
            });
        }
    });

    let db_path = tmp.path().join("p14-p15-playback.db");
    let cfg = FeedsDomainConfig {
        root_path: media_root.clone(),
        retention_days: 0,
        ..Default::default()
    };
    let auth_token = "p14-p15-playback-token";

    // P14: Actual RSS feed ingest + enclosure download + archive publish.
    let db = Database::open(&db_path).unwrap();
    let engine = RssFeedEngine::new(cfg.clone(), db.clone(), EventBus::default())
        .with_test_allow_loopback(true);

    let added = engine
        .add_feed(AddRssFeedReq {
            feed_url: format!("{base}/feed.xml"),
            ..Default::default()
        })
        .await
        .unwrap();
    let feed_id = added["feed"]["id"].as_str().unwrap().to_string();
    assert_eq!(added["poll"]["queued"], 1);

    let batch = engine.process_queue_batch(1).await.unwrap();
    assert_eq!(batch["succeeded"], 1);

    let (items, _) = db
        .list_rss_feed_items(Some(&feed_id), None, 10, 0)
        .await
        .unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].status, "downloaded");

    let media_file_id = items[0]
        .media_file_id
        .clone()
        .expect("downloaded RSS item must map to media_file_id");
    let archived_path = PathBuf::from(items[0].file_path.as_ref().unwrap());
    assert!(archived_path.starts_with(&media_root));
    assert_eq!(std::fs::read(&archived_path).unwrap(), *payload);

    let initial_mf = db
        .get_media_file(&media_file_id)
        .await
        .unwrap()
        .expect("media_file row must exist");
    assert_eq!(initial_mf.size_bytes, payload_len as u64);

    // P15: Authenticated MediaServerEngine playback with explicit allowed root.
    let srv = MediaServerEngine::new(MediaServerConfig::default(), db.clone())
        .with_auth_token(auth_token)
        .with_allowed_media_roots(vec![media_root.clone()]);
    let app = srv.router();

    let stream_uri = format!("/Videos/{media_file_id}/stream");

    // Unauthorized requests must be refused (401).
    let unauth = app
        .clone()
        .oneshot(with_loopback(
            Request::builder()
                .uri(&stream_uri)
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let wrong_tok = app
        .clone()
        .oneshot(with_loopback(
            Request::builder()
                .uri(&stream_uri)
                .header("x-emby-token", "wrong-token")
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(wrong_tok.status(), StatusCode::UNAUTHORIZED);

    // Authenticated valid range -> 206 Partial Content with exact bytes.
    let range_end = (payload_len - 1).min(511);
    let range_hdr = format!("bytes=0-{range_end}");
    let partial = app
        .clone()
        .oneshot(with_loopback(
            Request::builder()
                .uri(&stream_uri)
                .header("x-emby-token", auth_token)
                .header(header::RANGE, &range_hdr)
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(partial.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        partial.headers().get(header::CONTENT_RANGE).unwrap(),
        &format!("bytes 0-{range_end}/{payload_len}")
    );
    let partial_bytes = axum::body::to_bytes(partial.into_body(), payload_len + 1024)
        .await
        .unwrap();
    assert_eq!(&partial_bytes[..], &payload[0..=range_end]);

    // Authenticated unsatisfiable range -> 416 Range Not Satisfiable.
    let invalid_range = format!("bytes={}-{}", payload_len + 100, payload_len + 200);
    let out_of_range = app
        .clone()
        .oneshot(with_loopback(
            Request::builder()
                .uri(&stream_uri)
                .header("x-emby-token", auth_token)
                .header(header::RANGE, &invalid_range)
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(out_of_range.status(), StatusCode::RANGE_NOT_SATISFIABLE);

    // Reopen database + engines and re-poll feed; verify stable media mapping and replay.
    drop(app);
    drop(engine);
    drop(db);

    let reopened_db = Database::open(&db_path).unwrap();
    let reopened_engine = RssFeedEngine::new(cfg, reopened_db.clone(), EventBus::default())
        .with_test_allow_loopback(true);

    let repoll = reopened_engine.poll_feed(&feed_id, false).await.unwrap();
    assert_eq!(repoll["not_modified"], true);
    let repoll_batch = reopened_engine.process_queue_batch(1).await.unwrap();
    assert_eq!(repoll_batch["processed"], 0);

    let (items_after, _) = reopened_db
        .list_rss_feed_items(Some(&feed_id), None, 10, 0)
        .await
        .unwrap();
    assert_eq!(items_after.len(), 1);
    assert_eq!(items_after[0].status, "downloaded");
    assert_eq!(
        items_after[0].media_file_id.as_deref(),
        Some(media_file_id.as_str())
    );
    assert_eq!(items_after[0].file_path.as_deref(), archived_path.to_str());

    let reopened_mf = reopened_db
        .get_media_file(&media_file_id)
        .await
        .unwrap()
        .expect("media_file row must persist across reopen");
    assert_eq!(reopened_mf.catalog_item_id, initial_mf.catalog_item_id);
    assert_eq!(reopened_mf.path, initial_mf.path);
    assert_eq!(reopened_mf.size_bytes, initial_mf.size_bytes);

    let reopened_srv = MediaServerEngine::new(MediaServerConfig::default(), reopened_db)
        .with_auth_token(auth_token)
        .with_allowed_media_roots(vec![media_root]);
    let reopened_app = reopened_srv.router();

    let mid_start = 128usize.min(payload_len - 1);
    let mid_end = (mid_start + 255).min(payload_len - 1);
    let mid_range = format!("bytes={mid_start}-{mid_end}");
    let replay = reopened_app
        .oneshot(with_loopback(
            Request::builder()
                .uri(&format!("/stream/{media_file_id}"))
                .header("x-emby-token", auth_token)
                .header(header::RANGE, &mid_range)
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        replay.headers().get(header::CONTENT_RANGE).unwrap(),
        &format!("bytes {mid_start}-{mid_end}/{payload_len}")
    );
    let replay_bytes = axum::body::to_bytes(replay.into_body(), payload_len + 1024)
        .await
        .unwrap();
    assert_eq!(&replay_bytes[..], &payload[mid_start..=mid_end]);

    server_task.abort();
}
