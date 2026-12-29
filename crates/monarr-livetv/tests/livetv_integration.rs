use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, Method, Request, StatusCode};
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use chrono::Utc;
use flate2::write::GzEncoder;
use flate2::Compression;
use monarr_core::{EventBus, LiveChannelSpec, LiveTvModuleConfig, MonarrEvent, SecretVault};
use monarr_db::livetv::{
    decrypt_livetv_stream_url, LiveTvChannelRow, LiveTvChannelStreamRow, LiveTvEpgSourceRow,
    LiveTvSourceRow, LiveTvStreamProfileRow, LiveTvStreamRow,
};
use monarr_db::Database;
use monarr_kernel::{
    ContainerMemoryBudget, HttpClientPool, MemoryPressureMonitor, SharedAdmissionController, MIB,
};
use monarr_livetv::curation::{apply_curation_rules, preview_curation_rules};
use monarr_livetv::epg::matcher::{apply_automatch, normalize_callsign, preview_automatch};
use monarr_livetv::epg::xmltv::{ingest_xmltv_file, parse_xmltv_timestamp};
use monarr_livetv::ingest::m3u::parse_m3u_str;
use monarr_livetv::logos::{fetch_and_validate_logo_bytes, validate_logo_bytes};
use monarr_livetv::protocols::auth::X_MONARR_AUTH_FAILED_HEADER;
use monarr_livetv::proxy::{
    ClientConnectMeta, SubscribeOutcome, TsSyncFramer, TS_PACKET_SIZE, TS_SYNC_BYTE,
};
use monarr_livetv::{
    LiveTvEngine, LEGACY_IMPORTED_SOURCE_ID, LEGACY_KV_CHANNELS_KEY, LEGACY_KV_MIGRATED_KEY,
};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::Write;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tower::ServiceExt;

fn build_test_engine(cfg: LiveTvModuleConfig, dir: &std::path::Path) -> LiveTvEngine {
    let db = Database::open(&dir.join("monarr.db")).unwrap();
    let vault = SecretVault::from_raw_key([0x42; 32]);
    let http = HttpClientPool::new().unwrap();
    let budget = ContainerMemoryBudget::from_cgroup_limit(Some(256 * MIB));
    let admission = SharedAdmissionController::new(&budget);
    let memory = Arc::new(MemoryPressureMonitor::new(budget));
    let events = EventBus::default();
    LiveTvEngine::new(
        cfg,
        dir.to_path_buf(),
        db,
        vault,
        http,
        admission,
        memory,
        events,
    )
}

/// Build a valid 188-byte MPEG-TS PAT packet (PID 0x0000) pointing Program 1 -> PMT PID `pmt_pid`.
fn make_pat_packet(pmt_pid: u16) -> [u8; TS_PACKET_SIZE] {
    let mut pkt = [0xFFu8; TS_PACKET_SIZE];
    pkt[0] = TS_SYNC_BYTE;
    pkt[1] = 0x40; // PUSI=1, PID=0x0000
    pkt[2] = 0x00;
    pkt[3] = 0x10; // payload only
    pkt[4] = 0x00; // pointer field
    pkt[5] = 0x00; // table_id = PAT
    pkt[6] = 0xB0; // section_syntax_indicator + len high
    pkt[7] = 0x0D; // section_length = 13 (5 header + 4 entry + 4 crc)
    pkt[8] = 0x00;
    pkt[9] = 0x01; // transport_stream_id
    pkt[10] = 0xC1;
    pkt[11] = 0x00;
    pkt[12] = 0x00;
    // Program 1 -> pmt_pid
    pkt[13] = 0x00;
    pkt[14] = 0x01;
    pkt[15] = 0xE0 | ((pmt_pid >> 8) as u8 & 0x1F);
    pkt[16] = (pmt_pid & 0xFF) as u8;
    // Dummy CRC (neutral bytes so payload tag markers 0x11/0x22 are unambiguous)
    pkt[17] = 0xAA;
    pkt[18] = 0xBB;
    pkt[19] = 0xCC;
    pkt[20] = 0xDD;
    pkt
}

/// Build a valid 188-byte MPEG-TS packet for `pid` filled with `tag`.
fn make_ts_packet(pid: u16, tag: u8) -> [u8; TS_PACKET_SIZE] {
    let mut pkt = [tag; TS_PACKET_SIZE];
    pkt[0] = TS_SYNC_BYTE;
    pkt[1] = ((pid >> 8) as u8) & 0x1F;
    pkt[2] = (pid & 0xFF) as u8;
    pkt[3] = 0x10;
    pkt
}

fn make_ts_burst(pmt_pid: u16, tag: u8, payload_packets: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity((payload_packets + 2) * TS_PACKET_SIZE);
    out.extend_from_slice(&make_pat_packet(pmt_pid));
    let mut pmt = make_ts_packet(pmt_pid, tag);
    pmt[1] |= 0x40; // ISO 13818-1 PUSI bit required for PMT section start
    out.extend_from_slice(&pmt);
    for _ in 0..payload_packets {
        out.extend_from_slice(&make_ts_packet(0x0100, tag));
    }
    out
}

#[test]
fn ts_sync_locks_onto_0x47_stride_and_extracts_pat_pmt() {
    let mut framer = TsSyncFramer::new();
    // Prepend 37 bytes of unaligned garbage (even containing a stray 0x47 byte!)
    let mut noisy = vec![0xAAu8; 37];
    noisy[11] = TS_SYNC_BYTE;
    noisy.extend_from_slice(&make_ts_burst(0x0123, 0x55, 8));

    let chunks = framer.push(&noisy);
    assert!(!chunks.is_empty(), "framer must emit aligned TS chunks");
    for c in &chunks {
        assert_eq!(c.len() % TS_PACKET_SIZE, 0);
        assert_eq!(c[0], TS_SYNC_BYTE);
        for pkt in c.as_chunks::<TS_PACKET_SIZE>().0 {
            assert_eq!(pkt[0], TS_SYNC_BYTE);
        }
    }
    assert!(framer.latest_pat().is_some(), "PAT packet must be cached");
    assert!(framer.latest_pmt().is_some(), "PMT packet must be cached");
}

#[tokio::test]
async fn streaming_xmltv_gz_multi_mb_ingests_chunked_and_prunes_expired() {
    let dir = tempdir().unwrap();
    let engine = build_test_engine(LiveTvModuleConfig::default(), dir.path());

    // Verify bare timestamps parse strictly as UTC (never host TZ).
    assert_eq!(
        parse_xmltv_timestamp("20260501120000"),
        parse_xmltv_timestamp("20260501120000 +0000")
    );
    assert_eq!(
        parse_xmltv_timestamp("20260501140000 +0200"),
        parse_xmltv_timestamp("20260501120000 +0000")
    );

    let now_str = Utc::now().to_rfc3339();
    let src = LiveTvEpgSourceRow {
        id: "epg-gz-test".into(),
        name: "Big Gzipped XMLTV".into(),
        kind: "xmltv_file".into(),
        source_id: None,
        vault_secret_key: None,
        url_hint: None,
        priority: 10,
        refresh_interval_secs: 3600,
        retention_past_hours: 4,
        retention_future_hours: 168,
        ingest_matched_only: false,
        allow_private_ip: false,
        enabled: true,
        etag: None,
        last_modified: None,
        last_sync_at: None,
        last_channel_count: 0,
        last_programme_count: 0,
        last_error: None,
        created_at: now_str.clone(),
        updated_at: now_str,
    };
    engine.db().upsert_livetv_epg_source(&src).await.unwrap();

    // Generate a multi-MB uncompressed XMLTV (~3.5 MiB) compressed as `.xml.gz` with
    // 2,600 active programmes (> 5 chunks of 500) + expired rows that must be filtered/pruned.
    let gz_path = dir.path().join("guide.xml.gz");
    {
        let file = std::fs::File::create(&gz_path).unwrap();
        let mut gz = GzEncoder::new(file, Compression::fast());
        gz.write_all(b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<tv>\n")
            .unwrap();
        for ch_i in 0..20 {
            writeln!(
                gz,
                "  <channel id=\"ch{ch_i}.tv\"><display-name>Channel {ch_i} HD</display-name></channel>"
            )
            .unwrap();
        }
        let base_utc = Utc::now().timestamp();
        let pad =
            "Description payload padding for multi-megabyte streaming XMLTV test. ".repeat(18);
        // 20 channels * 130 programmes = 2,600 in-window programmes (~3.5 MiB raw XML)
        for ch_i in 0..20 {
            for slot in 0..130 {
                let start = chrono::DateTime::from_timestamp(base_utc + slot * 1800, 0)
                    .unwrap()
                    .format("%Y%m%d%H%M%S +0000");
                let stop = chrono::DateTime::from_timestamp(base_utc + (slot + 1) * 1800, 0)
                    .unwrap()
                    .format("%Y%m%d%H%M%S +0000");
                writeln!(
                    gz,
                    "  <programme start=\"{start}\" stop=\"{stop}\" channel=\"ch{ch_i}.tv\">\
                     <title>Show {ch_i}-{slot}</title><desc>{pad}</desc><category>News</category></programme>"
                )
                .unwrap();
            }
            // Out-of-window expired programme (48 hours ago -> dropped before DB insert)
            let old_s = chrono::DateTime::from_timestamp(base_utc - 48 * 3600, 0)
                .unwrap()
                .format("%Y%m%d%H%M%S +0000");
            let old_e = chrono::DateTime::from_timestamp(base_utc - 47 * 3600, 0)
                .unwrap()
                .format("%Y%m%d%H%M%S +0000");
            writeln!(
                gz,
                "  <programme start=\"{old_s}\" stop=\"{old_e}\" channel=\"ch{ch_i}.tv\">\
                 <title>Expired Old Show</title></programme>"
            )
            .unwrap();
        }
        gz.write_all(b"</tv>\n").unwrap();
        gz.finish().unwrap();
    }

    let outcome = ingest_xmltv_file(engine.db(), &src, &gz_path)
        .await
        .unwrap();
    assert_eq!(outcome.channels_seen, 20);
    assert_eq!(outcome.programmes_upserted, 2600);

    // Seed an expired programme directly and re-ingest to prove looped LIMIT 2000 pruning deletes it.
    let epg_ch = engine
        .db()
        .find_livetv_epg_channel_by_xmltv_id("ch0.tv")
        .await
        .unwrap()
        .unwrap();
    let very_old = Utc::now().timestamp() - 24 * 3600;
    engine
        .db()
        .upsert_livetv_epg_programmes_chunked(&[monarr_db::livetv::LiveTvEpgProgrammeRow {
            id: 0,
            epg_channel_id: epg_ch.id.clone(),
            start_utc: very_old,
            stop_utc: very_old + 1800,
            title: "Stale Programme".into(),
            subtitle: None,
            description: None,
            category: None,
            icon_url_hint: None,
            season_num: None,
            episode_num: None,
            catchup_id: None,
            flags: 0,
        }])
        .await
        .unwrap();

    let outcome2 = ingest_xmltv_file(engine.db(), &src, &gz_path)
        .await
        .unwrap();
    assert!(outcome2.pruned >= 1, "expired row must be pruned on sync");
}

#[tokio::test]
async fn proxy_fanout_semaphore_slow_client_eviction_and_stall_failover() {
    let dir = tempdir().unwrap();
    let cfg = LiveTvModuleConfig {
        ring_buffer_chunks: 16, // Small ring so slow-client lag eviction triggers deterministically
        drain_grace_secs: 1,
        ..LiveTvModuleConfig::default()
    };
    let engine = build_test_engine(cfg, dir.path());

    // Mock upstream server:
    // - `/stream1.ts`: emits 3 bursts tagged 0x11, then STALLS (hangs open without sending bytes).
    // - `/stream2.ts`: continuously emits bursts tagged 0x22 every 20ms.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let s1_conns = Arc::new(AtomicUsize::new(0));
    let s2_conns = Arc::new(AtomicUsize::new(0));
    let s1_c = Arc::clone(&s1_conns);
    let s2_c = Arc::clone(&s2_conns);

    let mock_server = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let s1 = Arc::clone(&s1_c);
            let s2 = Arc::clone(&s2_c);
            tokio::spawn(async move {
                let mut req_buf = [0u8; 1024];
                let n = sock.read(&mut req_buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&req_buf[..n]);
                let hdr =
                    "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nConnection: close\r\n\r\n";
                let _ = sock.write_all(hdr.as_bytes()).await;

                if req.starts_with("GET /stream1.ts ") {
                    s1.fetch_add(1, Ordering::SeqCst);
                    let burst = make_ts_burst(0x0101, 0x11, 200);
                    for _ in 0..3 {
                        if sock.write_all(&burst).await.is_err() {
                            return;
                        }
                        tokio::time::sleep(Duration::from_millis(30)).await;
                    }
                    // Stall indefinitely until failover drops the socket!
                    tokio::time::sleep(Duration::from_secs(60)).await;
                } else if req.starts_with("GET /stream2.ts ") {
                    s2.fetch_add(1, Ordering::SeqCst);
                    let burst = make_ts_burst(0x0102, 0x22, 200);
                    for _ in 0..200 {
                        if sock.write_all(&burst).await.is_err() {
                            return;
                        }
                        tokio::time::sleep(Duration::from_millis(15)).await;
                    }
                }
            });
        }
    });

    let now = Utc::now().to_rfc3339();
    // Source with max_connections = 1 (strict Semaphore(1) enforcement!) and allow_private_ip = true
    engine
        .db()
        .upsert_livetv_source(&LiveTvSourceRow {
            id: "src-local".into(),
            name: "Local Test Provider".into(),
            kind: "m3u".into(),
            enabled: true,
            priority: 1,
            host_hint: Some("127.0.0.1".into()),
            vault_secret_key: None,
            user_agent: None,
            max_connections: 1,
            allow_private_ip: true,
            refresh_interval_secs: 3600,
            filter_groups_json: "[]".into(),
            max_streams_cap: 1000,
            account_status: Some("active".into()),
            account_expires_at: None,
            upstream_max_conns: Some(1),
            last_sync_at: None,
            last_sync_streams: 2,
            last_error: None,
            sync_vod: true,
            sync_series: true,
            filter_vod_categories_json: "[]".into(),
            filter_series_categories_json: "[]".into(),
            dvr_preempt_live: true,
            default_stream_format: "ts".into(),
            created_at: now.clone(),
            updated_at: now.clone(),
        })
        .await
        .unwrap();

    // Fast-failover stream profile (read_timeout_secs = 2s)
    let prof = LiveTvStreamProfileRow {
        id: "fast-direct".into(),
        name: "Fast Direct".into(),
        kind: "direct_ts".into(),
        output_format: "mpegts".into(),
        audio_codec: "copy".into(),
        hw_accel_override: None,
        ffmpeg_args_json: "[]".into(),
        user_agent_override: None,
        startup_timeout_secs: 3,
        read_timeout_secs: 2,
        allow_redirect_expose: false,
        is_default: false,
        created_at: now.clone(),
        updated_at: now.clone(),
    };
    engine
        .db()
        .upsert_livetv_stream_profile(&prof)
        .await
        .unwrap();

    for (sid, path) in [("st-1", "/stream1.ts"), ("st-2", "/stream2.ts")] {
        let row = LiveTvStreamRow {
            id: sid.into(),
            source_id: "src-local".into(),
            external_id: sid.into(),
            stream_kind: "live".into(),
            name: format!("Stream {sid}"),
            tvg_id: None,
            tvg_name: None,
            tvg_logo_hint: None,
            group_title: Some("News".into()),
            tvg_chno: Some(101.0),
            container_ext: Some("ts".into()),
            url_ciphertext: None,
            url_nonce: None,
            url_display_hint: None,
            codec_hint_json: None,
            catchup_meta_json: None,
            last_seen_at: now.clone(),
            stale: false,
            consecutive_failures: 0,
            cooldown_until: None,
            last_error: None,
        };
        engine
            .db()
            .upsert_livetv_stream_encrypted(engine.vault(), &row, &format!("http://{addr}{path}"))
            .await
            .unwrap();
    }

    let ch = LiveTvChannelRow {
        id: "ch-failover".into(),
        xc_stream_id: Some(101),
        channel_number: Some(101.0),
        name: "Failover News HD".into(),
        slug: "failover-news".into(),
        group_id: None,
        logo_url_hint: None,
        logo_cache_key: None,
        epg_channel_id: None,
        epg_match_mode: "auto".into(),
        dummy_epg_block_mins: 240,
        timeshift_mins: 0,
        stream_profile_id: Some("fast-direct".into()),
        is_hd: true,
        is_favorite: false,
        catchup_mode: None,
        catchup_days: 0,
        catchup_source_template: None,
        enabled: true,
        created_at: now.clone(),
        updated_at: now,
    };
    engine.db().upsert_livetv_channel(&ch).await.unwrap();
    engine
        .db()
        .set_livetv_channel_streams(
            &ch.id,
            &[
                LiveTvChannelStreamRow {
                    channel_id: ch.id.clone(),
                    stream_id: "st-1".into(),
                    priority: 0,
                    enabled: true,
                    profile_override_id: None,
                },
                LiveTvChannelStreamRow {
                    channel_id: ch.id.clone(),
                    stream_id: "st-2".into(),
                    priority: 1,
                    enabled: true,
                    profile_override_id: None,
                },
            ],
        )
        .await
        .unwrap();

    let mut ev_rx = engine.events().subscribe();

    // Connect 2 healthy clients sharing 1 upstream connection (token cap = 2).
    let meta = ClientConnectMeta {
        token_id: Some("tok-fanout".into()),
        client_name: "Plex".into(),
        client_ip: "127.0.0.1".into(),
        protocol: "hdhr".into(),
        max_concurrent_streams: 2,
        is_admin: false,
        requested_session_id: None,
        owner_key: None,
        priority: 0,
    };
    let SubscribeOutcome::Stream(mut fast_client) = engine
        .hub()
        .subscribe_channel(&ch, &prof, meta.clone())
        .await
        .unwrap()
    else {
        panic!("expected stream handle");
    };
    let SubscribeOutcome::Stream(mut slow_client) = engine
        .hub()
        .subscribe_channel(&ch, &prof, meta.clone())
        .await
        .unwrap()
    else {
        panic!("expected stream handle");
    };

    // 3rd connection for same token exceeds max_concurrent_streams=2 -> RateLimited (429)!
    let third = engine.hub().subscribe_channel(&ch, &prof, meta).await;
    assert!(matches!(
        third,
        Err(monarr_core::MonarrError::RateLimited { .. })
    ));

    // Read initial stream1 chunks (tagged 0x11) on fast_client; verify 188-byte alignment & 1 upstream conn.
    let mut saw_stream1 = false;
    let mut saw_stream2 = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline && !saw_stream2 {
        if let Ok(Some(chunk)) =
            tokio::time::timeout(Duration::from_secs(4), fast_client.next_chunk()).await
        {
            assert_eq!(chunk.len() % TS_PACKET_SIZE, 0);
            assert_eq!(chunk[0], TS_SYNC_BYTE);
            for pkt in chunk.as_chunks::<TS_PACKET_SIZE>().0 {
                let pid = (((pkt[1] & 0x1F) as u16) << 8) | (pkt[2] as u16);
                if pid == 0x0100 {
                    if pkt[4] == 0x11 {
                        saw_stream1 = true;
                    } else if pkt[4] == 0x22 {
                        saw_stream2 = true;
                    }
                }
            }
        }
    }

    assert!(
        saw_stream1,
        "client must receive initial stream #1 TS chunks"
    );
    assert!(
        saw_stream2,
        "client must seamlessly receive stream #2 TS chunks after stream #1 stalls"
    );
    // 1-to-N fan-out + Semaphore(1): stream1 dialed ONCE and released before stream2 dialed ONCE!
    assert_eq!(s1_conns.load(Ordering::SeqCst), 1);
    assert_eq!(s2_conns.load(Ordering::SeqCst), 1);

    // Verify LiveTvStreamFailover event was emitted!
    let mut saw_failover_event = false;
    while let Ok(ev) = ev_rx.try_recv() {
        if let MonarrEvent::LiveTvStreamFailover {
            from_stream_id,
            to_stream_id,
            ..
        } = ev
        {
            if from_stream_id == "st-1" && to_stream_id == "st-2" {
                saw_failover_event = true;
            }
        }
    }
    assert!(
        saw_failover_event,
        "LiveTvStreamFailover event must be published"
    );

    // Slow-client eviction test: keep draining fast_client while slow_client stays stalled across
    // >3 ring wraps, then verify slow_client gets evicted cleanly while fast_client keeps streaming!
    for _ in 0..4 {
        let mut drained = 0usize;
        while drained < 20 {
            if let Ok(Some(_)) =
                tokio::time::timeout(Duration::from_millis(200), fast_client.next_chunk()).await
            {
                drained += 1;
            } else {
                break;
            }
        }
        // Trigger slow_client to observe a lag event (each call after >16 chunks observes RecvError::Lagged)
        let _ = tokio::time::timeout(Duration::from_millis(50), slow_client.next_chunk()).await;
    }
    // Drain one more time and verify slow_client is evicted (returns None) while fast_client still receives!
    let mut evicted = false;
    for _ in 0..6 {
        for _ in 0..20 {
            let _ =
                tokio::time::timeout(Duration::from_millis(100), fast_client.next_chunk()).await;
        }
        match tokio::time::timeout(Duration::from_millis(100), slow_client.next_chunk()).await {
            Ok(None) => {
                evicted = true;
                break;
            }
            _ => continue,
        }
    }
    assert!(
        evicted,
        "slow client lagging >3 times in 10s must be evicted"
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(1), fast_client.next_chunk())
            .await
            .ok()
            .flatten()
            .is_some(),
        "fast client must continue streaming unaffected after slow client eviction"
    );

    drop(fast_client);
    drop(slow_client);
    mock_server.abort();
}

#[tokio::test]
async fn hdhr_xc_m3u_security_cidr_adult_filter_and_logos() {
    let dir = tempdir().unwrap();
    let cfg = LiveTvModuleConfig {
        hdhr_allow_lan_unauthenticated: false,
        ..LiveTvModuleConfig::default()
    };
    let engine = build_test_engine(cfg, dir.path());

    // Create normal + adult groups & channels
    let g_news = engine
        .livetv_upsert_group(json!({ "id": "g-news", "name": "News", "is_adult": false }))
        .await
        .unwrap();
    assert_eq!(g_news["group"]["is_adult"], false);
    let _g_adult = engine
        .livetv_upsert_group(json!({ "id": "g-adult", "name": "Adult 18+", "is_adult": true }))
        .await
        .unwrap();

    // Start a tiny local logo server serving one valid PNG and one malicious SVG!
    let logo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let logo_addr = logo_listener.local_addr().unwrap();
    let logo_server = tokio::spawn(async move {
        let png_bytes: &[u8] = &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00];
        let svg_bytes: &[u8] =
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>";
        for _ in 0..8 {
            let Ok((mut sock, _)) = logo_listener.accept().await else {
                break;
            };
            let mut buf = [0u8; 1024];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            if req.starts_with("GET /good.png ") {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    png_bytes.len()
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(png_bytes).await;
            } else {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: image/svg+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    svg_bytes.len()
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(svg_bytes).await;
            }
        }
    });

    // Public-only logo fetch to loopback MUST be blocked by SSRF!
    assert!(
        fetch_and_validate_logo_bytes(
            engine.http(),
            &format!("http://{logo_addr}/good.png"),
            false
        )
        .await
        .is_err(),
        "SSRF must block loopback logo fetch when allow_private=false"
    );
    // SVG logo MUST be rejected even when allow_private=true!
    assert!(
        fetch_and_validate_logo_bytes(engine.http(), &format!("http://{logo_addr}/evil.svg"), true)
            .await
            .is_err(),
        "SVG payload must be rejected by raster magic-byte check"
    );
    assert!(validate_logo_bytes(b"<svg><script>x</script></svg>").is_err());

    // Valid PNG succeeds when allow_private=true
    let (png_data, png_ct) =
        fetch_and_validate_logo_bytes(engine.http(), &format!("http://{logo_addr}/good.png"), true)
            .await
            .unwrap();
    assert_eq!(png_ct, "image/png");
    assert_eq!(&png_data[..4], &[0x89, 0x50, 0x4E, 0x47]);

    // Seed channels (1 normal with Dummy EPG, 1 adult)
    let _ch_news = engine
        .livetv_upsert_channel(json!({
            "id": "ch-news",
            "channel_number": 101,
            "name": "World News HD",
            "group_id": "g-news",
            "epg_match_mode": "dummy",
            "dummy_epg_block_mins": 60,
            "logo_url_hint": format!("http://{logo_addr}/good.png"),
        }))
        .await
        .unwrap();
    let _ch_adult = engine
        .livetv_upsert_channel(json!({
            "id": "ch-adult",
            "channel_number": 901,
            "name": "Adult Late Night",
            "group_id": "g-adult",
            "epg_match_mode": "none",
        }))
        .await
        .unwrap();

    // Create scoped client token restricted to CIDR 10.50.0.0/24 and allow_adult_groups = false
    let cli = engine
        .livetv_upsert_client(json!({
            "name": "Living Room Plex",
            "xc_username": "plexuser",
            "allowed_cidrs": ["10.50.0.0/24"],
            "allow_adult_groups": false,
            "max_concurrent_streams": 2,
        }))
        .await
        .unwrap();
    let raw_token = cli["token_once"].as_str().unwrap().to_string();
    let xc_pass = cli["xc_password_once"].as_str().unwrap().to_string();
    assert!(raw_token.starts_with("ltv_"));

    let app = engine.protocol_router();
    let allowed_ip = SocketAddr::from(([10, 50, 0, 9], 54321));
    let denied_ip = SocketAddr::from(([192, 168, 1, 9], 54321));

    // 1. CIDR allowlist fail-closed: out-of-range IP rejected on HDHR
    let mut req_denied = Request::builder()
        .uri(format!("/hdhr/{raw_token}/discover.json"))
        .body(Body::empty())
        .unwrap();
    req_denied.extensions_mut().insert(ConnectInfo(denied_ip));
    let resp_denied = app.clone().oneshot(req_denied).await.unwrap();
    assert_eq!(resp_denied.status(), StatusCode::UNAUTHORIZED);

    // 2. HDHR discover.json with IPv4-mapped IPv6 Host header normalizes BaseURL to plain IPv4!
    let mut req_disc = Request::builder()
        .uri(format!("/hdhr/{raw_token}/discover.json"))
        .header(header::HOST, "[::ffff:192.168.1.100]:8787")
        .body(Body::empty())
        .unwrap();
    req_disc.extensions_mut().insert(ConnectInfo(allowed_ip));
    let resp_disc = app.clone().oneshot(req_disc).await.unwrap();
    assert_eq!(resp_disc.status(), StatusCode::OK);
    let body_disc = axum::body::to_bytes(resp_disc.into_body(), 1024 * 64)
        .await
        .unwrap();
    let disc_json: Value = serde_json::from_slice(&body_disc).unwrap();
    let dev_id = disc_json["DeviceID"].as_str().unwrap();
    assert_eq!(dev_id.len(), 8);
    assert!(dev_id
        .chars()
        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase()));
    let base_url = disc_json["BaseURL"].as_str().unwrap();
    assert!(base_url.starts_with("http://192.168.1.100:8787/hdhr/"));
    assert!(!base_url.contains("ffff"));

    // 3. HDHR lineup.json hides adult channel (allow_adult_groups = 0)
    let mut req_lineup = Request::builder()
        .uri(format!("/hdhr/{raw_token}/lineup.json"))
        .body(Body::empty())
        .unwrap();
    req_lineup.extensions_mut().insert(ConnectInfo(allowed_ip));
    let resp_lineup = app.clone().oneshot(req_lineup).await.unwrap();
    let lineup: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp_lineup.into_body(), 1024 * 64)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(lineup.as_array().unwrap().len(), 1);
    assert_eq!(lineup[0]["GuideNumber"], "101");

    // 4. HDHR HEAD /auto/v101 returns 200 video/mp2t with ZERO upstream slots!
    let mut req_head = Request::builder()
        .method(Method::HEAD)
        .uri(format!("/hdhr/{raw_token}/auto/v101"))
        .body(Body::empty())
        .unwrap();
    req_head.extensions_mut().insert(ConnectInfo(allowed_ip));
    let resp_head = app.clone().oneshot(req_head).await.unwrap();
    assert_eq!(resp_head.status(), StatusCode::OK);
    assert_eq!(
        resp_head.headers().get(header::CONTENT_TYPE).unwrap(),
        "video/mp2t"
    );
    assert_eq!(
        engine.hub().telemetry_snapshot().await.active_channels,
        0,
        "HEAD must acquire 0 upstream slots"
    );

    // 5. HDHR POST lineup.post returns 200 OK & device.xml contains expected UDN
    let mut req_post = Request::builder()
        .method(Method::POST)
        .uri(format!("/hdhr/{raw_token}/lineup.post"))
        .body(Body::empty())
        .unwrap();
    req_post.extensions_mut().insert(ConnectInfo(allowed_ip));
    let resp_post = app.clone().oneshot(req_post).await.unwrap();
    assert_eq!(resp_post.status(), StatusCode::OK);

    let mut req_xml = Request::builder()
        .uri(format!("/hdhr/{raw_token}/device.xml"))
        .body(Body::empty())
        .unwrap();
    req_xml.extensions_mut().insert(ConnectInfo(allowed_ip));
    let resp_xml = app.clone().oneshot(req_xml).await.unwrap();
    assert_eq!(resp_xml.status(), StatusCode::OK);
    let xml_str = String::from_utf8(
        axum::body::to_bytes(resp_xml.into_body(), 1024 * 64)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(xml_str.contains(&format!("<UDN>uuid:monarr-hdhr-{dev_id}</UDN>")));

    // 6. Unauthenticated LAN /hdhr/discover.json fails closed (401) by default!
    let mut req_lan = Request::builder()
        .uri("/hdhr/discover.json")
        .body(Body::empty())
        .unwrap();
    req_lan
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([192, 168, 1, 50], 1234))));
    let resp_lan = app.clone().oneshot(req_lan).await.unwrap();
    assert_eq!(resp_lan.status(), StatusCode::UNAUTHORIZED);

    // 7. XC Server API: bad password returns HTTP 200 {"user_info":{"auth":0}} + x-monarr-auth-failed: 1!
    let mut req_xc_bad = Request::builder()
        .uri("/xc/player_api.php?username=plexuser&password=wrongpassword")
        .body(Body::empty())
        .unwrap();
    req_xc_bad.extensions_mut().insert(ConnectInfo(allowed_ip));
    let resp_xc_bad = app.clone().oneshot(req_xc_bad).await.unwrap();
    assert_eq!(resp_xc_bad.status(), StatusCode::OK);
    assert_eq!(
        resp_xc_bad
            .headers()
            .get(X_MONARR_AUTH_FAILED_HEADER)
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    let bad_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp_xc_bad.into_body(), 1024 * 64)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(bad_json["user_info"]["auth"], 0);

    // 8. XC Server API: valid login checks exact wire types (int auth, string max_connections/active_cons)
    let mut req_xc_ok = Request::builder()
        .uri(format!(
            "/xc/player_api.php?username=plexuser&password={xc_pass}"
        ))
        .body(Body::empty())
        .unwrap();
    req_xc_ok.extensions_mut().insert(ConnectInfo(allowed_ip));
    let resp_xc_ok = app.clone().oneshot(req_xc_ok).await.unwrap();
    assert_eq!(resp_xc_ok.status(), StatusCode::OK);
    assert!(resp_xc_ok
        .headers()
        .get(X_MONARR_AUTH_FAILED_HEADER)
        .is_none());
    let ok_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp_xc_ok.into_body(), 1024 * 64)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(ok_json["user_info"]["auth"], json!(1));
    assert_eq!(ok_json["user_info"]["max_connections"], json!("2"));
    assert_eq!(ok_json["user_info"]["active_cons"], json!("0"));
    assert!(ok_json["server_info"]["timestamp_now"].is_i64());

    // 9. XC categories & streams omit adult groups; get_short_epg returns base64-encoded title
    let mut req_xc_cats = Request::builder()
        .uri(format!(
            "/xc/player_api.php?username=plexuser&password={xc_pass}&action=get_live_categories"
        ))
        .body(Body::empty())
        .unwrap();
    req_xc_cats.extensions_mut().insert(ConnectInfo(allowed_ip));
    let cats: Value = serde_json::from_slice(
        &axum::body::to_bytes(
            app.clone().oneshot(req_xc_cats).await.unwrap().into_body(),
            1024 * 64,
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(cats.as_array().unwrap().len(), 1);
    assert_eq!(cats[0]["category_name"], "News");
    assert!(cats[0]["category_id"].is_string());

    let mut req_xc_streams = Request::builder()
        .uri(format!(
            "/xc/player_api.php?username=plexuser&password={xc_pass}&action=get_live_streams"
        ))
        .body(Body::empty())
        .unwrap();
    req_xc_streams
        .extensions_mut()
        .insert(ConnectInfo(allowed_ip));
    let xc_streams: Value = serde_json::from_slice(
        &axum::body::to_bytes(
            app.clone()
                .oneshot(req_xc_streams)
                .await
                .unwrap()
                .into_body(),
            1024 * 64,
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(xc_streams.as_array().unwrap().len(), 1);
    let stream_id_int = xc_streams[0]["stream_id"].as_i64().unwrap();

    let mut req_xc_epg = Request::builder()
        .uri(format!(
            "/xc/player_api.php?username=plexuser&password={xc_pass}&action=get_short_epg&stream_id={stream_id_int}"
        ))
        .body(Body::empty())
        .unwrap();
    req_xc_epg.extensions_mut().insert(ConnectInfo(allowed_ip));
    let xc_epg: Value = serde_json::from_slice(
        &axum::body::to_bytes(
            app.clone().oneshot(req_xc_epg).await.unwrap().into_body(),
            1024 * 64,
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let listings = xc_epg["epg_listings"].as_array().unwrap();
    assert!(!listings.is_empty(), "Dummy EPG must generate live blocks");
    let decoded_title = String::from_utf8(
        BASE64_STD
            .decode(listings[0]["title"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(decoded_title, "World News HD");

    // 10. Logo endpoint rejects bad HMAC signature (403)
    let resp_bad_sig = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/livetv/logo/00000000000000000000000000000000/ch-news")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_bad_sig.status(), StatusCode::FORBIDDEN);

    // 11. Jellyfin Live TV router fails closed (401 + x-monarr-auth-failed: 1) unauthenticated
    // and succeeds once X-Emby-Token is presented
    let jf = engine.jellyfin_livetv_router();
    let resp_jf_unauthed = jf
        .clone()
        .oneshot(
            Request::builder()
                .uri("/LiveTv/Channels")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_jf_unauthed.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        resp_jf_unauthed
            .headers()
            .get(X_MONARR_AUTH_FAILED_HEADER)
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );

    let mut req_jf_authed = Request::builder()
        .uri("/LiveTv/Channels")
        .header("x-emby-token", raw_token.as_str())
        .body(Body::empty())
        .unwrap();
    req_jf_authed
        .extensions_mut()
        .insert(ConnectInfo(allowed_ip));
    let resp_jf = jf.clone().oneshot(req_jf_authed).await.unwrap();
    assert_eq!(resp_jf.status(), StatusCode::OK);
    let jf_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp_jf.into_body(), 1024 * 64)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(jf_json["TotalRecordCount"], 1);

    logo_server.abort();
}

#[tokio::test]
async fn legacy_kv_migration_is_idempotent_encrypts_urls_and_preserves_kv_for_rollback() {
    let dir = tempdir().unwrap();
    let engine = build_test_engine(LiveTvModuleConfig::default(), dir.path());

    let secret_pw = "LEGACY_M3U_SUPER_SECRET_777";
    let legacy = vec![LiveChannelSpec {
        id: "leg-1".into(),
        number: 42,
        name: "Classic Cinema".into(),
        source_url: format!("https://iptv.example.com/live/u1/{secret_pw}/42.ts"),
        epg_id: Some("classic.cinema".into()),
    }];
    engine
        .db()
        .set_kv(
            LEGACY_KV_CHANNELS_KEY,
            &serde_json::to_value(&legacy).unwrap(),
        )
        .await
        .unwrap();

    // First run migrates 1 channel
    let count1 = engine.migrate_legacy_kv_channels().await.unwrap();
    assert_eq!(count1, 1);
    assert_eq!(
        engine.db().get_kv(LEGACY_KV_MIGRATED_KEY).await.unwrap(),
        Some(Value::Bool(true))
    );
    // Second run is a strict idempotent no-op
    let count2 = engine.migrate_legacy_kv_channels().await.unwrap();
    assert_eq!(count2, 0);

    // Legacy KV key stays preserved intact for rollback!
    let preserved = engine.db().get_kv(LEGACY_KV_CHANNELS_KEY).await.unwrap();
    assert!(preserved.is_some());

    // Normalized tables populated with Vault-encrypted URL under source "legacy-imported"
    let src = engine
        .db()
        .get_livetv_source(LEGACY_IMPORTED_SOURCE_ID)
        .await
        .unwrap();
    assert!(src.is_some());

    let bound = engine
        .db()
        .list_livetv_channel_bound_streams("leg-1")
        .await
        .unwrap();
    assert_eq!(bound.len(), 1);
    assert!(
        !bound[0]
            .stream
            .url_display_hint
            .as_deref()
            .unwrap_or("")
            .contains(secret_pw),
        "display hint must redact secret"
    );
    let dec = decrypt_livetv_stream_url(
        engine.vault(),
        &bound[0].stream.id,
        bound[0].stream.url_ciphertext.as_deref().unwrap(),
        bound[0].stream.url_nonce.as_deref().unwrap(),
    )
    .unwrap();
    assert!(dec.expose_secret().contains(secret_pw));
}

#[tokio::test]
async fn m3u_parser_curation_rules_plan_hash_and_epg_automatcher_work() {
    // 1. M3U parser strips #EXTVLCOPT / #KODIPROP, parses decimal tvg-chno, enforces group filter & cap.
    let m3u_raw = r#"#EXTM3U
#EXTINF:-1 tvg-id="espn.us" tvg-name="ESPN" tvg-chno="206.1" group-title="Sports" catchup="default" catchup-days="3",US: ESPN HD [VIP]
#EXTVLCOPT:http-user-agent=EvilVlc/1.0
#KODIPROP:inputstream.adaptive.license_key=secret
https://cdn.example.test/live/espn.ts
#EXTINF:-1 tvg-id="bad.scheme" group-title="Sports",Bad Scheme
file:///etc/passwd
#EXTINF:-1 tvg-id="news.uk" group-title="News",BBC News
https://cdn.example.test/live/bbc.ts
"#;
    let only_sports: HashSet<String> = ["sports".to_string()].into_iter().collect();
    let entries = parse_m3u_str(m3u_raw, &only_sports, 10);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].tvg_chno, Some(206.1));
    assert_eq!(entries[0].catchup_days, Some(3));
    assert_eq!(
        entries[0].stream_url,
        "https://cdn.example.test/live/espn.ts"
    );

    // 2. Callsign normalizer + 4-tier EPG auto-matcher (protects manual/dummy/none)
    assert_eq!(normalize_callsign("US: ESPN HD [VIP] EAST"), "espn");

    let dir = tempdir().unwrap();
    let engine = build_test_engine(LiveTvModuleConfig::default(), dir.path());
    let now = Utc::now().to_rfc3339();
    engine
        .db()
        .upsert_livetv_epg_source(&LiveTvEpgSourceRow {
            id: "epg-m".into(),
            name: "Matcher EPG".into(),
            kind: "xmltv_file".into(),
            source_id: None,
            vault_secret_key: None,
            url_hint: None,
            priority: 1,
            refresh_interval_secs: 3600,
            retention_past_hours: 4,
            retention_future_hours: 168,
            ingest_matched_only: false,
            allow_private_ip: false,
            enabled: true,
            etag: None,
            last_modified: None,
            last_sync_at: None,
            last_channel_count: 0,
            last_programme_count: 0,
            last_error: None,
            created_at: now.clone(),
            updated_at: now.clone(),
        })
        .await
        .unwrap();
    engine
        .db()
        .upsert_livetv_epg_channels_batch(&[monarr_db::livetv::LiveTvEpgChannelRow {
            id: "ec-espn".into(),
            epg_source_id: "epg-m".into(),
            xmltv_id: "ESPN.us".into(),
            display_name: "ESPN HD".into(),
            normalized_name: "espn".into(),
            icon_url_hint: None,
        }])
        .await
        .unwrap();

    // Auto channel -> should match Tier 2 (`espn` = 0.92); Manual channel -> MUST be protected!
    engine
        .livetv_upsert_channel(json!({
            "id": "ch-auto",
            "name": "US: ESPN FHD VIP",
            "epg_match_mode": "auto",
        }))
        .await
        .unwrap();
    engine
        .livetv_upsert_channel(json!({
            "id": "ch-manual",
            "name": "US: ESPN FHD",
            "epg_match_mode": "manual",
        }))
        .await
        .unwrap();

    let prev = preview_automatch(engine.db(), None, 0.86).await.unwrap();
    assert_eq!(prev.skipped_protected, 1);
    assert_eq!(prev.matched_count, 1);
    assert_eq!(prev.proposals[0].channel_id, "ch-auto");
    assert_eq!(prev.proposals[0].tier, 2);

    let applied = apply_automatch(engine.db(), None, None, 0.86)
        .await
        .unwrap();
    assert_eq!(applied.applied, 1);
    assert_eq!(applied.skipped_protected, 1);
    assert_eq!(
        engine
            .db()
            .get_livetv_channel("ch-auto")
            .await
            .unwrap()
            .unwrap()
            .epg_channel_id
            .as_deref(),
        Some("ec-espn")
    );
    assert_eq!(
        engine
            .db()
            .get_livetv_channel("ch-manual")
            .await
            .unwrap()
            .unwrap()
            .epg_channel_id,
        None
    );

    // 3. Curation rules deterministic plan_hash dry-run & apply
    engine
        .livetv_upsert_rule(json!({
            "id": "rule-disable",
            "name": "Disable Test",
            "match_name_regex": "ESPN",
            "action_kind": "disable_channel",
        }))
        .await
        .unwrap();
    let plan1 = preview_curation_rules(engine.db(), None).await.unwrap();
    let plan2 = preview_curation_rules(engine.db(), None).await.unwrap();
    assert_eq!(plan1.plan_hash, plan2.plan_hash);
    assert_eq!(plan1.summary.channels_to_disable, 2);

    // Mismatched hash must fail closed!
    assert!(apply_curation_rules(engine.db(), None, Some("deadbeef"))
        .await
        .is_err());

    // Exact plan_hash applies cleanly
    let res = apply_curation_rules(engine.db(), None, Some(&plan1.plan_hash))
        .await
        .unwrap();
    assert_eq!(res.channels_disabled, 2);
}

#[tokio::test]
async fn xtream_client_sync_emits_expiry_alert_and_stores_zero_url_ciphertext() {
    let dir = tempdir().unwrap();
    let engine = build_test_engine(LiveTvModuleConfig::default(), dir.path());

    // Mock Xtream provider expiring in 3 days (triggers LiveTvSourceAlert "account_expiring")
    let exp_in_3d = Utc::now().timestamp() + 3 * 86_400;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        for _ in 0..8 {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let mut buf = [0u8; 2048];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let body = if req.contains("action=get_live_categories") {
                json!([{"category_id": "10", "category_name": "Sports"}]).to_string()
            } else if req.contains("action=get_live_streams") {
                json!([{
                    "num": 1,
                    "name": "Sports Live HD",
                    "stream_id": 5001,
                    "epg_channel_id": "sports.live",
                    "category_id": "10",
                    "tv_archive": 1,
                    "tv_archive_duration": 3
                }])
                .to_string()
            } else if req.contains("action=get_vod_categories") {
                json!([{"category_id": "20", "category_name": "Movies"}]).to_string()
            } else if req.contains("action=get_vod_streams") {
                json!([{
                    "stream_id": 9001,
                    "name": "Action Film",
                    "category_id": "20",
                    "container_extension": "mp4",
                    "tmdb": 12345
                }])
                .to_string()
            } else if req.contains("action=get_series_categories") {
                json!([{"category_id": "30", "category_name": "Drama"}]).to_string()
            } else if req.contains("action=get_series") {
                json!([{
                    "series_id": 7001,
                    "name": "Great Show",
                    "category_id": "30",
                    "tmdb": 67890
                }])
                .to_string()
            } else {
                json!({
                    "user_info": {
                        "auth": 1,
                        "status": "Active",
                        "exp_date": exp_in_3d.to_string(),
                        "max_connections": "3"
                    }
                })
                .to_string()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let mut ev_rx = engine.events().subscribe();
    let created = engine
        .livetv_upsert_source(json!({
            "id": "xc-src-1",
            "name": "Mock XC Provider",
            "kind": "xtream",
            "server_url": format!("http://{addr}"),
            "username": "xc_user_secret",
            "password": "xc_pass_secret_999",
            "allow_private_ip": true,
            "max_connections": 3,
        }))
        .await
        .unwrap();
    assert_eq!(created["source"]["id"], "xc-src-1");

    let summary = engine.livetv_sync_source("xc-src-1").await.unwrap();
    assert_eq!(summary["streams_synced"], 1);
    assert_eq!(summary["vod_synced"], 1);
    assert_eq!(summary["series_synced"], 1);
    assert_eq!(summary["upstream_max_conns"], 3);

    // XC streams MUST keep url_ciphertext = NULL (credentials stay strictly in Vault).
    let page = engine
        .db()
        .list_livetv_streams_page(monarr_db::livetv::LiveTvStreamFilter {
            source_id: Some("xc-src-1".into()),
            stream_kind: Some("live".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(page.total, 1);
    assert!(page.items[0].url_ciphertext.is_none());
    assert!(!page.items[0]
        .url_display_hint
        .as_deref()
        .unwrap_or("")
        .contains("xc_pass_secret_999"));

    // Verify LiveTvSourceAlert ("account_expiring") fired!
    let mut saw_expiry_alert = false;
    while let Ok(ev) = ev_rx.try_recv() {
        if let MonarrEvent::LiveTvSourceAlert { alert_kind, .. } = ev {
            if alert_kind == "account_expiring" {
                saw_expiry_alert = true;
            }
        }
    }
    assert!(
        saw_expiry_alert,
        "XC subscription expiring within 7d must emit LiveTvSourceAlert"
    );

    server.abort();
}

#[tokio::test]
async fn hdhr_lan_unauthed_enforces_direct_lan_and_rejects_proxy_headers_and_hls_escalates() {
    // 1. HLS follower escalates encrypted & fMP4 (.m4s) playlists to ffmpeg_remux.
    let base = url::Url::parse("https://cdn.example.test/live/index.m3u8").unwrap();
    let enc_m3u8 = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4.0,\nseg1.ts\n";
    assert!(matches!(
        monarr_livetv::proxy::hls_follower::parse_media_playlist(&base, enc_m3u8),
        Err(monarr_livetv::proxy::hls_follower::HlsFollowError::EscalationRequired(_))
    ));
    let m4s_m3u8 = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4.0,\nchunk1.m4s\n";
    assert!(matches!(
        monarr_livetv::proxy::hls_follower::parse_media_playlist(&base, m4s_m3u8),
        Err(monarr_livetv::proxy::hls_follower::HlsFollowError::EscalationRequired(_))
    ));

    // 2. Opt-in LAN unauthed HDHR allows direct RFC1918 peer, rejects proxy forwarding headers & public IPs!
    let dir = tempdir().unwrap();
    let cfg = LiveTvModuleConfig {
        hdhr_allow_lan_unauthenticated: true,
        ..LiveTvModuleConfig::default()
    };
    let engine = build_test_engine(cfg, dir.path());
    let app = engine.protocol_router();

    // Direct RFC1918 peer without proxy headers -> 200 OK
    let mut req_lan_ok = Request::builder()
        .uri("/hdhr/discover.json")
        .body(Body::empty())
        .unwrap();
    req_lan_ok
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([192, 168, 1, 25], 4444))));
    let resp_ok = app.clone().oneshot(req_lan_ok).await.unwrap();
    assert_eq!(resp_ok.status(), StatusCode::OK);

    // Same LAN IP WITH X-Forwarded-For header -> fail-closed 401!
    let mut req_proxied = Request::builder()
        .uri("/hdhr/discover.json")
        .header("x-forwarded-for", "192.168.1.25")
        .body(Body::empty())
        .unwrap();
    req_proxied
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([192, 168, 1, 25], 4444))));
    let resp_proxied = app.clone().oneshot(req_proxied).await.unwrap();
    assert_eq!(resp_proxied.status(), StatusCode::UNAUTHORIZED);

    // Public IP -> fail-closed 401!
    let mut req_pub = Request::builder()
        .uri("/hdhr/discover.json")
        .body(Body::empty())
        .unwrap();
    req_pub
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 10], 4444))));
    let resp_pub = app.clone().oneshot(req_pub).await.unwrap();
    assert_eq!(resp_pub.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn cross_branch_ui_web_additive_json_contracts_hold() {
    let dir = tempdir().unwrap();
    let engine = build_test_engine(LiveTvModuleConfig::default(), dir.path());

    // 1. upsert_live_channel accepts Studio UI payload (no legacy id/number/source_url)
    let studio_ch = engine
        .upsert_live_channel(json!({
            "name": "Studio News",
            "channel_number": 55.0,
            "epg_match_mode": "dummy",
            "dummy_epg_block_mins": 60,
            "enabled": true,
        }))
        .await
        .unwrap();
    let ch_id = studio_ch["channel"]["id"].as_str().unwrap().to_string();
    assert_eq!(studio_ch["channel"]["name"], "Studio News");

    // 2. Xtream source accepts `url` without `server_url` and populates Vault `server_url`
    engine
        .livetv_upsert_source(json!({
            "id": "xc-url-alias",
            "name": "XC Alias",
            "kind": "xtream",
            "url": "https://xc.example.test:8080",
            "username": "u1",
            "password": "p1",
        }))
        .await
        .unwrap();
    let loaded = monarr_livetv::ingest::load_source_secret(
        engine.db(),
        engine.vault(),
        "livetv.source.xc-url-alias",
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        loaded.server_url.as_deref(),
        Some("https://xc.example.test:8080")
    );

    // 3. livetv_list_channel_profiles returns both `profiles` and `channel_profiles` with flattened fields
    engine
        .livetv_upsert_channel_profile(json!({ "id": "cp-main", "name": "Main Lineup" }))
        .await
        .unwrap();
    let profs = engine.livetv_list_channel_profiles().await.unwrap();
    assert_eq!(profs["profiles"][0]["id"], "cp-main");
    assert_eq!(profs["profiles"][0]["name"], "Main Lineup");
    assert_eq!(profs["channel_profiles"][0]["profile"]["id"], "cp-main");

    // 4. livetv_epg_guide accepts `start`/`hours` and nests `programmes` on each channel
    let now_ts = Utc::now().timestamp();
    let guide = engine
        .livetv_epg_guide(json!({ "start": now_ts, "hours": 3 }))
        .await
        .unwrap();
    assert_eq!(guide["start_utc"], now_ts);
    let ch_entry = guide["channels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == ch_id)
        .unwrap();
    assert!(
        !ch_entry["programmes"].as_array().unwrap().is_empty(),
        "nested channel programmes array must be populated"
    );
    assert!(guide["programmes"][&ch_id].is_array());

    // 5. livetv_epg_automatch_preview tier counts + apply accepts `matches` w/ `proposed_epg_channel_id`
    let now_s = Utc::now().to_rfc3339();
    engine
        .db()
        .upsert_livetv_epg_source(&LiveTvEpgSourceRow {
            id: "epg-c".into(),
            name: "Contract EPG".into(),
            kind: "xmltv_file".into(),
            source_id: None,
            vault_secret_key: None,
            url_hint: None,
            priority: 1,
            refresh_interval_secs: 3600,
            retention_past_hours: 4,
            retention_future_hours: 168,
            ingest_matched_only: false,
            allow_private_ip: false,
            enabled: true,
            etag: None,
            last_modified: None,
            last_sync_at: None,
            last_channel_count: 0,
            last_programme_count: 0,
            last_error: None,
            created_at: now_s.clone(),
            updated_at: now_s,
        })
        .await
        .unwrap();
    engine
        .db()
        .upsert_livetv_epg_channels_batch(&[monarr_db::livetv::LiveTvEpgChannelRow {
            id: "ec-cnn".into(),
            epg_source_id: "epg-c".into(),
            xmltv_id: "CNN.us".into(),
            display_name: "CNN HD".into(),
            normalized_name: "cnn".into(),
            icon_url_hint: None,
        }])
        .await
        .unwrap();
    let auto_ch = engine
        .livetv_upsert_channel(
            json!({ "id": "ch-cnn", "name": "US: CNN HD", "epg_match_mode": "auto" }),
        )
        .await
        .unwrap();
    assert_eq!(auto_ch["channel"]["id"], "ch-cnn");

    let prev = engine
        .livetv_epg_automatch_preview(json!({}))
        .await
        .unwrap();
    assert_eq!(prev["tier1_count"], 0);
    assert_eq!(prev["tier2_count"], 1);
    assert_eq!(prev["tier3_count"], 0);
    assert_eq!(prev["unmatched_count"], 0);

    let applied = engine
        .livetv_epg_automatch_apply(json!({
            "matches": [{ "channel_id": "ch-cnn", "proposed_epg_channel_id": "ec-cnn" }]
        }))
        .await
        .unwrap();
    assert_eq!(applied["applied"], 1);

    // 6. livetv_upsert_client with explicit `xc_username: null` still generates XC creds + top-level aliases
    let created_cli = engine
        .livetv_upsert_client(json!({
            "name": "UI Client",
            "xc_username": null,
            "allow_xc": true,
        }))
        .await
        .unwrap();
    let cli_id = created_cli["client"]["id"].as_str().unwrap().to_string();
    assert!(created_cli["raw_token"]
        .as_str()
        .unwrap()
        .starts_with("ltv_"));
    assert_eq!(created_cli["raw_token"], created_cli["token_once"]);
    assert!(created_cli["xc_username"]
        .as_str()
        .unwrap()
        .starts_with("u_"));
    assert!(created_cli["raw_xc_password"]
        .as_str()
        .is_some_and(|s| !s.is_empty()));
    assert_eq!(
        created_cli["raw_xc_password"],
        created_cli["xc_password_once"]
    );

    let rotated = engine.livetv_rotate_client(&cli_id).await.unwrap();
    assert_eq!(rotated["raw_token"], rotated["token_once"]);
    assert_eq!(rotated["raw_xc_password"], rotated["xc_password_once"]);
    assert!(rotated["xc_username"].as_str().unwrap().starts_with("u_"));
    assert_ne!(rotated["token_once"], created_cli["token_once"]);
    engine.livetv_revoke_client(&cli_id).await.unwrap();
    assert!(engine.livetv_rotate_client(&cli_id).await.is_err());
    let revoked = engine
        .db()
        .get_livetv_client_token(&cli_id)
        .await
        .unwrap()
        .unwrap();
    assert!(!revoked.enabled && revoked.revoked_at.is_some());
    for constraints in [
        json!({"enabled": false}),
        json!({"expires_at": "2000-01-01T00:00:00Z"}),
        json!({"expires_at": "invalid"}),
    ] {
        let mut input = constraints;
        input["name"] = json!("Inactive player");
        let client = engine.livetv_upsert_client(input).await.unwrap();
        let id = client["client"]["id"].as_str().unwrap();
        assert!(engine.livetv_rotate_client(id).await.is_err());
    }

    // 7. livetv_endpoints_preview exposes top-level `hdhr_url`, `m3u_url`, `xmltv_url`, `xc_url`
    let eps = engine
        .livetv_endpoints_preview(Some(&cli_id), Some("http://192.168.1.10:8787"))
        .await
        .unwrap();
    assert!(eps["hdhr_url"]
        .as_str()
        .unwrap()
        .starts_with("http://192.168.1.10:8787/hdhr/ltv_"));
    assert!(eps["m3u_url"]
        .as_str()
        .unwrap()
        .starts_with("http://192.168.1.10:8787/livetv/m3u/ltv_"));
    assert!(eps["xmltv_url"]
        .as_str()
        .unwrap()
        .starts_with("http://192.168.1.10:8787/livetv/epg/ltv_"));
    assert_eq!(eps["xc_url"], "http://192.168.1.10:8787/xc");

    // 8. livetv_list_sessions includes `sessions` array alongside `channels` and `clients`
    let sess = engine.livetv_list_sessions().await.unwrap();
    assert!(sess["sessions"].is_array());
    assert!(sess["channels"].is_array());
    assert!(sess["clients"].is_array());
}

#[tokio::test]
async fn jellyfin_livetv_auth_tokens_scope_tokenized_stream_and_owner_close() {
    let dir = tempdir().unwrap();
    let engine = build_test_engine(LiveTvModuleConfig::default(), dir.path())
        .with_jellyfin_auth_token("jf-server-secret-token");

    // Seed continuous MPEG-TS mock upstream.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    let upstream_srv = tokio::spawn(async move {
        let mut pat = make_pat_packet(0x0100);
        let pmt = make_ts_packet(0x0100, 0x22);
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\n\r\n")
                    .await;
                let mut pkt = [0xFFu8; TS_PACKET_SIZE];
                pkt[0] = TS_SYNC_BYTE;
                pkt[1] = 0x01;
                pkt[2] = 0x01;
                loop {
                    pat[0] = TS_SYNC_BYTE;
                    if s.write_all(&pat).await.is_err()
                        || s.write_all(&pmt).await.is_err()
                        || s.write_all(&pkt).await.is_err()
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(30)).await;
                }
            });
        }
    });

    let now = Utc::now().to_rfc3339();
    engine
        .db()
        .upsert_livetv_source(&LiveTvSourceRow {
            id: "jf-src".into(),
            name: "JF Src".into(),
            kind: "m3u".into(),
            enabled: true,
            priority: 1,
            host_hint: Some("127.0.0.1".into()),
            vault_secret_key: None,
            user_agent: None,
            max_connections: 2,
            allow_private_ip: true,
            refresh_interval_secs: 3600,
            filter_groups_json: "[]".into(),
            max_streams_cap: 100,
            account_status: None,
            account_expires_at: None,
            upstream_max_conns: None,
            last_sync_at: None,
            last_sync_streams: 0,
            last_error: None,
            sync_vod: true,
            sync_series: true,
            filter_vod_categories_json: "[]".into(),
            filter_series_categories_json: "[]".into(),
            dvr_preempt_live: true,
            default_stream_format: "ts".into(),
            created_at: now.clone(),
            updated_at: now.clone(),
        })
        .await
        .unwrap();
    engine
        .db()
        .upsert_livetv_stream_profile(&LiveTvStreamProfileRow {
            id: "direct".into(),
            name: "Direct".into(),
            kind: "direct_ts".into(),
            output_format: "mpegts".into(),
            audio_codec: "copy".into(),
            hw_accel_override: None,
            ffmpeg_args_json: "[]".into(),
            user_agent_override: None,
            startup_timeout_secs: 5,
            read_timeout_secs: 5,
            allow_redirect_expose: false,
            is_default: false,
            created_at: now.clone(),
            updated_at: now.clone(),
        })
        .await
        .unwrap();

    // Two groups: clean + adult. Two channels: ch-clean (in profile), ch-adult (in adult group).
    let grp_clean = engine
        .livetv_upsert_group(json!({ "id": "grp-clean", "name": "Sports" }))
        .await
        .unwrap();
    let _ = grp_clean;
    let _grp_adult = engine
        .livetv_upsert_group(json!({ "id": "grp-adult", "name": "Adult XXX", "is_adult": true }))
        .await
        .unwrap();

    for (cid, name, gid, num) in [
        ("ch-clean", "Clean Sport", "grp-clean", 10.0),
        ("ch-adult", "Adult Late", "grp-adult", 99.0),
    ] {
        engine
            .db()
            .upsert_livetv_channel(&LiveTvChannelRow {
                id: cid.into(),
                xc_stream_id: Some(num as i64),
                channel_number: Some(num),
                name: name.into(),
                slug: cid.into(),
                group_id: Some(gid.into()),
                logo_url_hint: None,
                logo_cache_key: None,
                epg_channel_id: None,
                epg_match_mode: "auto".into(),
                dummy_epg_block_mins: 60,
                timeshift_mins: 0,
                stream_profile_id: Some("direct".into()),
                is_hd: true,
                is_favorite: false,
                catchup_mode: None,
                catchup_days: 0,
                catchup_source_template: None,
                enabled: true,
                created_at: now.clone(),
                updated_at: now.clone(),
            })
            .await
            .unwrap();
        let st_id = format!("st-{cid}");
        let row = LiveTvStreamRow {
            id: st_id.clone(),
            source_id: "jf-src".into(),
            external_id: cid.into(),
            stream_kind: "live".into(),
            name: name.into(),
            tvg_id: None,
            tvg_name: None,
            tvg_logo_hint: None,
            group_title: None,
            tvg_chno: Some(num),
            container_ext: Some("ts".into()),
            url_ciphertext: None,
            url_nonce: None,
            url_display_hint: None,
            codec_hint_json: None,
            catchup_meta_json: None,
            last_seen_at: now.clone(),
            stale: false,
            consecutive_failures: 0,
            cooldown_until: None,
            last_error: None,
        };
        engine
            .db()
            .upsert_livetv_stream_encrypted(
                engine.vault(),
                &row,
                &format!("http://{upstream_addr}/{cid}.ts"),
            )
            .await
            .unwrap();
        engine
            .db()
            .set_livetv_channel_streams(
                cid,
                &[LiveTvChannelStreamRow {
                    channel_id: cid.into(),
                    stream_id: st_id,
                    priority: 0,
                    enabled: true,
                    profile_override_id: None,
                }],
            )
            .await
            .unwrap();
    }

    let _prof = engine
        .livetv_upsert_channel_profile(json!({
            "id": "prof-clean",
            "name": "Clean Profile",
        }))
        .await
        .unwrap();
    engine
        .livetv_set_channel_profile_items(
            "prof-clean",
            json!({ "items": [{ "channel_id": "ch-clean" }] }),
        )
        .await
        .unwrap();

    let tok_a = engine
        .livetv_upsert_client(json!({
            "name": "JF Client A",
            "profile_id": "prof-clean",
            "allow_adult_groups": false,
            "allow_m3u": true,
        }))
        .await
        .unwrap();
    let raw_a = tok_a["raw_token"].as_str().unwrap().to_string();

    let tok_b = engine
        .livetv_upsert_client(json!({
            "name": "JF Client B",
            "allow_adult_groups": true,
            "allow_m3u": true,
        }))
        .await
        .unwrap();
    let raw_b = tok_b["raw_token"].as_str().unwrap().to_string();

    let app = engine.protocol_router();
    let jf = engine.jellyfin_livetv_router();

    // All /LiveTv/* endpoints reject unauthenticated requests with 401 + x-monarr-auth-failed: 1
    for (method, path, body) in [
        (Method::GET, "/LiveTv/Info", Body::empty()),
        (Method::GET, "/LiveTv/Channels", Body::empty()),
        (Method::GET, "/LiveTv/Programs", Body::empty()),
        (Method::POST, "/LiveTv/Programs", Body::from("{}")),
        (
            Method::POST,
            "/LiveTv/LiveStreams/Open",
            Body::from(r#"{"ItemId":"ch-clean"}"#),
        ),
        (
            Method::POST,
            "/LiveTv/LiveStreams/Close?liveStreamId=jf-12345678",
            Body::empty(),
        ),
    ] {
        let resp = jf
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(body)
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{path} unauthed");
        assert_eq!(
            resp.headers()
                .get(X_MONARR_AUTH_FAILED_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some("1"),
            "{path} must emit x-monarr-auth-failed"
        );
    }

    // All 5 auth methods work for server token & scoped client token:
    for req in [
        Request::builder()
            .uri("/LiveTv/Info")
            .header("x-mediabrowser-token", "jf-server-secret-token")
            .body(Body::empty())
            .unwrap(),
        Request::builder()
            .uri("/LiveTv/Info")
            .header(
                header::AUTHORIZATION,
                format!("MediaBrowser Client=\"JF\", Token=\"{raw_a}\""),
            )
            .body(Body::empty())
            .unwrap(),
        Request::builder()
            .uri("/LiveTv/Info")
            .header(header::AUTHORIZATION, format!("Bearer {raw_a}"))
            .body(Body::empty())
            .unwrap(),
        Request::builder()
            .uri(format!("/LiveTv/Info?api_key={raw_a}"))
            .body(Body::empty())
            .unwrap(),
    ] {
        let resp = jf.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    // Client A scoped to prof-clean only sees ch-clean in Channels & Programs, and gets 404 opening ch-adult
    let resp_ch_a = jf
        .clone()
        .oneshot(
            Request::builder()
                .uri("/LiveTv/Channels")
                .header("x-emby-token", raw_a.as_str())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let ch_a_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp_ch_a.into_body(), 1024 * 64)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(ch_a_json["TotalRecordCount"], 1);
    assert_eq!(ch_a_json["Items"][0]["Id"], "ch-clean");

    let resp_prog_a = jf
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/LiveTv/Programs")
                .header("x-emby-token", raw_a.as_str())
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"ChannelIds":["ch-adult"]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let prog_a_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp_prog_a.into_body(), 1024 * 64)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(prog_a_json["TotalRecordCount"], 0);

    let resp_open_adult = jf
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/LiveTv/LiveStreams/Open")
                .header("x-emby-token", raw_a.as_str())
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"ItemId":"ch-adult"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_open_adult.status(), StatusCode::NOT_FOUND);

    // Client A opens ch-clean -> receives tokenized /livetv/stream/ URL + LiveStreamId
    let resp_open = jf
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/LiveTv/LiveStreams/Open")
                .header("x-emby-token", raw_a.as_str())
                .header("host", "127.0.0.1:8787")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"ItemId":"ch-clean"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_open.status(), StatusCode::OK);
    let open_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp_open.into_body(), 1024 * 64)
            .await
            .unwrap(),
    )
    .unwrap();
    let ls_id = open_json["MediaSource"]["LiveStreamId"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(ls_id.starts_with("jf-"));
    let path_url = open_json["MediaSource"]["Path"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        path_url.contains("/livetv/stream/jfs_"),
        "expected tokenized single-stream URL, got {path_url}"
    );
    assert!(
        !path_url.contains("/hdhr/"),
        "must not emit unauthenticated HDHR URL: {path_url}"
    );
    assert!(path_url.contains(&format!("client_id={ls_id}")));

    // Extract path + query to hit protocol_router directly (without any auth headers)
    let parsed_u = url::Url::parse(&path_url).unwrap();
    let pq = format!(
        "{}?{}",
        parsed_u.path(),
        parsed_u.query().unwrap_or_default()
    );
    let resp_stream = app
        .clone()
        .oneshot(Request::builder().uri(&pq).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp_stream.status(), StatusCode::OK);
    let mut body = resp_stream.into_body().into_data_stream();
    let chunk = tokio::time::timeout(Duration::from_secs(3), futures::StreamExt::next(&mut body))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!chunk.is_empty());

    // Cross-token Close by Client B must fail with 403 Forbidden and keep A streaming
    let resp_close_b = jf
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/LiveTv/LiveStreams/Close?liveStreamId={ls_id}"))
                .header("x-emby-token", raw_b.as_str())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_close_b.status(), StatusCode::FORBIDDEN);
    assert_eq!(engine.hub().telemetry_snapshot().await.active_clients, 1);

    // Owner Close by Client A returns 204 and tears down Client A's active stream handle
    let resp_close_a = jf
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/LiveTv/LiveStreams/Close?liveStreamId={ls_id}"))
                .header("x-emby-token", raw_a.as_str())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_close_a.status(), StatusCode::NO_CONTENT);
    let drained = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match futures::StreamExt::next(&mut body).await {
                Some(Ok(_)) => continue,
                None | Some(Err(_)) => break true,
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(drained, "owner close must cancel active stream");

    // Invalid client_id format rejected with 400 Bad Request
    let resp_bad_cid = app
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/livetv/stream/{raw_a}/ch-clean.ts?client_id=bad!id"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_bad_cid.status(), StatusCode::BAD_REQUEST);

    upstream_srv.abort();
}

#[tokio::test]
async fn hls_segment_enforces_profile_and_adult_acl_zero_oracle_404() {
    let dir = tempdir().unwrap();
    let engine = build_test_engine(LiveTvModuleConfig::default(), dir.path());
    let now = Utc::now().to_rfc3339();

    engine
        .livetv_upsert_group(json!({ "id": "grp-gen", "name": "General" }))
        .await
        .unwrap();
    engine
        .livetv_upsert_group(json!({ "id": "grp-xxx", "name": "Adult", "is_adult": true }))
        .await
        .unwrap();

    let mut _hls_guards = Vec::new();
    for (cid, name, gid) in [
        ("ch-pub", "Public", "grp-gen"),
        ("ch-other", "Other", "grp-gen"),
        ("ch-xxx", "Adult", "grp-xxx"),
    ] {
        engine
            .db()
            .upsert_livetv_channel(&LiveTvChannelRow {
                id: cid.into(),
                xc_stream_id: None,
                channel_number: Some(1.0),
                name: name.into(),
                slug: cid.into(),
                group_id: Some(gid.into()),
                logo_url_hint: None,
                logo_cache_key: None,
                epg_channel_id: None,
                epg_match_mode: "auto".into(),
                dummy_epg_block_mins: 60,
                timeshift_mins: 0,
                stream_profile_id: None,
                is_hd: false,
                is_favorite: false,
                catchup_mode: None,
                catchup_days: 0,
                catchup_source_template: None,
                enabled: true,
                created_at: now.clone(),
                updated_at: now.clone(),
            })
            .await
            .unwrap();
        let hls_dir =
            monarr_livetv::proxy::LiveHlsDir::create_for_profile(dir.path(), cid, "direct")
                .unwrap();
        std::fs::write(
            hls_dir.dir().join("seg0.ts"),
            format!("seg-{cid}").as_bytes(),
        )
        .unwrap();
        _hls_guards.push(hls_dir);
    }

    engine
        .livetv_upsert_channel_profile(json!({
            "id": "prof-only-pub",
            "name": "Only Pub",
        }))
        .await
        .unwrap();
    engine
        .livetv_set_channel_profile_items(
            "prof-only-pub",
            json!({ "items": [{ "channel_id": "ch-pub" }] }),
        )
        .await
        .unwrap();

    let tok_scoped = engine
        .livetv_upsert_client(json!({
            "name": "Scoped",
            "profile_id": "prof-only-pub",
            "allow_adult_groups": false,
            "allow_m3u": true,
        }))
        .await
        .unwrap();
    let tok_adult = engine
        .livetv_upsert_client(json!({
            "name": "AdultOK",
            "allow_adult_groups": true,
            "allow_m3u": true,
        }))
        .await
        .unwrap();
    let raw_scoped = tok_scoped["raw_token"].as_str().unwrap();
    let raw_adult = tok_adult["raw_token"].as_str().unwrap();

    let app = engine.protocol_router();
    let ok_pub = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/livetv/hls/{raw_scoped}/ch-pub/seg0.ts"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_pub.status(), StatusCode::OK);

    for denied_ch in ["ch-other", "ch-xxx", "nonexistent"] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/livetv/hls/{raw_scoped}/{denied_ch}/seg0.ts"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "zero-oracle 404 required for {denied_ch}"
        );
    }

    let ok_adult = app
        .oneshot(
            Request::builder()
                .uri(format!("/livetv/hls/{raw_adult}/ch-xxx/seg0.ts"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_adult.status(), StatusCode::OK);
}

#[tokio::test]
async fn xc_timeshift_validates_params_encodes_and_blocks_origin_mismatch() {
    // Unit checks on expand_catchup_template (no silent Utc::now() fallback!)
    assert!(
        monarr_livetv::protocols::xtream_server::expand_catchup_template(
            "https://origin.example/c?s={start}&d={duration}",
            "not-a-timestamp",
            "30"
        )
        .is_err()
    );
    assert!(
        monarr_livetv::protocols::xtream_server::expand_catchup_template(
            "https://origin.example/c?s={start}&d={duration}",
            "2026-13-01:00-00",
            "30"
        )
        .is_err()
    );
    assert!(
        monarr_livetv::protocols::xtream_server::expand_catchup_template(
            "https://origin.example/c?s={start}&d={duration}",
            "2026-01-02:03-04",
            "1441"
        )
        .is_err()
    );
    let expanded = monarr_livetv::protocols::xtream_server::expand_catchup_template(
        "https://origin.example:8443/c?s={start}&d={duration}&Y={Y}&m={m}&d2={d}",
        "2026-01-02:03-04",
        "45",
    )
    .unwrap();
    assert_eq!(
        expanded,
        "https://origin.example:8443/c?s=2026-01-02%3A03-04&d=45&Y=2026&m=01&d2=02"
    );

    let dir = tempdir().unwrap();
    let engine = build_test_engine(LiveTvModuleConfig::default(), dir.path());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf).await;
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nContent-Length: 7\r\n\r\nCATCHUP")
                    .await;
            });
        }
    });

    let now = Utc::now().to_rfc3339();
    engine
        .db()
        .upsert_livetv_source(&LiveTvSourceRow {
            id: "ts-src".into(),
            name: "TS Src".into(),
            kind: "m3u".into(),
            enabled: true,
            priority: 1,
            host_hint: Some("127.0.0.1".into()),
            vault_secret_key: None,
            user_agent: None,
            max_connections: 2,
            allow_private_ip: true,
            refresh_interval_secs: 3600,
            filter_groups_json: "[]".into(),
            max_streams_cap: 100,
            account_status: None,
            account_expires_at: None,
            upstream_max_conns: None,
            last_sync_at: None,
            last_sync_streams: 0,
            last_error: None,
            sync_vod: true,
            sync_series: true,
            filter_vod_categories_json: "[]".into(),
            filter_series_categories_json: "[]".into(),
            dvr_preempt_live: true,
            default_stream_format: "ts".into(),
            created_at: now.clone(),
            updated_at: now.clone(),
        })
        .await
        .unwrap();

    for (cid, xc_id, tpl) in [
        (
            "ch-ok",
            101,
            format!("http://{addr}/catchup?start={{start}}&dur={{duration}}"),
        ),
        (
            "ch-evil",
            102,
            "http://evil.invalid:9999/catchup?start={start}&dur={duration}".to_string(),
        ),
    ] {
        engine
            .db()
            .upsert_livetv_channel(&LiveTvChannelRow {
                id: cid.into(),
                xc_stream_id: Some(xc_id),
                channel_number: Some(xc_id as f64),
                name: cid.into(),
                slug: cid.into(),
                group_id: None,
                logo_url_hint: None,
                logo_cache_key: None,
                epg_channel_id: None,
                epg_match_mode: "auto".into(),
                dummy_epg_block_mins: 60,
                timeshift_mins: 0,
                stream_profile_id: None,
                is_hd: false,
                is_favorite: false,
                catchup_mode: None,
                catchup_days: 3,
                catchup_source_template: Some(tpl),
                enabled: true,
                created_at: now.clone(),
                updated_at: now.clone(),
            })
            .await
            .unwrap();
        let st_id = format!("st-{cid}");
        let row = LiveTvStreamRow {
            id: st_id.clone(),
            source_id: "ts-src".into(),
            external_id: cid.into(),
            stream_kind: "live".into(),
            name: cid.into(),
            tvg_id: None,
            tvg_name: None,
            tvg_logo_hint: None,
            group_title: None,
            tvg_chno: Some(xc_id as f64),
            container_ext: Some("ts".into()),
            url_ciphertext: None,
            url_nonce: None,
            url_display_hint: None,
            codec_hint_json: None,
            catchup_meta_json: None,
            last_seen_at: now.clone(),
            stale: false,
            consecutive_failures: 0,
            cooldown_until: None,
            last_error: None,
        };
        engine
            .db()
            .upsert_livetv_stream_encrypted(
                engine.vault(),
                &row,
                &format!("http://{addr}/live/{cid}.ts"),
            )
            .await
            .unwrap();
        engine
            .db()
            .set_livetv_channel_streams(
                cid,
                &[LiveTvChannelStreamRow {
                    channel_id: cid.into(),
                    stream_id: st_id,
                    priority: 0,
                    enabled: true,
                    profile_override_id: None,
                }],
            )
            .await
            .unwrap();
    }

    let tok = engine
        .livetv_upsert_client(json!({ "name": "XC Catchup", "allow_xc": true }))
        .await
        .unwrap();
    let user = tok["xc_username"].as_str().unwrap();
    let pass = tok["raw_xc_password"].as_str().unwrap();
    let app = engine.protocol_router();

    for bad_path in [
        format!("/xc/timeshift/{user}/{pass}/0/2026-01-02:03-04/101.ts"),
        format!("/xc/timeshift/{user}/{pass}/1441/2026-01-02:03-04/101.ts"),
        format!("/xc/timeshift/{user}/{pass}/bad/2026-01-02:03-04/101.ts"),
        format!("/xc/timeshift/{user}/{pass}/30/not_a_date/101.ts"),
        format!("/xc/timeshift/{user}/{pass}/30/2026-13-01:00-00/101.ts"),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(&bad_path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{bad_path}");
    }

    let mismatch = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/xc/timeshift/{user}/{pass}/30/2026-01-02:03-04/102.ts"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mismatch.status(), StatusCode::FORBIDDEN);

    let ok_resp = app
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/xc/timeshift/{user}/{pass}/30/2026-01-02:03-04/101.ts"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(ok_resp.into_body(), 1024)
        .await
        .unwrap();
    assert_eq!(&body[..], b"CATCHUP");

    srv.abort();
}

#[tokio::test]
async fn local_m3u_and_xmltv_reject_etc_passwd_and_symlink_escape_but_allow_imports() {
    let dir = tempdir().unwrap();
    let data_dir = dir.path();
    let imports_dir = data_dir.join("imports");
    let outside_dir = dir.path().join("outside_root");
    std::fs::create_dir_all(&imports_dir).unwrap();
    std::fs::create_dir_all(&outside_dir).unwrap();

    let outside_m3u = outside_dir.join("secret.m3u");
    std::fs::write(
        &outside_m3u,
        "#EXTM3U\n#EXTINF:-1,Bad\nhttp://example.com/1.ts\n",
    )
    .unwrap();
    let link_inside = imports_dir.join("escape.m3u");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside_m3u, &link_inside).unwrap();

    let valid_m3u = imports_dir.join("good.m3u");
    std::fs::write(
        &valid_m3u,
        "#EXTM3U\n#EXTINF:-1 tvg-id=\"good.1\",Good Local\nhttps://example.com/good.ts\n",
    )
    .unwrap();
    let valid_xmltv = imports_dir.join("guide.xml");
    std::fs::write(
        &valid_xmltv,
        r#"<?xml version="1.0" encoding="UTF-8"?><tv><channel id="good.1"><display-name>Good Local</display-name></channel></tv>"#,
    )
    .unwrap();

    let engine = build_test_engine(LiveTvModuleConfig::default(), data_dir);

    for bad_path in [
        "/etc/passwd".to_string(),
        "../outside_root/secret.m3u".to_string(),
        outside_m3u.to_string_lossy().to_string(),
        link_inside.to_string_lossy().to_string(),
        "good\0.m3u".to_string(),
    ] {
        assert!(
            monarr_livetv::ingest::validate_contained_local_source_path(&bad_path, data_dir, &[])
                .is_err(),
            "must reject local source path: {bad_path}"
        );
    }

    let ok_path = monarr_livetv::ingest::validate_contained_local_source_path(
        &valid_m3u.to_string_lossy(),
        data_dir,
        &[],
    )
    .unwrap();
    assert_eq!(ok_path, std::fs::canonicalize(&valid_m3u).unwrap());

    // End-to-end M3U source & XMLTV EPG source rejection vs acceptance
    engine
        .livetv_upsert_source(json!({
            "id": "src-bad-local",
            "name": "Bad Local",
            "kind": "m3u",
            "file_path": "/etc/passwd",
        }))
        .await
        .unwrap();
    assert!(engine.livetv_sync_source("src-bad-local").await.is_err());

    engine
        .livetv_upsert_source(json!({
            "id": "src-good-local",
            "name": "Good Local",
            "kind": "m3u",
            "file_path": "good.m3u",
        }))
        .await
        .unwrap();
    let m3u_sum = engine.livetv_sync_source("src-good-local").await.unwrap();
    assert_eq!(m3u_sum["streams_synced"], 1);

    engine
        .livetv_upsert_epg_source(json!({
            "id": "epg-bad-local",
            "name": "Bad EPG",
            "kind": "xmltv_file",
            "file_path": "/etc/passwd",
        }))
        .await
        .unwrap();
    assert!(engine
        .livetv_sync_epg_source("epg-bad-local")
        .await
        .is_err());

    engine
        .livetv_upsert_epg_source(json!({
            "id": "epg-good-local",
            "name": "Good EPG",
            "kind": "xmltv_file",
            "file_path": "guide.xml",
        }))
        .await
        .unwrap();
    let epg_sum = engine
        .livetv_sync_epg_source("epg-good-local")
        .await
        .unwrap();
    assert_eq!(epg_sum["channels_seen"], 1);
}

#[tokio::test]
async fn proxy_xc_vod_finds_item_505_and_enforces_passthrough_guard_and_kick() {
    let dir = tempdir().unwrap();
    let engine = build_test_engine(LiveTvModuleConfig::default(), dir.path());

    // Endless chunked VOD upstream + short VOD #505 upstream
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.contains("/1505.") {
                    let _ = s
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 7\r\n\r\nVOD_505")
                        .await;
                } else {
                    let _ = s
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\n\r\n")
                        .await;
                    loop {
                        if s.write_all(b"CHUNK_DATA").await.is_err() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                }
            });
        }
    });

    engine
        .livetv_upsert_source(json!({
            "id": "vod-src",
            "name": "VOD XC",
            "kind": "xtream",
            "server_url": format!("http://{addr}"),
            "username": "u",
            "password": "p",
            "allow_private_ip": true,
            "max_connections": 1,
        }))
        .await
        .unwrap();

    let now = Utc::now().to_rfc3339();
    let mut rows = Vec::with_capacity(505);
    for i in 1..=505 {
        rows.push(monarr_db::livetv::LiveTvVodMappingRow {
            id: format!("vm-{i:03}"),
            source_id: "vod-src".into(),
            stream_id: None,
            vod_kind: "movie".into(),
            external_id: format!("{}", 1000 + i),
            title: format!("Movie {i}"),
            year: Some(2025),
            tmdb_id: None,
            catalog_item_id: None,
            category_name: Some("Action".into()),
            container_ext: Some("mp4".into()),
            metadata_json: "{}".into(),
            enabled: true,
            created_at: now.clone(),
            updated_at: now.clone(),
        });
    }
    engine
        .db()
        .upsert_livetv_vod_mappings_batch(&rows)
        .await
        .unwrap();

    let tok = engine
        .livetv_upsert_client(json!({
            "name": "VOD Tok",
            "allow_xc": true,
            "allow_vod": true,
            "max_concurrent_streams": 4,
        }))
        .await
        .unwrap();
    let user = tok["xc_username"].as_str().unwrap();
    let pass = tok["raw_xc_password"].as_str().unwrap();
    let app = engine.protocol_router();

    // Item #505 (external_id 1505) is resolved via get_livetv_vod_mapping_by_external_id (not capped at 500)
    let resp_505 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/xc/movie/{user}/{pass}/1505.mp4"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_505.status(), StatusCode::OK);
    let b_505 = axum::body::to_bytes(resp_505.into_body(), 1024)
        .await
        .unwrap();
    assert_eq!(&b_505[..], b"VOD_505");

    // Endless item #1 (external_id 1001) holds provider Semaphore (max_connections = 1) & active_clients entry
    let resp_hold = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/xc/movie/{user}/{pass}/1001.mp4"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_hold.status(), StatusCode::OK);
    let mut hold_body = resp_hold.into_body().into_data_stream();
    let _first = futures::StreamExt::next(&mut hold_body)
        .await
        .unwrap()
        .unwrap();

    let snap = engine.hub().telemetry_snapshot().await;
    assert_eq!(snap.active_clients, 1);
    let pt_sid = snap.clients[0].client_session_id.clone();

    // Second concurrent VOD request must fail with 429 due to provider max_connections=1 semaphore
    let resp_cap = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/xc/movie/{user}/{pass}/1002.mp4"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_cap.status(), StatusCode::TOO_MANY_REQUESTS);

    // Kicking the passthrough session via hub cancels the endless stream
    assert!(engine.hub().kick_client(&pt_sid).await.unwrap());
    let ended = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match futures::StreamExt::next(&mut hold_body).await {
                Some(Ok(_)) => continue,
                None | Some(Err(_)) => break true,
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(ended, "kick_client must terminate passthrough HTTP stream");

    srv.abort();
}

#[tokio::test]
async fn ffmpeg_transcode_hls_disk_bytes_transitions_hub_session_to_streaming() {
    let dir = tempdir().unwrap();
    let fake_ffmpeg = dir.path().join("fake-ffmpeg.sh");
    // POSIX shell built-in segment write + `exec sleep 30` avoids 4 extra external sub-forks
    // (`dirname`/`mkdir`/`sleep 0.15`/`dd`) that can stall past tight deadlines under parallel load.
    std::fs::write(
        &fake_ffmpeg,
        "#!/bin/sh\nfor last in \"$@\"; do :; done\ndir=\"${last%/*}\"\n[ -d \"$dir\" ] || mkdir -p \"$dir\"\nprintf '%4096s' '' > \"$dir/seg000.ts\"\nexec sleep 30\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let cfg = LiveTvModuleConfig {
        ffmpeg_bin: fake_ffmpeg.to_string_lossy().to_string(),
        drain_grace_secs: 1,
        ..Default::default()
    };
    let engine = build_test_engine(cfg, dir.path());

    let now = Utc::now().to_rfc3339();
    engine
        .db()
        .upsert_livetv_source(&LiveTvSourceRow {
            id: "hls-src".into(),
            name: "HLS Src".into(),
            kind: "m3u".into(),
            enabled: true,
            priority: 1,
            host_hint: Some("127.0.0.1".into()),
            vault_secret_key: None,
            user_agent: None,
            max_connections: 1,
            allow_private_ip: true,
            refresh_interval_secs: 3600,
            filter_groups_json: "[]".into(),
            max_streams_cap: 100,
            account_status: None,
            account_expires_at: None,
            upstream_max_conns: None,
            last_sync_at: None,
            last_sync_streams: 0,
            last_error: None,
            sync_vod: true,
            sync_series: true,
            filter_vod_categories_json: "[]".into(),
            filter_series_categories_json: "[]".into(),
            dvr_preempt_live: true,
            default_stream_format: "ts".into(),
            created_at: now.clone(),
            updated_at: now.clone(),
        })
        .await
        .unwrap();

    let prof = LiveTvStreamProfileRow {
        id: "hls-transcode".into(),
        name: "HLS Transcode".into(),
        kind: "ffmpeg_transcode".into(),
        output_format: "hls".into(),
        audio_codec: "aac".into(),
        hw_accel_override: None,
        ffmpeg_args_json: "[]".into(),
        user_agent_override: None,
        startup_timeout_secs: 20,
        read_timeout_secs: 20,
        allow_redirect_expose: false,
        is_default: false,
        created_at: now.clone(),
        updated_at: now.clone(),
    };
    engine
        .db()
        .upsert_livetv_stream_profile(&prof)
        .await
        .unwrap();

    let ch = LiveTvChannelRow {
        id: "ch-hls-test".into(),
        xc_stream_id: None,
        channel_number: Some(50.0),
        name: "HLS Test".into(),
        slug: "hls-test".into(),
        group_id: None,
        logo_url_hint: None,
        logo_cache_key: None,
        epg_channel_id: None,
        epg_match_mode: "auto".into(),
        dummy_epg_block_mins: 60,
        timeshift_mins: 0,
        stream_profile_id: Some("hls-transcode".into()),
        is_hd: false,
        is_favorite: false,
        catchup_mode: None,
        catchup_days: 0,
        catchup_source_template: None,
        enabled: true,
        created_at: now.clone(),
        updated_at: now.clone(),
    };
    engine.db().upsert_livetv_channel(&ch).await.unwrap();
    let stream_row = LiveTvStreamRow {
        id: "st-hls".into(),
        source_id: "hls-src".into(),
        external_id: "st-hls".into(),
        stream_kind: "live".into(),
        name: "HLS".into(),
        tvg_id: None,
        tvg_name: None,
        tvg_logo_hint: None,
        group_title: None,
        tvg_chno: Some(50.0),
        container_ext: None,
        url_ciphertext: None,
        url_nonce: None,
        url_display_hint: None,
        codec_hint_json: None,
        catchup_meta_json: None,
        last_seen_at: now,
        stale: false,
        consecutive_failures: 0,
        cooldown_until: None,
        last_error: None,
    };
    engine
        .db()
        .upsert_livetv_stream_encrypted(
            engine.vault(),
            &stream_row,
            "http://127.0.0.1:9999/live.m3u8",
        )
        .await
        .unwrap();
    engine
        .db()
        .set_livetv_channel_streams(
            &ch.id,
            &[LiveTvChannelStreamRow {
                channel_id: ch.id.clone(),
                stream_id: "st-hls".into(),
                priority: 0,
                enabled: true,
                profile_override_id: None,
            }],
        )
        .await
        .unwrap();

    let SubscribeOutcome::Stream(_handle) = engine
        .hub()
        .subscribe_channel(
            &ch,
            &prof,
            ClientConnectMeta {
                token_id: None,
                client_name: "HLSViewer".into(),
                client_ip: "127.0.0.1".into(),
                protocol: "m3u".into(),
                max_concurrent_streams: 2,
                is_admin: false,
                requested_session_id: None,
                owner_key: None,
                priority: 0,
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected stream handle");
    };

    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut transitioned = false;
    let mut last_snap = Vec::new();
    while tokio::time::Instant::now() < deadline {
        let snap = engine.hub().telemetry_snapshot().await;
        last_snap = snap.channels.clone();
        if let Some(ch_snap) = snap.channels.iter().find(|c| c.channel_id == ch.id) {
            if ch_snap.state == monarr_livetv::proxy::FailoverState::Streaming
                && ch_snap.bytes_total >= 4096
            {
                transitioned = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        transitioned,
        "PumpEvent::HlsDiskBytes must transition HLS channel to Streaming with bytes_total >= 4096; last_snap={last_snap:?}"
    );

    drop(_handle);
    engine.hub().shutdown_all().await;
    let stop_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < stop_deadline {
        if engine.hub().telemetry_snapshot().await.active_channels == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn onboarding_probe_and_curate_enforces_plex_480_cap_and_links_epg() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let app = axum::Router::new()
            .route(
                "/player_api.php",
                axum::routing::get(|axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>| async move {
                    match q.get("action").map(String::as_str) {
                        None => axum::Json(json!({
                            "user_info": {
                                "auth": 1,
                                "status": "Active",
                                "exp_date": "1893456000",
                                "max_connections": "2",
                                "is_trial": "1",
                                "allowed_output_formats": ["ts", "m3u8"]
                            }
                        })).into_response(),
                        Some("get_live_categories") => axum::Json(json!([
                            { "category_id": "10", "category_name": "USA Entertainment" },
                            { "category_id": "20", "category_name": "Adult XXX" }
                        ])).into_response(),
                        Some("get_vod_categories") => axum::Json(json!([
                            { "category_id": "30", "category_name": "Movies" }
                        ])).into_response(),
                        Some("get_series_categories") => axum::Json(json!([
                            { "category_id": "40", "category_name": "Shows" }
                        ])).into_response(),
                        Some("get_live_streams") => {
                            let mut items = Vec::with_capacity(600);
                            for i in 1..=520 {
                                items.push(json!({
                                    "stream_id": i,
                                    "name": format!("USA Channel {i}"),
                                    "category_id": "10",
                                    "epg_channel_id": if i <= 2 { Some("us1.epg") } else { None },
                                    "num": i
                                }));
                            }
                            for i in 521..=550 {
                                items.push(json!({
                                    "stream_id": i,
                                    "name": format!("Adult Ch {i}"),
                                    "category_id": "20",
                                    "num": i
                                }));
                            }
                            axum::Json(Value::Array(items)).into_response()
                        }
                        Some("get_vod_streams") => axum::Json(json!([
                            { "stream_id": 7001, "name": "Test VOD Movie (2024)", "category_id": "30", "container_extension": "mp4" }
                        ])).into_response(),
                        Some("get_series") => axum::Json(json!([
                            { "series_id": 8001, "name": "Test Series (2025)", "category_id": "40" }
                        ])).into_response(),
                        _ => axum::Json(json!([])).into_response(),
                    }
                }),
            )
            .route(
                "/xmltv.php",
                axum::routing::get(|| async {
                    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<tv>
  <channel id="us1.epg"><display-name>USA Channel 1</display-name></channel>
  <programme start="20260101000000 +0000" stop="20280101000000 +0000" channel="us1.epg">
    <title>Mock News Live</title>
  </programme>
</tv>"#;
                    ([(header::CONTENT_TYPE, "application/xml")], xml)
                }),
            );
        let _ = axum::serve(listener, app).await;
    });

    use axum::response::IntoResponse;
    let dir = tempdir().unwrap();
    let engine = build_test_engine(LiveTvModuleConfig::default(), dir.path());
    let base = format!("http://{addr}");

    let probe = engine
        .livetv_probe_source(json!({
            "kind": "xtream",
            "server_url": base,
            "username": "u1",
            "password": "p1",
            "allow_private_ip": true
        }))
        .await
        .unwrap();
    assert_eq!(probe["total_live_streams"], 550);
    assert_eq!(probe["account"]["upstream_max_conns"], 2);
    assert_eq!(probe["live_categories"].as_array().unwrap().len(), 2);

    let onboarded = engine
        .livetv_onboard_source(json!({
            "name": "Mock Provider",
            "kind": "xtream",
            "server_url": base,
            "username": "u1",
            "password": "p1",
            "allow_private_ip": true,
            "selected_live_categories": ["USA Entertainment"],
            "create_plex_profile": true,
            "max_channels_cap": 480,
            "auto_create_epg": true,
            "sync_epg_now": true,
            "sync_vod": false,
            "sync_series": false
        }))
        .await
        .unwrap();

    assert_eq!(onboarded["channels_curated"], 480);
    assert_eq!(onboarded["channels_skipped_by_cap"], 40);
    assert_eq!(onboarded["plex_limit_warning"], false);
    assert!(onboarded["client"]["token_once"]
        .as_str()
        .unwrap()
        .starts_with("ltv_"));
    assert!(onboarded["epg_source_id"].as_str().is_some());
    assert_eq!(
        onboarded["epg_sync"]["programmes_upserted"]
            .as_u64()
            .unwrap(),
        1
    );

    // Ensure no URL credentials were persisted to streams table.
    let page = engine
        .db()
        .list_livetv_streams_page(Default::default())
        .await
        .unwrap();
    assert!(page.items.iter().all(|s| s.url_ciphertext.is_none()));

    srv.abort();
}

#[tokio::test]
async fn web_player_auth_fail_closed_watch_tickets_and_vod_download() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let app = axum::Router::new()
            .route(
                "/player_api.php",
                axum::routing::get(|| async {
                    axum::Json(json!({
                        "info": { "name": "Space Show" },
                        "seasons": [],
                        "episodes": [
                            { "id": 901, "episode_num": "1", "title": "Launch Day", "container_extension": "mp4" },
                            { "id": "902", "season_number": "2", "episode_number": 3 },
                            [{ "id": 903, "season": 3, "episode_num": 5 }]
                        ]
                    }))
                }),
            )
            .route(
                "/movie/u1/p1/501.mp4",
                axum::routing::get(|| async {
                    ([(header::CONTENT_TYPE, "video/mp4")], b"MP4DATA123".as_slice())
                }),
            )
            .route(
                "/series/u1/p1/901.mp4",
                axum::routing::get(|| async {
                    ([(header::CONTENT_TYPE, "video/mp4")], b"EPSDATA456".as_slice())
                }),
            );
        let _ = axum::serve(listener, app).await;
    });

    let dir = tempdir().unwrap();
    let engine = build_test_engine(LiveTvModuleConfig::default(), dir.path());
    let now = Utc::now().to_rfc3339();
    engine
        .db()
        .upsert_livetv_source(&LiveTvSourceRow {
            id: "xc-vod-src".into(),
            name: "XC".into(),
            kind: "xtream".into(),
            enabled: true,
            priority: 1,
            host_hint: Some("127.0.0.1".into()),
            vault_secret_key: Some("livetv.source.xc-vod-src".into()),
            user_agent: None,
            max_connections: 2,
            allow_private_ip: true,
            refresh_interval_secs: 3600,
            filter_groups_json: "[]".into(),
            max_streams_cap: 100,
            account_status: None,
            account_expires_at: None,
            upstream_max_conns: None,
            last_sync_at: None,
            last_sync_streams: 0,
            last_error: None,
            sync_vod: true,
            sync_series: true,
            filter_vod_categories_json: "[]".into(),
            filter_series_categories_json: "[]".into(),
            dvr_preempt_live: true,
            default_stream_format: "ts".into(),
            created_at: now.clone(),
            updated_at: now.clone(),
        })
        .await
        .unwrap();
    monarr_livetv::ingest::store_source_secret(
        engine.db(),
        engine.vault(),
        "xc-vod-src",
        "XC",
        &monarr_livetv::ingest::SourceSecretPayload {
            url: None,
            file_path: None,
            server_url: Some(format!("http://{addr}")),
            username: Some("u1".into()),
            password: Some("p1".into()),
            headers: Default::default(),
        },
    )
    .await
    .unwrap();
    engine
        .db()
        .upsert_livetv_channel(&LiveTvChannelRow {
            id: "ch-watch".into(),
            xc_stream_id: Some(1),
            channel_number: Some(1.0),
            name: "Watch 1".into(),
            slug: "ch-watch".into(),
            group_id: None,
            logo_url_hint: None,
            logo_cache_key: None,
            epg_channel_id: None,
            epg_match_mode: "auto".into(),
            dummy_epg_block_mins: 60,
            timeshift_mins: 0,
            stream_profile_id: Some("direct".into()),
            is_hd: true,
            is_favorite: false,
            catchup_mode: None,
            catchup_days: 0,
            catchup_source_template: None,
            enabled: true,
            created_at: now.clone(),
            updated_at: now.clone(),
        })
        .await
        .unwrap();
    engine
        .db()
        .upsert_livetv_vod_mappings_batch(&[
            monarr_db::livetv::LiveTvVodMappingRow {
                id: "vod-m-1".into(),
                source_id: "xc-vod-src".into(),
                stream_id: None,
                vod_kind: "movie".into(),
                external_id: "501".into(),
                title: "Orbit Film".into(),
                year: Some(2024),
                tmdb_id: None,
                catalog_item_id: None,
                category_name: Some("Sci-Fi".into()),
                container_ext: Some("mp4".into()),
                metadata_json: "{}".into(),
                enabled: true,
                created_at: now.clone(),
                updated_at: now.clone(),
            },
            monarr_db::livetv::LiveTvVodMappingRow {
                id: "vod-s-1".into(),
                source_id: "xc-vod-src".into(),
                stream_id: None,
                vod_kind: "series".into(),
                external_id: "601".into(),
                title: "Space Show".into(),
                year: Some(2025),
                tmdb_id: None,
                catalog_item_id: None,
                category_name: Some("Drama".into()),
                container_ext: None,
                metadata_json: "{}".into(),
                enabled: true,
                created_at: now.clone(),
                updated_at: now,
            },
        ])
        .await
        .unwrap();

    let router = engine.admin_stream_router("x-monarr-sess", "nonce-secret");

    // 1. Unauthenticated -> 401
    let r_unauth = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::HEAD)
                .uri("/api/v1/livetv/channels/ch-watch/watch")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

    // 2. Wrong scope ticket -> 401
    let ch_ticket = engine
        .livetv_mint_watch_ticket(json!({ "scope": "channel", "id": "ch-watch" }))
        .await
        .unwrap();
    let wt_ch = ch_ticket["wt"].as_str().unwrap();
    let r_wrong_scope = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::HEAD)
                .uri(format!("/api/v1/livetv/vod/vod-m-1/watch?wt={wt_ch}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_wrong_scope.status(), StatusCode::UNAUTHORIZED);

    // 3. Valid watch ticket HEAD on channel + internal header HEAD on VOD -> 200
    let r_ch_ok = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::HEAD)
                .uri(format!("/api/v1/livetv/channels/ch-watch/watch?wt={wt_ch}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_ch_ok.status(), StatusCode::OK);

    // 4. Download VOD movie via watch ticket streams attachment bytes
    let dl_ticket = engine
        .livetv_mint_watch_ticket(json!({ "scope": "vod_download", "id": "vod-m-1" }))
        .await
        .unwrap();
    let wt_dl = dl_ticket["wt"].as_str().unwrap();
    let r_dl = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/livetv/vod/vod-m-1/download?wt={wt_dl}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_dl.status(), StatusCode::OK);
    let cd = r_dl
        .headers()
        .get(header::CONTENT_DISPOSITION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        cd.contains("attachment; filename=\"Orbit Film.mp4\""),
        "cd={cd}"
    );
    let body = axum::body::to_bytes(r_dl.into_body(), 1024).await.unwrap();
    assert_eq!(&body[..], b"MP4DATA123");

    // 5. Lazy series episodes lookup + download
    let sinfo = engine.livetv_vod_series_info("vod-s-1").await.unwrap();
    assert_eq!(sinfo["episodes"]["1"][0]["id"], "901");
    assert_eq!(sinfo["episodes"]["1"][0]["episode_num"], 1);
    assert_eq!(sinfo["episodes"]["2"][0]["episode_num"], 3);
    assert_eq!(sinfo["episodes"]["3"][0]["id"], "903");

    let r_ep = router
        .oneshot(
            Request::builder()
                .uri("/api/v1/livetv/vod/vod-s-1/download?episode_id=901")
                .header("x-monarr-sess", "nonce-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_ep.status(), StatusCode::OK);
    let ep_body = axum::body::to_bytes(r_ep.into_body(), 1024).await.unwrap();
    assert_eq!(&ep_body[..], b"EPSDATA456");

    srv.abort();
}

#[tokio::test]
async fn dvr_scheduling_preempts_non_dvr_viewer_remuxes_and_enforces_root_delete_guard() {
    dvr_capture_and_recovery(None).await;
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "needs FFmpeg with libx264, AAC and ffprobe on PATH"]
async fn real_ffmpeg_dvr_capture_remux_and_recovery() {
    let ts = std::process::Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=24",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "4",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-bf",
            "0",
            "-g",
            "24",
            "-c:a",
            "aac",
            "-f",
            "mpegts",
            "pipe:1",
        ])
        .output()
        .unwrap();
    assert!(
        ts.status.success(),
        "{}",
        String::from_utf8_lossy(&ts.stderr)
    );
    assert!(ts.stdout.len() > TS_PACKET_SIZE && ts.stdout.len().is_multiple_of(TS_PACKET_SIZE));
    dvr_capture_and_recovery(Some(ts.stdout)).await;
}

async fn dvr_capture_and_recovery(fixture: Option<Vec<u8>>) {
    let real = fixture.is_some();
    let required_bytes = fixture.as_ref().map_or(1, |ts| ts.len() as u64);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let block = fixture.unwrap_or_else(|| {
            let mut pat = make_pat_packet(0x0100);
            pat[0] = TS_SYNC_BYTE;
            let data_pkt = make_ts_packet(0x0101, 0x33);
            let mut block = Vec::with_capacity(TS_PACKET_SIZE * 4);
            block.extend_from_slice(&pat);
            for _ in 0..3 {
                block.extend_from_slice(&data_pkt);
            }
            block
        });
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let mut payload = block.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                let _ = sock.read(&mut buf).await;
                let hdr =
                    "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nConnection: close\r\n\r\n";
                if sock.write_all(hdr.as_bytes()).await.is_err() {
                    return;
                }
                loop {
                    if sock.write_all(&payload).await.is_err() {
                        break;
                    }
                    if real && payload.len() as u64 == required_bytes {
                        // Keep the transport active and flush the last media packets
                        // through the framer without repeating any timestamps.
                        payload = make_ts_packet(0x1fff, 0xff).repeat(4);
                    }
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
            });
        }
    });

    let dir = tempdir().unwrap();
    let remux_tool = dir.path().join("remux-ffmpeg.sh");
    std::fs::write(
        &remux_tool,
        if real {
            "#!/bin/sh\nexec ffmpeg \"$@\"\n"
        } else {
        "#!/bin/sh\nin=\"\"\nout=\"\"\nprev=\"\"\nfor a in \"$@\"; do\n  if [ \"$prev\" = \"-i\" ]; then in=\"$a\"; fi\n  prev=\"$a\"\n  out=\"$a\"\ndone\ncp \"$in\" \"$out\"\n"
        },
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&remux_tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let cfg = LiveTvModuleConfig {
        ffmpeg_bin: remux_tool.to_string_lossy().to_string(),
        drain_grace_secs: 5,
        dvr_preempt_live_viewers: true,
        ..Default::default()
    };
    let movie_root = dir.path().join("movies");
    let tv_root = dir.path().join("tv");
    let staging = dir.path().join("staging");
    let engine =
        build_test_engine(cfg, dir.path()).with_media_roots(movie_root, tv_root.clone(), staging);
    let mut ev_rx = engine.events().subscribe();

    let now = Utc::now().to_rfc3339();
    engine
        .db()
        .upsert_livetv_source(&LiveTvSourceRow {
            id: "dvr-src".into(),
            name: "DVR Src".into(),
            kind: "m3u".into(),
            enabled: true,
            priority: 1,
            host_hint: Some("127.0.0.1".into()),
            vault_secret_key: None,
            user_agent: None,
            max_connections: 1,
            allow_private_ip: true,
            refresh_interval_secs: 3600,
            filter_groups_json: "[]".into(),
            max_streams_cap: 100,
            account_status: None,
            account_expires_at: None,
            upstream_max_conns: None,
            last_sync_at: None,
            last_sync_streams: 0,
            last_error: None,
            sync_vod: false,
            sync_series: false,
            filter_vod_categories_json: "[]".into(),
            filter_series_categories_json: "[]".into(),
            dvr_preempt_live: true,
            default_stream_format: "ts".into(),
            created_at: now.clone(),
            updated_at: now.clone(),
        })
        .await
        .unwrap();
    let ch = LiveTvChannelRow {
        id: "ch-dvr".into(),
        xc_stream_id: None,
        channel_number: Some(5.0),
        name: "DVR News".into(),
        slug: "ch-dvr".into(),
        group_id: None,
        logo_url_hint: None,
        logo_cache_key: None,
        epg_channel_id: None,
        epg_match_mode: "auto".into(),
        dummy_epg_block_mins: 60,
        timeshift_mins: 0,
        stream_profile_id: Some("direct".into()),
        is_hd: true,
        is_favorite: false,
        catchup_mode: None,
        catchup_days: 0,
        catchup_source_template: None,
        enabled: true,
        created_at: now.clone(),
        updated_at: now.clone(),
    };
    engine.db().upsert_livetv_channel(&ch).await.unwrap();
    let stream_row = LiveTvStreamRow {
        id: "st-dvr".into(),
        source_id: "dvr-src".into(),
        external_id: "5".into(),
        stream_kind: "live".into(),
        name: "DVR News TS".into(),
        group_title: None,
        tvg_id: None,
        tvg_name: None,
        tvg_logo_hint: None,
        tvg_chno: Some(5.0),
        container_ext: Some("ts".into()),
        url_ciphertext: None,
        url_nonce: None,
        url_display_hint: None,
        codec_hint_json: None,
        catchup_meta_json: None,
        last_seen_at: now.clone(),
        stale: false,
        consecutive_failures: 0,
        cooldown_until: None,
        last_error: None,
    };
    engine
        .db()
        .upsert_livetv_stream_encrypted(
            engine.vault(),
            &stream_row,
            &format!("http://{addr}/live.ts"),
        )
        .await
        .unwrap();
    engine
        .db()
        .set_livetv_channel_streams(
            &ch.id,
            &[LiveTvChannelStreamRow {
                channel_id: ch.id.clone(),
                stream_id: "st-dvr".into(),
                priority: 0,
                enabled: true,
                profile_override_id: None,
            }],
        )
        .await
        .unwrap();

    let ch_live = LiveTvChannelRow {
        id: "ch-live".into(),
        xc_stream_id: None,
        channel_number: Some(6.0),
        name: "Live Competing".into(),
        slug: "ch-live".into(),
        group_id: None,
        logo_url_hint: None,
        logo_cache_key: None,
        epg_channel_id: None,
        epg_match_mode: "none".into(),
        dummy_epg_block_mins: 60,
        timeshift_mins: 0,
        stream_profile_id: Some("direct".into()),
        is_hd: true,
        is_favorite: false,
        catchup_mode: None,
        catchup_days: 0,
        catchup_source_template: None,
        enabled: true,
        created_at: now.clone(),
        updated_at: now.clone(),
    };
    engine.db().upsert_livetv_channel(&ch_live).await.unwrap();
    let stream_live = LiveTvStreamRow {
        id: "st-live".into(),
        source_id: "dvr-src".into(),
        external_id: "6".into(),
        stream_kind: "live".into(),
        name: "Live Competing TS".into(),
        group_title: None,
        tvg_id: None,
        tvg_name: None,
        tvg_logo_hint: None,
        tvg_chno: Some(6.0),
        container_ext: Some("ts".into()),
        url_ciphertext: None,
        url_nonce: None,
        url_display_hint: None,
        codec_hint_json: None,
        catchup_meta_json: None,
        last_seen_at: now,
        stale: false,
        consecutive_failures: 0,
        cooldown_until: None,
        last_error: None,
    };
    engine
        .db()
        .upsert_livetv_stream_encrypted(
            engine.vault(),
            &stream_live,
            &format!("http://{addr}/viewer.ts"),
        )
        .await
        .unwrap();
    engine
        .db()
        .set_livetv_channel_streams(
            &ch_live.id,
            &[LiveTvChannelStreamRow {
                channel_id: ch_live.id.clone(),
                stream_id: "st-live".into(),
                priority: 0,
                enabled: true,
                profile_override_id: None,
            }],
        )
        .await
        .unwrap();

    // Viewer holds the only provider slot on dvr-src (priority 0) via another channel.
    let prof = engine
        .db()
        .get_livetv_stream_profile("direct")
        .await
        .unwrap()
        .unwrap();
    let SubscribeOutcome::Stream(mut viewer) = engine
        .hub()
        .subscribe_channel(
            &ch_live,
            &prof,
            ClientConnectMeta {
                token_id: None,
                client_name: "LowPrioViewer".into(),
                client_ip: "127.0.0.1".into(),
                protocol: "hdhr".into(),
                max_concurrent_streams: 2,
                is_admin: false,
                requested_session_id: None,
                owner_key: None,
                priority: 0,
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected stream");
    };
    assert!(viewer.next_chunk().await.is_some());

    // Schedule immediate DVR recording -> must preempt viewer & record.
    let sched = engine
        .livetv_dvr_schedule_recording(json!({
            "channel_id": "ch-dvr",
            "title": "Evening Bulletin",
            "record_now": true,
            "duration_mins": 5
        }))
        .await
        .unwrap();
    let rec_id = sched["id"].as_str().unwrap().to_string();

    // Viewer stream closes due to preemption!
    let kicked = tokio::time::timeout(Duration::from_secs(3), async {
        while viewer.next_chunk().await.is_some() {}
        true
    })
    .await
    .unwrap_or(false);
    assert!(kicked, "DVR must preempt priority-0 viewer immediately");
    drop(viewer);

    // Wait for actual captured bytes before stopping, including on a busy host.
    let capture = dir.path().join(format!("staging/dvr/{rec_id}.ts"));
    tokio::time::timeout(Duration::from_secs(5), async {
        while !capture.metadata().is_ok_and(|m| m.len() >= required_bytes) {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("DVR did not capture the fixture");
    engine.livetv_dvr_stop_recording(&rec_id).await.unwrap();

    let completed_path = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ev_rx.recv().await {
                Ok(MonarrEvent::LiveTvDvrCompleted {
                    recording_id,
                    output_path,
                    ..
                }) if recording_id == rec_id => {
                    return output_path;
                }
                Ok(_) => {}
                Err(e) => panic!("event rx err: {e}"),
            }
        }
    })
    .await
    .expect("LiveTvDvrCompleted event timed out");

    let out_pb = std::path::PathBuf::from(&completed_path);
    assert!(out_pb.starts_with(tv_root.join("DVR")));
    assert!(out_pb.exists() && std::fs::metadata(&out_pb).unwrap().len() > 0);

    if real {
        let probe = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_name:format=duration,format_name",
                "-of",
                "json",
            ])
            .arg(&out_pb)
            .output()
            .unwrap();
        assert!(probe.status.success());
        let report: Value = serde_json::from_slice(&probe.stdout).unwrap();
        eprintln!("DVR remux result {report}");
        assert_eq!(report["streams"][0]["codec_name"], "h264");
        assert_eq!(report["streams"][1]["codec_name"], "aac");
        assert!(!report["format"]["format_name"]
            .as_str()
            .unwrap()
            .contains("mpegts"));
        let duration: f64 = report["format"]["duration"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((duration - 4.0).abs() < 0.5);
        assert!(std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-xerror", "-i"])
            .arg(&out_pb)
            .args(["-f", "null", "-"])
            .status()
            .unwrap()
            .success());
    }

    let files = engine.db().list_media_files(None).await.unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, out_pb);
    let done = engine
        .db()
        .get_livetv_dvr_recording(&rec_id)
        .await
        .unwrap()
        .unwrap();
    assert!(done.temp_ts_path.is_none());
    assert!(!dir.path().join(format!("staging/dvr/{rec_id}.ts")).exists());

    // Fail-closed canonical delete check: tampered output_path outside configured roots must fail.
    let outside_file = dir.path().join("outside-secret.txt");
    std::fs::write(&outside_file, b"keep").unwrap();
    engine
        .db()
        .update_livetv_dvr_recording_progress(
            &rec_id,
            "completed",
            None,
            Some(outside_file.to_string_lossy().into_owned()),
            4,
            None,
        )
        .await
        .unwrap();
    let del_err = engine.livetv_dvr_delete_recording(&rec_id, true).await;
    assert!(del_err.is_err());
    assert!(outside_file.exists(), "outside file must never be deleted");
    engine
        .db()
        .upsert_livetv_dvr_recording(&done)
        .await
        .unwrap();
    // A path inside an allowed library is still unsafe if its inode changed.
    let retained = out_pb.with_extension("retained");
    std::fs::rename(&out_pb, &retained).unwrap();
    let replacement = vec![b'X'; files[0].size_bytes as usize];
    std::fs::write(&out_pb, &replacement).unwrap();
    assert!(engine
        .livetv_dvr_delete_recording(&rec_id, true)
        .await
        .is_err());
    assert_eq!(std::fs::read(&out_pb).unwrap(), replacement);
    assert!(engine
        .db()
        .get_livetv_dvr_recording(&rec_id)
        .await
        .unwrap()
        .is_some());
    std::fs::remove_file(&out_pb).unwrap();
    std::fs::rename(&retained, &out_pb).unwrap();
    engine
        .livetv_dvr_delete_recording(&rec_id, true)
        .await
        .unwrap();
    assert!(!out_pb.exists());
    assert!(engine.db().list_media_files(None).await.unwrap().is_empty());

    // A failed remux must leave the original TS and its recovery path intact.
    std::fs::remove_file(&remux_tool).unwrap();
    let scheduled = engine
        .livetv_dvr_schedule_recording(json!({
            "channel_id": "ch-dvr",
            "title": "Unremuxed",
            "record_now": true,
            "duration_mins": 5
        }))
        .await
        .unwrap();
    let failed_id = scheduled["id"].as_str().unwrap();
    let capture = dir.path().join(format!("staging/dvr/{failed_id}.ts"));
    tokio::time::timeout(Duration::from_secs(4), async {
        while !std::fs::metadata(&capture).is_ok_and(|meta| meta.len() > 0) {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("second recording captured TS bytes");
    engine.livetv_dvr_stop_recording(failed_id).await.unwrap();
    let mut failed = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let row = engine
                .db()
                .get_livetv_dvr_recording(failed_id)
                .await
                .unwrap()
                .unwrap();
            if row.status == "failed" {
                break row;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("missing ffmpeg should fail the recording");
    assert_eq!(failed.temp_ts_path.as_deref(), capture.to_str());
    assert!(failed.bytes_written > 0);
    let bytes = std::fs::read(&capture).unwrap();
    assert_eq!(failed.bytes_written as usize, bytes.len());

    // Simulate a crash mid-remux, then a restart with shutdown already requested.
    failed.status = "remuxing".into();
    engine
        .db()
        .upsert_livetv_dvr_recording(&failed)
        .await
        .unwrap();
    let unrelated = capture.with_file_name("unrelated.mp4");
    std::fs::write(&unrelated, b"keep").unwrap();
    let shutdown = tokio_util::sync::CancellationToken::new();
    shutdown.cancel();
    monarr_core::Module::run(&engine, shutdown).await.unwrap();
    let recovered = engine
        .db()
        .get_livetv_dvr_recording(failed_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovered.status, "failed");
    assert_eq!(recovered.temp_ts_path, failed.temp_ts_path);
    assert_eq!(std::fs::read(&capture).unwrap(), bytes);
    assert!(unrelated.exists());
    assert!(engine
        .livetv_dvr_delete_recording(failed_id, true)
        .await
        .is_err());
    assert_eq!(std::fs::read(&capture).unwrap(), bytes);
    engine
        .livetv_dvr_delete_recording(failed_id, false)
        .await
        .unwrap();
    assert!(capture.exists());

    engine.hub().shutdown_all().await;
    srv.abort();
}

#[tokio::test]
async fn vod_filtered_catalog_and_sequential_queue_download() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let app = axum::Router::new().route(
            "/movie/u1/p1/777.mp4",
            axum::routing::get(|| async {
                (
                    [
                        (header::CONTENT_TYPE, "video/mp4"),
                        (header::CONTENT_LENGTH, "11"),
                    ],
                    b"MOVIEBYTES!".as_slice(),
                )
            }),
        );
        let _ = axum::serve(listener, app).await;
    });

    let dir = tempdir().unwrap();
    let movie_root = dir.path().join("movies");
    let tv_root = dir.path().join("tv");
    let staging = dir.path().join("staging");
    let engine = build_test_engine(LiveTvModuleConfig::default(), dir.path()).with_media_roots(
        movie_root.clone(),
        tv_root,
        staging,
    );
    let mut ev_rx = engine.events().subscribe();

    let now = Utc::now().to_rfc3339();
    engine
        .db()
        .upsert_livetv_source(&LiveTvSourceRow {
            id: "xc-q".into(),
            name: "XC Queue".into(),
            kind: "xtream".into(),
            enabled: true,
            priority: 1,
            host_hint: Some("127.0.0.1".into()),
            vault_secret_key: Some("livetv.source.xc-q".into()),
            user_agent: None,
            max_connections: 1,
            allow_private_ip: true,
            refresh_interval_secs: 3600,
            filter_groups_json: "[]".into(),
            max_streams_cap: 100,
            account_status: None,
            account_expires_at: None,
            upstream_max_conns: None,
            last_sync_at: None,
            last_sync_streams: 0,
            last_error: None,
            sync_vod: true,
            sync_series: true,
            filter_vod_categories_json: "[]".into(),
            filter_series_categories_json: "[]".into(),
            dvr_preempt_live: true,
            default_stream_format: "ts".into(),
            created_at: now.clone(),
            updated_at: now.clone(),
        })
        .await
        .unwrap();
    monarr_livetv::ingest::store_source_secret(
        engine.db(),
        engine.vault(),
        "xc-q",
        "XC Queue",
        &monarr_livetv::ingest::SourceSecretPayload {
            url: None,
            file_path: None,
            server_url: Some(format!("http://{addr}")),
            username: Some("u1".into()),
            password: Some("p1".into()),
            headers: Default::default(),
        },
    )
    .await
    .unwrap();
    engine
        .db()
        .upsert_livetv_vod_mappings_batch(&[
            monarr_db::livetv::LiveTvVodMappingRow {
                id: "vod-q-1".into(),
                source_id: "xc-q".into(),
                stream_id: None,
                vod_kind: "movie".into(),
                external_id: "777".into(),
                title: "Deep Horizon".into(),
                year: Some(2023),
                tmdb_id: None,
                catalog_item_id: None,
                category_name: Some("Action".into()),
                container_ext: Some("mp4".into()),
                metadata_json: "{}".into(),
                enabled: true,
                created_at: now.clone(),
                updated_at: now.clone(),
            },
            monarr_db::livetv::LiveTvVodMappingRow {
                id: "vod-q-2".into(),
                source_id: "xc-q".into(),
                stream_id: None,
                vod_kind: "movie".into(),
                external_id: "778".into(),
                title: "Comedy Special".into(),
                year: Some(2022),
                tmdb_id: None,
                catalog_item_id: None,
                category_name: Some("Comedy".into()),
                container_ext: Some("mp4".into()),
                metadata_json: "{}".into(),
                enabled: true,
                created_at: now.clone(),
                updated_at: now,
            },
        ])
        .await
        .unwrap();

    let cats = engine
        .livetv_vod_categories(json!({ "vod_kind": "movie" }))
        .await
        .unwrap();
    assert_eq!(cats["items"].as_array().unwrap().len(), 2);

    let filtered = engine
        .livetv_vod_mappings(
            json!({ "vod_kind": "movie", "category_name": "Action", "search": "Horizon" }),
        )
        .await
        .unwrap();
    assert_eq!(filtered["total"], 1);
    assert_eq!(filtered["items"][0]["id"], "vod-q-1");

    let dl = engine
        .livetv_vod_queue_download(json!({ "vod_id": "vod-q-1" }))
        .await
        .unwrap();
    let dl_id = dl["id"].as_str().unwrap().to_string();

    let dl_out = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ev_rx.recv().await {
                Ok(MonarrEvent::LiveTvVodDownloaded {
                    download_id,
                    output_path,
                    ..
                }) if download_id == dl_id => {
                    return output_path;
                }
                Ok(_) => {}
                Err(e) => panic!("ev err: {e}"),
            }
        }
    })
    .await
    .expect("LiveTvVodDownloaded timed out");

    let dest = std::path::PathBuf::from(&dl_out);
    assert!(dest.starts_with(&movie_root));
    assert_eq!(std::fs::read(&dest).unwrap(), b"MOVIEBYTES!");
    let files = engine.db().list_media_files(None).await.unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, dest);
    assert_eq!(files[0].size_bytes, 11);
    engine
        .livetv_vod_delete_download(&dl_id, true)
        .await
        .unwrap();
    assert!(!dest.exists());
    assert!(engine.db().list_media_files(None).await.unwrap().is_empty());

    // A blocked destination leaves the complete download and its occupant intact.
    let parent = dest.parent().unwrap();
    std::fs::remove_dir(parent).unwrap();
    std::fs::write(parent, b"other").unwrap();
    let failed = engine
        .livetv_vod_queue_download(json!({ "vod_id": "vod-q-1" }))
        .await
        .unwrap();
    let failed_id = failed["id"].as_str().unwrap();
    let row = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let row = engine
                .db()
                .get_livetv_vod_download(failed_id)
                .await
                .unwrap()
                .unwrap();
            if row.status == "failed" {
                break row;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("blocked VOD publication did not fail");
    let part = dir.path().join(format!("staging/vod/{failed_id}.part"));
    assert!(row.error_msg.unwrap().contains("publication failed"));
    assert_eq!(std::fs::read(&part).unwrap(), b"MOVIEBYTES!");
    for delete_file in [true, false] {
        assert!(matches!(
            engine
                .livetv_vod_delete_download(failed_id, delete_file)
                .await,
            Err(monarr_core::MonarrError::Policy(_))
        ));
        assert!(engine
            .db()
            .get_livetv_vod_download(failed_id)
            .await
            .unwrap()
            .is_some());
        assert_eq!(std::fs::read(&part).unwrap(), b"MOVIEBYTES!");
    }
    assert_eq!(std::fs::read(parent).unwrap(), b"other");

    srv.abort();
    // Once the destination is available, retry recovers those bytes offline.
    std::fs::remove_file(parent).unwrap();
    let recovered = engine
        .livetv_vod_queue_download(json!({ "vod_id": "vod-q-1" }))
        .await
        .unwrap();
    assert_eq!(recovered["id"], failed_id);
    assert_eq!(recovered["status"], "completed");
    assert_eq!(std::fs::read(&dest).unwrap(), b"MOVIEBYTES!");
    assert!(!part.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn p15e_playout_guide_stream_parity_across_protocols_restart_dst_source_loss_and_real_ffmpeg()
{
    use monarr_core::{CatalogItem, MediaKind};
    use monarr_db::MediaFileEntry;
    use monarr_livetv::playout::{
        PlayoutPublishRequest, PlayoutSlotOrder, PlayoutSourceItem, PlayoutTimezone,
        TimezoneTransition,
    };
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().unwrap();
    let media_dir = dir.path().join("media");
    std::fs::create_dir_all(&media_dir).unwrap();
    let primary_path = media_dir.join("secret_primary_show.mkv");
    let filler_path = media_dir.join("approved_filler.mkv");

    let has_real_ffmpeg = std::process::Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success())
        && std::process::Command::new("ffprobe")
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success());

    let ffmpeg_bin = if has_real_ffmpeg {
        let gen = |out: &std::path::Path, freq: u32, secs: u32| {
            let st = std::process::Command::new("ffmpeg")
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("testsrc=size=160x90:rate=25:duration={secs}"),
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("sine=frequency={freq}:sample_rate=44100:duration={secs}"),
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-pix_fmt",
                    "yuv420p",
                    "-c:a",
                    "aac",
                    "-f",
                    "matroska",
                ])
                .arg(out)
                .status()
                .unwrap();
            assert!(st.success(), "ffmpeg synthetic fixture failed");
        };
        gen(&primary_path, 220, 6);
        gen(&filler_path, 440, 4);
        "ffmpeg".to_string()
    } else {
        // Fallback deterministic TS test double verifying `-i /dev/fd/0`.
        let mut ts_primary = vec![0u8; 188 * 2];
        ts_primary[0] = TS_SYNC_BYTE;
        ts_primary[188] = TS_SYNC_BYTE;
        ts_primary[4..11].copy_from_slice(b"PRIMARY");
        std::fs::write(&primary_path, &ts_primary).unwrap();

        let mut ts_filler = vec![0u8; 188 * 2];
        ts_filler[0] = TS_SYNC_BYTE;
        ts_filler[188] = TS_SYNC_BYTE;
        ts_filler[4..10].copy_from_slice(b"FILLER");
        std::fs::write(&filler_path, &ts_filler).unwrap();

        let script = dir.path().join("fake-ffmpeg.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nin=''\nprev=''\nfor a in \"$@\"; do\n  if [ \"$prev\" = '-i' ]; then in=\"$a\"; fi\n  prev=\"$a\"\ndone\n[ \"$in\" = '/dev/fd/0' ] || exit 4\ncat \"$in\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script.to_string_lossy().to_string()
    };

    let cfg = LiveTvModuleConfig {
        ffmpeg_bin,
        allowed_local_roots: vec![media_dir.clone()],
        ..Default::default()
    };
    let engine = build_test_engine(cfg.clone(), dir.path()).with_media_roots(
        media_dir.clone(),
        media_dir.clone(),
        dir.path().join("staging"),
    );

    let now_ts = Utc::now().timestamp();
    let now_rfc = Utc::now().to_rfc3339();
    engine
        .db()
        .upsert_livetv_source(&LiveTvSourceRow {
            id: "src-virt-p15e".into(),
            name: "Monarr Playout".into(),
            kind: "monarr_virtual".into(),
            enabled: true,
            priority: 1,
            host_hint: None,
            vault_secret_key: None,
            user_agent: None,
            max_connections: 4,
            allow_private_ip: false,
            refresh_interval_secs: 3600,
            filter_groups_json: "[]".into(),
            max_streams_cap: 100,
            account_status: None,
            account_expires_at: None,
            upstream_max_conns: None,
            last_sync_at: None,
            last_sync_streams: 0,
            last_error: None,
            sync_vod: false,
            sync_series: false,
            filter_vod_categories_json: "[]".into(),
            filter_series_categories_json: "[]".into(),
            dvr_preempt_live: false,
            default_stream_format: "ts".into(),
            created_at: now_rfc.clone(),
            updated_at: now_rfc.clone(),
        })
        .await
        .unwrap();

    engine
        .livetv_upsert_channel(json!({
            "id": "ch-p15e",
            "channel_number": 55,
            "name": "Playout Cinema 55",
            "epg_match_mode": "none",
        }))
        .await
        .unwrap();
    let ch_row = engine
        .db()
        .get_livetv_channel("ch-p15e")
        .await
        .unwrap()
        .unwrap();
    let xc_stream_id = ch_row
        .xc_stream_id
        .expect("channel should get xc_stream_id");

    let register = |id: &str, title: &str, p: &std::path::Path| {
        let item = CatalogItem {
            id: format!("cat-{id}"),
            kind: MediaKind::Movie,
            title: title.into(),
            year: Some(2026),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: media_dir.clone(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let mut mf =
            MediaFileEntry::discovered(&item.id, p.to_path_buf(), &std::fs::metadata(p).unwrap());
        mf.id = id.into();
        (item, mf)
    };
    let (c_prim, f_prim) = register("mf-p15e-prim", "P15E Feature Broadcast", &primary_path);
    let (c_fill, f_fill) = register("mf-p15e-fill", "Public Approved Filler", &filler_path);
    engine
        .db()
        .register_discovered_media(&[c_prim, c_fill], vec![f_prim.clone(), f_fill.clone()])
        .await
        .unwrap();

    // Include an explicit DST transition just before now so DST offset formatting is active cleanly.
    let anchor_utc = now_ts - 2;
    let dst_tz = PlayoutTimezone {
        name: "America/New_York".into(),
        standard_offset_secs: -18_000,
        dst_offset_secs: Some(-14_400),
        transitions: vec![TimezoneTransition {
            at_utc: anchor_utc - 60,
            offset_secs: -14_400,
        }],
    };
    let pub_v1 = engine
        .publish_playout_revision(PlayoutPublishRequest {
            channel_id: "ch-p15e".into(),
            source_id: "src-virt-p15e".into(),
            expected_revision: Some(0),
            anchor_utc,
            published_at_utc: anchor_utc,
            timezone: dst_tz,
            order: PlayoutSlotOrder::Ordered,
            items: vec![PlayoutSourceItem {
                media_file_id: f_prim.id.clone(),
                duration_secs: 120,
                is_filler: false,
            }],
            approved_filler_ids: vec![f_fill.id.clone()],
            loop_schedule: true,
        })
        .await
        .unwrap();
    assert_eq!(pub_v1.active.revision, 1);

    // Stale expected_revision MUST be rejected fail-closed.
    assert!(engine
        .publish_playout_revision(PlayoutPublishRequest {
            channel_id: "ch-p15e".into(),
            source_id: "src-virt-p15e".into(),
            expected_revision: Some(0),
            anchor_utc: anchor_utc + 1000,
            published_at_utc: anchor_utc + 1,
            timezone: PlayoutTimezone::utc(),
            order: PlayoutSlotOrder::Ordered,
            items: vec![PlayoutSourceItem {
                media_file_id: f_prim.id.clone(),
                duration_secs: 60,
                is_filler: false,
            }],
            approved_filler_ids: vec![],
            loop_schedule: true,
        })
        .await
        .is_err());

    let cli = engine
        .livetv_upsert_client(json!({
            "name": "Playout Parity Client",
            "xc_username": "p15euser",
            "allowed_cidrs": ["127.0.0.1/32"],
            "allow_adult_groups": false,
            "max_concurrent_streams": 4,
        }))
        .await
        .unwrap();
    let tok = cli["token_once"].as_str().unwrap().to_string();
    let xc_pass = cli["xc_password_once"].as_str().unwrap().to_string();

    // Restart engine from disk and verify guide + ALL protocol endpoints share revision 1.
    drop(engine);
    let reopened = build_test_engine(cfg.clone(), dir.path()).with_media_roots(
        media_dir.clone(),
        media_dir.clone(),
        dir.path().join("staging"),
    );
    let local_peer = SocketAddr::from(([127, 0, 0, 1], 55555));

    let epg_guide = reopened
        .livetv_epg_guide(json!({
            "start_utc": anchor_utc,
            "end_utc": anchor_utc + 120,
            "channel_ids": ["ch-p15e"],
        }))
        .await
        .unwrap();
    assert_eq!(epg_guide["playout_revisions"]["ch-p15e"], 1);
    assert_eq!(
        epg_guide["programmes"]["ch-p15e"][0]["title"],
        "P15E Feature Broadcast"
    );

    let epg_now = reopened
        .livetv_epg_now(json!({ "at_utc": now_ts }))
        .await
        .unwrap();
    assert_eq!(epg_now["playout_revisions"]["ch-p15e"], 1);
    assert_eq!(
        epg_now["items"][0]["now"]["title"],
        "P15E Feature Broadcast"
    );

    let app = reopened.protocol_router();
    let jf = reopened.jellyfin_livetv_router();
    let web = reopened.admin_stream_router("x-monarr-sess", "nonce-p15e");

    // XMLTV + Jellyfin Programs + Xtream short EPG all carry the same published playout title & DST tag.
    let mut xml_req = Request::builder()
        .uri(format!("/livetv/epg/{tok}.xml"))
        .body(Body::empty())
        .unwrap();
    xml_req.extensions_mut().insert(ConnectInfo(local_peer));
    let xml_resp = app.clone().oneshot(xml_req).await.unwrap();
    assert_eq!(xml_resp.status(), StatusCode::OK);
    let xml_str = String::from_utf8(
        axum::body::to_bytes(xml_resp.into_body(), 2 * 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(xml_str.contains("P15E Feature Broadcast"));
    assert!(xml_str.contains("-04:00"));

    let mut jf_prog_req = Request::builder()
        .uri("/LiveTv/Programs")
        .header("x-emby-token", tok.as_str())
        .body(Body::empty())
        .unwrap();
    jf_prog_req.extensions_mut().insert(ConnectInfo(local_peer));
    let jf_prog_resp = jf.clone().oneshot(jf_prog_req).await.unwrap();
    assert_eq!(jf_prog_resp.status(), StatusCode::OK);
    let jf_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(jf_prog_resp.into_body(), 128 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(jf_json["Items"][0]["Name"], "P15E Feature Broadcast");

    let mut xc_epg_req = Request::builder()
        .uri(format!(
            "/xc/player_api.php?username=p15euser&password={xc_pass}&action=get_short_epg&stream_id={xc_stream_id}"
        ))
        .body(Body::empty())
        .unwrap();
    xc_epg_req.extensions_mut().insert(ConnectInfo(local_peer));
    let xc_epg_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(
            app.clone().oneshot(xc_epg_req).await.unwrap().into_body(),
            64 * 1024,
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let xc_title = String::from_utf8(
        BASE64_STD
            .decode(xc_epg_json["epg_listings"][0]["title"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(xc_title, "P15E Feature Broadcast");

    // HEAD checks on M3U, HDHR, XC, and WebPlayer all expose identical playout revision 1.
    for uri in [
        format!("/livetv/stream/{tok}/ch-p15e.ts"),
        format!("/hdhr/{tok}/auto/55"),
        format!("/xc/live/p15euser/{xc_pass}/{xc_stream_id}.ts"),
    ] {
        let mut head_req = Request::builder()
            .method(Method::HEAD)
            .uri(&uri)
            .body(Body::empty())
            .unwrap();
        head_req.extensions_mut().insert(ConnectInfo(local_peer));
        let head_resp = app.clone().oneshot(head_req).await.unwrap();
        assert_eq!(head_resp.status(), StatusCode::OK, "{uri}");
        assert_eq!(
            head_resp
                .headers()
                .get("x-monarr-playout-revision")
                .and_then(|v| v.to_str().ok()),
            Some("1"),
            "{uri}"
        );
    }

    let web_head = web
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::HEAD)
                .uri("/api/v1/livetv/channels/ch-p15e/watch?mode=remux")
                .header("x-monarr-sess", "nonce-p15e")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(web_head.status(), StatusCode::OK);
    assert_eq!(
        web_head
            .headers()
            .get("x-monarr-playout-revision")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );

    // Live GET /livetv/stream/... delivers valid MPEG-TS packets from verified FD at offset >= 0.
    let mut live_req = Request::builder()
        .method(Method::GET)
        .uri(format!("/livetv/stream/{tok}/ch-p15e.ts"))
        .body(Body::empty())
        .unwrap();
    live_req.extensions_mut().insert(ConnectInfo(local_peer));
    let live_resp = app.clone().oneshot(live_req).await.unwrap();
    assert_eq!(live_resp.status(), StatusCode::OK);
    assert_eq!(
        live_resp
            .headers()
            .get("x-monarr-playout-revision")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    let mut body = live_resp.into_body();
    let mut collected = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    use axum::body::HttpBody;
    while collected.len() < 4096 && tokio::time::Instant::now() < deadline {
        let next = tokio::time::timeout(
            Duration::from_secs(4),
            std::future::poll_fn(|cx| std::pin::Pin::new(&mut body).poll_frame(cx)),
        )
        .await;
        match next {
            Ok(Some(Ok(frame))) => {
                if let Ok(data) = frame.into_data() {
                    collected.extend_from_slice(&data);
                    if !has_real_ffmpeg && collected.len() >= 188 {
                        break;
                    }
                }
            }
            _ => break,
        }
    }
    drop(body);
    assert!(
        !collected.is_empty() && collected[0] == TS_SYNC_BYTE,
        "expected valid MPEG-TS stream beginning with 0x47 sync byte, got {} bytes",
        collected.len()
    );
    if has_real_ffmpeg {
        let probe_ts = dir.path().join("playout_probe.ts");
        std::fs::write(&probe_ts, &collected).unwrap();
        let probe_out = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type",
                "-of",
                "json",
            ])
            .arg(&probe_ts)
            .output()
            .unwrap();
        assert!(
            probe_out.status.success(),
            "ffprobe failed on streamed playout TS: {}",
            String::from_utf8_lossy(&probe_out.stderr)
        );
    }

    // Source loss #1 (remove primary): falls back to ApprovedFiller ("Station Intermission"), conceals primary title.
    std::fs::remove_file(&primary_path).unwrap();
    let filler_now = reopened
        .livetv_epg_now(json!({ "at_utc": Utc::now().timestamp() }))
        .await
        .unwrap();
    assert_eq!(
        filler_now["items"][0]["now"]["title"],
        "Station Intermission"
    );
    let mut filler_head = Request::builder()
        .method(Method::HEAD)
        .uri(format!("/livetv/stream/{tok}/ch-p15e.ts"))
        .body(Body::empty())
        .unwrap();
    filler_head.extensions_mut().insert(ConnectInfo(local_peer));
    assert_eq!(
        app.clone().oneshot(filler_head).await.unwrap().status(),
        StatusCode::OK
    );

    // Source loss #2 (also remove filler): Held state conceals metadata ("Off Air") and fails closed (503).
    std::fs::remove_file(&filler_path).unwrap();
    let held_now = reopened
        .livetv_epg_now(json!({ "at_utc": Utc::now().timestamp() }))
        .await
        .unwrap();
    let held_title = held_now["items"][0]["now"]["title"].as_str().unwrap();
    assert_eq!(held_title, "Off Air");
    assert!(!serde_json::to_string(&held_now)
        .unwrap()
        .contains("secret_primary_show"));

    for uri in [
        format!("/livetv/stream/{tok}/ch-p15e.ts"),
        format!("/hdhr/{tok}/auto/55"),
        format!("/xc/live/p15euser/{xc_pass}/{xc_stream_id}.ts"),
    ] {
        let mut held_req = Request::builder()
            .method(Method::GET)
            .uri(&uri)
            .body(Body::empty())
            .unwrap();
        held_req.extensions_mut().insert(ConnectInfo(local_peer));
        let held_resp = app.clone().oneshot(held_req).await.unwrap();
        assert_eq!(held_resp.status(), StatusCode::SERVICE_UNAVAILABLE, "{uri}");
        let body_txt = String::from_utf8(
            axum::body::to_bytes(held_resp.into_body(), 4096)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(!body_txt.contains("P15E Feature Broadcast"));
        assert!(!body_txt.contains("secret_primary_show"));
    }
    let held_web = web
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/livetv/channels/ch-p15e/watch?mode=remux")
                .header("x-monarr-sess", "nonce-p15e")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(held_web.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn studio_create_retries_conflicts_and_client_validation() {
    let dir = tempdir().unwrap();
    let engine = build_test_engine(LiveTvModuleConfig::default(), dir.path());
    let channel = json!({"id":"ch-retry","name":"Local TV","channel_number":81});
    let rule = json!({"id":"dvrr-retry","name":"News","title_regex":"local.*news"});
    let (a, b, c, d) = tokio::join!(
        engine.upsert_live_channel(channel.clone()),
        engine.upsert_live_channel(channel),
        engine.livetv_dvr_upsert_rule(rule.clone()),
        engine.livetv_dvr_upsert_rule(rule)
    );
    assert_eq!(
        a.unwrap()["channel"]["xc_stream_id"],
        b.unwrap()["channel"]["xc_stream_id"]
    );
    assert_eq!(c.unwrap()["id"], d.unwrap()["id"]);
    assert_eq!(
        engine.livetv_dvr_list_rules().await.unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    for (kind, title) in [("group", "Sports"), ("profile", "Home")] {
        for (idx, val) in [title.to_owned(), title.to_lowercase()]
            .into_iter()
            .enumerate()
        {
            let req = json!({"name":val});
            let res = if kind == "group" {
                engine.livetv_upsert_group(req).await
            } else {
                engine.livetv_upsert_channel_profile(req).await
            };
            if idx == 0 {
                res.unwrap();
            } else {
                let msg = res.unwrap_err().to_string();
                assert!(
                    msg.contains("already exists") && !msg.contains("UNIQUE"),
                    "{msg}"
                );
            }
        }
    }
    for bad in [
        json!(["bad"]),
        json!(["::1", "127.0.0.1/33"]),
        json!(["::/129"]),
        json!([""]),
        json!(false),
    ] {
        assert!(engine
            .livetv_upsert_client(json!({"name":"Test","allowed_cidrs":bad}))
            .await
            .is_err());
    }
    assert!(engine
        .livetv_upsert_client(json!({"name":"Test","allowed_cidrs_json":"garbage"}))
        .await
        .is_err());
    assert_eq!(
        engine.livetv_list_clients().await.unwrap()["clients"],
        json!([])
    );
    for good in [
        json!([]),
        json!(["127.0.0.1", "10.0.0.0/8", "::1", "2001:db8::/32"]),
    ] {
        engine
            .livetv_upsert_client(json!({"name":"Test","allowed_cidrs":good}))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn logo_signed_path_enriched_on_channels_guide_and_epg_now() {
    let dir = tempdir().unwrap();
    let engine = build_test_engine(LiveTvModuleConfig::default(), dir.path());
    engine
        .livetv_upsert_channel(json!({
            "id": "ch-with-logo",
            "name": "Logo News",
            "channel_number": 10,
            "enabled": true,
            "logo_url_hint": "https://cdn.example.invalid/logo.png",
        }))
        .await
        .unwrap();
    engine
        .livetv_upsert_channel(json!({
            "id": "ch-no-logo",
            "name": "Plain TV",
            "channel_number": 11,
            "enabled": true,
        }))
        .await
        .unwrap();

    let is_valid_signed = |val: &str, ch_id: &str| {
        let rest = val
            .strip_prefix("/livetv/logo/")
            .and_then(|s| s.strip_suffix(&format!("/{ch_id}")));
        rest.is_some_and(|sig| sig.len() == 32 && sig.bytes().all(|b| b.is_ascii_hexdigit()))
    };

    let page = engine.livetv_list_channels_page(json!({})).await.unwrap();
    let items = page["items"].as_array().unwrap();
    let with_logo = items.iter().find(|c| c["id"] == "ch-with-logo").unwrap();
    let no_logo = items.iter().find(|c| c["id"] == "ch-no-logo").unwrap();
    assert!(is_valid_signed(
        with_logo["logo_signed_path"].as_str().unwrap(),
        "ch-with-logo"
    ));
    assert!(no_logo["logo_signed_path"].is_null());

    let guide = engine.livetv_epg_guide(json!({})).await.unwrap();
    let gch = guide["channels"].as_array().unwrap();
    let g_with = gch.iter().find(|c| c["id"] == "ch-with-logo").unwrap();
    let g_no = gch.iter().find(|c| c["id"] == "ch-no-logo").unwrap();
    assert!(is_valid_signed(
        g_with["logo_signed_path"].as_str().unwrap(),
        "ch-with-logo"
    ));
    assert!(g_no["logo_signed_path"].is_null());

    let now = engine.livetv_epg_now(json!({})).await.unwrap();
    let nch = now["items"].as_array().unwrap();
    let n_with = nch
        .iter()
        .find(|c| c["channel_id"] == "ch-with-logo")
        .unwrap();
    let n_no = nch
        .iter()
        .find(|c| c["channel_id"] == "ch-no-logo")
        .unwrap();
    assert!(is_valid_signed(
        n_with["logo_signed_path"].as_str().unwrap(),
        "ch-with-logo"
    ));
    assert!(n_no["logo_signed_path"].is_null());
}

#[tokio::test]
async fn vod_signed_poster_proxy_enrichment_adult_exclusion_and_svg_rejection() {
    let dir = tempdir().unwrap();
    let cfg = LiveTvModuleConfig {
        logo_cache_max_mb: 8,
        ..Default::default()
    };
    let engine = build_test_engine(cfg, dir.path());

    // Minimal valid 1x1 PNG + hostile SVG served over local loopback.
    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let poster_server = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.contains("/poster.svg") {
                    let body =
                        b"<svg xmlns='http://www.w3.org/2000/svg'><script>alert(1)</script></svg>";
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/svg+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                } else {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        TINY_PNG.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(TINY_PNG).await;
                }
            });
        }
    });

    let now = Utc::now().to_rfc3339();
    engine
        .db()
        .upsert_livetv_source(&LiveTvSourceRow {
            id: "xc-poster".into(),
            name: "XC Poster".into(),
            kind: "xtream".into(),
            enabled: true,
            priority: 10,
            host_hint: Some("127.0.0.1".into()),
            vault_secret_key: None,
            user_agent: None,
            max_connections: 2,
            allow_private_ip: true,
            refresh_interval_secs: 3600,
            filter_groups_json: "[]".into(),
            max_streams_cap: 100,
            account_status: Some("Active".into()),
            account_expires_at: None,
            upstream_max_conns: Some(2),
            last_sync_at: Some(now.clone()),
            last_sync_streams: 0,
            last_error: None,
            sync_vod: true,
            sync_series: true,
            filter_vod_categories_json: "[]".into(),
            filter_series_categories_json: "[]".into(),
            dvr_preempt_live: false,
            default_stream_format: "ts".into(),
            created_at: now.clone(),
            updated_at: now.clone(),
        })
        .await
        .unwrap();

    let png_url = format!("http://{addr}/poster.png");
    let svg_url = format!("http://{addr}/poster.svg");
    engine
        .db()
        .upsert_livetv_vod_mappings_batch(&[
            monarr_db::livetv::LiveTvVodMappingRow {
                id: "vod-ok".into(),
                source_id: "xc-poster".into(),
                stream_id: None,
                vod_kind: "movie".into(),
                external_id: "101".into(),
                title: "Harbor Lights (2025)".into(),
                year: Some(2025),
                tmdb_id: Some(999),
                catalog_item_id: None,
                category_name: Some("Drama".into()),
                container_ext: Some("mkv".into()),
                metadata_json: json!({
                    "stream_icon": png_url,
                    "rating": "8.4",
                    "plot": "Quiet harbor mystery.",
                    "genre": "Drama",
                    "added": "1735000000"
                })
                .to_string(),
                enabled: true,
                created_at: now.clone(),
                updated_at: now.clone(),
            },
            monarr_db::livetv::LiveTvVodMappingRow {
                id: "vod-svg".into(),
                source_id: "xc-poster".into(),
                stream_id: None,
                vod_kind: "movie".into(),
                external_id: "102".into(),
                title: "Bad SVG Film (2024)".into(),
                year: Some(2024),
                tmdb_id: None,
                catalog_item_id: None,
                category_name: Some("Drama".into()),
                container_ext: Some("mp4".into()),
                metadata_json: json!({ "stream_icon": svg_url }).to_string(),
                enabled: true,
                created_at: now.clone(),
                updated_at: now.clone(),
            },
            monarr_db::livetv::LiveTvVodMappingRow {
                id: "vod-off".into(),
                source_id: "xc-poster".into(),
                stream_id: None,
                vod_kind: "movie".into(),
                external_id: "103".into(),
                title: "Disabled Film".into(),
                year: Some(2023),
                tmdb_id: None,
                catalog_item_id: None,
                category_name: Some("Drama".into()),
                container_ext: Some("mp4".into()),
                metadata_json: json!({ "stream_icon": png_url }).to_string(),
                enabled: false,
                created_at: now.clone(),
                updated_at: now.clone(),
            },
            monarr_db::livetv::LiveTvVodMappingRow {
                id: "vod-xxx".into(),
                source_id: "xc-poster".into(),
                stream_id: None,
                vod_kind: "movie".into(),
                external_id: "104".into(),
                title: "Hidden Adult".into(),
                year: Some(2026),
                tmdb_id: None,
                catalog_item_id: None,
                category_name: Some("XXX 18+".into()),
                container_ext: Some("mp4".into()),
                metadata_json: "{}".into(),
                enabled: true,
                created_at: now.clone(),
                updated_at: now,
            },
        ])
        .await
        .unwrap();

    // Enriched mappings omit raw provider URLs, return signed same-origin poster_url, and exclude adult by default.
    let page = engine
        .livetv_vod_mappings(json!({ "vod_kind": "movie", "sort": "year_desc" }))
        .await
        .unwrap();
    assert_eq!(page["total"], 2);
    let first = &page["items"][0];
    assert_eq!(first["id"], "vod-ok");
    let signed_poster = first["poster_url"].as_str().unwrap().to_string();
    assert!(
        signed_poster.starts_with("/livetv/logo/"),
        "{signed_poster}"
    );
    assert!(signed_poster.ends_with("/vod_vod-ok"), "{signed_poster}");
    assert_eq!(first["rating"], 8.4);
    assert_eq!(first["plot"], "Quiet harbor mystery.");
    assert_eq!(first["genre"], "Drama");
    assert_eq!(first["added_at"], 1735000000);
    assert_eq!(first["in_library"], false);

    let cats = engine
        .livetv_vod_categories(json!({ "vod_kind": "movie" }))
        .await
        .unwrap();
    let cat_names: Vec<&str> = cats["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["category_name"].as_str())
        .collect();
    assert_eq!(cat_names, vec!["Drama"]);

    let app = engine.protocol_router();
    // Valid signature returns PNG with nosniff.
    let ok_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(&signed_poster)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);
    assert_eq!(
        ok_resp.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/png"
    );
    assert_eq!(
        ok_resp
            .headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .unwrap(),
        "nosniff"
    );

    // Bad signature rejected fail-closed (403).
    let bad_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/livetv/logo/00000000000000000000000000000000/vod_vod-ok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_resp.status(), StatusCode::FORBIDDEN);

    // Hostile SVG rejected (415).
    let svg_signed = page["items"][1]["poster_url"].as_str().unwrap().to_string();
    let svg_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(&svg_signed)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(svg_resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // Disabled mapping rejected (404).
    let off_signed = engine.logos().signed_logo_path("vod_vod-off");
    let off_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(&off_signed)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(off_resp.status(), StatusCode::NOT_FOUND);

    poster_server.abort();
}
