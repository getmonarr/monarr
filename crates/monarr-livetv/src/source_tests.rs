//! Playlist, guide and VOD syncs against a local fake provider.

use crate::dvr::tests::test_engine;
use crate::proxy::failover::FailoverTracker;
use crate::LiveTvEngine;
use axum::body::{to_bytes, Body};
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use monarr_core::LiveTvModuleConfig;
use monarr_db::livetv::{LiveTvChannelStreamRow, LiveTvStreamFilter, LiveTvVodMappingRow};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tempfile::tempdir;
use tower::ServiceExt;

const ETAG: &str = "\"guide-v1\"";

/// Serves `replies` by path, or by `action` for Xtream API calls, and records every request.
#[derive(Clone, Default)]
struct FakeProvider {
    replies: Arc<Mutex<HashMap<String, String>>>,
    requests: Arc<Mutex<Vec<(String, HeaderMap)>>>,
}

impl FakeProvider {
    async fn start() -> (Self, String) {
        let provider = Self::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new()
            .fallback(Self::reply)
            .with_state(provider.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
        (provider, base)
    }

    fn set(&self, key: &str, body: impl Into<String>) {
        self.replies.lock().unwrap().insert(key.into(), body.into());
    }

    fn requests_for(&self, key: &str) -> Vec<HeaderMap> {
        let all = self.requests.lock().unwrap();
        all.iter()
            .filter(|(k, _)| k == key)
            .map(|(_, h)| h.clone())
            .collect()
    }

    async fn reply(State(this): State<Self>, req: Request) -> Response {
        let action = req.uri().query().and_then(|q| {
            q.split('&')
                .find_map(|kv| kv.strip_prefix("action="))
                .map(str::to_string)
        });
        let key = action.unwrap_or_else(|| req.uri().path().to_string());
        this.requests
            .lock()
            .unwrap()
            .push((key.clone(), req.headers().clone()));
        if req
            .headers()
            .get(header::IF_NONE_MATCH)
            .is_some_and(|v| v == ETAG)
        {
            return StatusCode::NOT_MODIFIED.into_response();
        }
        match this.replies.lock().unwrap().get(&key) {
            Some(body) => ([(header::ETAG, ETAG)], body.clone()).into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        }
    }
}

async fn add_source(engine: &LiveTvEngine, mut req: Value) {
    req["name"] = json!("Provider");
    req["allow_private_ip"] = json!(true);
    engine.livetv_upsert_source(req).await.unwrap();
}

async fn add_guide_source(engine: &LiveTvEngine, base: &str) {
    engine
        .livetv_upsert_epg_source(json!({
            "id": "guide",
            "name": "Guide",
            "kind": "xmltv_url",
            "url": format!("{base}/guide.xml"),
            "allow_private_ip": true,
            "ingest_matched_only": false
        }))
        .await
        .unwrap();
}

/// `(external_id, stale)` of every live stream.
async fn live_streams(engine: &LiveTvEngine) -> Vec<(String, bool)> {
    let page = engine
        .db()
        .list_livetv_streams_page(LiveTvStreamFilter {
            stream_kind: Some("live".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    page.items
        .into_iter()
        .map(|s| (s.external_id, s.stale))
        .collect()
}

fn xmltv_time(ts: i64) -> String {
    DateTime::<Utc>::from_timestamp(ts, 0)
        .unwrap()
        .format("%Y%m%d%H%M%S +0000")
        .to_string()
}

/// An XMLTV document with one channel `c1` and an hour-long show at each start time.
fn xmltv(starts: &[i64]) -> String {
    let shows: String = starts
        .iter()
        .map(|&s| {
            format!(
                r#"<programme channel="c1" start="{}" stop="{}"><title>Show</title></programme>"#,
                xmltv_time(s),
                xmltv_time(s + 3600)
            )
        })
        .collect();
    format!(r#"<tv><channel id="c1"><display-name>One</display-name></channel>{shows}</tv>"#)
}

async fn guide_starts(engine: &LiveTvEngine, from: i64) -> Vec<i64> {
    engine
        .db()
        .query_livetv_epg_guide(&[], from, from + 86_400, 100)
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.start_utc)
        .collect()
}

#[tokio::test]
async fn playlist_without_entries_is_an_error_and_keeps_the_streams() {
    let (provider, base) = FakeProvider::start().await;
    let dir = tempdir().unwrap();
    let engine = test_engine(LiveTvModuleConfig::default(), dir.path());
    add_source(
        &engine,
        json!({ "id": "m3u", "kind": "m3u", "url": format!("{base}/list.m3u") }),
    )
    .await;
    provider.set(
        "/list.m3u",
        "#EXTM3U\n#EXTINF:-1 tvg-id=\"one\",One\nhttp://127.0.0.1/one.ts\n",
    );
    engine.livetv_sync_source("m3u").await.unwrap();
    let before = live_streams(&engine).await;
    assert_eq!(before.len(), 1);
    assert!(!before[0].1);

    for bad in ["", "#EXTM3U\n", "<html><body>Login required</body></html>"] {
        provider.set("/list.m3u", bad);
        assert!(engine.livetv_sync_source("m3u").await.is_err(), "{bad:?}");
        assert_eq!(live_streams(&engine).await, before, "{bad:?}");
    }
}

#[tokio::test]
async fn empty_xtream_channel_list_is_an_error_and_keeps_the_streams() {
    let (provider, base) = FakeProvider::start().await;
    let dir = tempdir().unwrap();
    let engine = test_engine(LiveTvModuleConfig::default(), dir.path());
    add_source(
        &engine,
        json!({
            "id": "xc", "kind": "xtream", "server_url": base,
            "username": "u", "password": "p", "sync_vod": false, "sync_series": false
        }),
    )
    .await;
    provider.set(
        "/player_api.php",
        r#"{"user_info":{"auth":1,"status":"Active"}}"#,
    );
    provider.set("get_live_categories", "[]");
    provider.set("get_live_streams", r#"[{"stream_id":7,"name":"Seven"}]"#);
    engine.livetv_sync_source("xc").await.unwrap();
    let before = live_streams(&engine).await;
    assert_eq!(before, [("7".to_string(), false)]);

    for bad in ["[]", "{}"] {
        provider.set("get_live_streams", bad);
        assert!(engine.livetv_sync_source("xc").await.is_err(), "{bad}");
        assert_eq!(live_streams(&engine).await, before, "{bad}");
    }
}

#[tokio::test]
async fn failover_uses_stale_streams_only_when_nothing_else_is_bound() {
    let (provider, base) = FakeProvider::start().await;
    let dir = tempdir().unwrap();
    let engine = test_engine(LiveTvModuleConfig::default(), dir.path());
    add_source(
        &engine,
        json!({ "id": "m3u", "kind": "m3u", "url": format!("{base}/list.m3u") }),
    )
    .await;
    provider.set(
        "/list.m3u",
        "#EXTM3U\n#EXTINF:-1,One\nhttp://127.0.0.1/1.ts\n#EXTINF:-1,Two\nhttp://127.0.0.1/2.ts\n",
    );
    engine.livetv_sync_source("m3u").await.unwrap();
    let ids: Vec<String> = engine
        .db()
        .list_livetv_streams_page(LiveTvStreamFilter::default())
        .await
        .unwrap()
        .items
        .into_iter()
        .map(|s| s.id)
        .collect();
    engine
        .livetv_upsert_channel(json!({ "id": "ch-stale", "name": "One" }))
        .await
        .unwrap();
    let bindings: Vec<LiveTvChannelStreamRow> = ids
        .into_iter()
        .map(|stream_id| LiveTvChannelStreamRow {
            channel_id: "ch-stale".into(),
            stream_id,
            priority: 0,
            enabled: true,
            profile_override_id: None,
        })
        .collect();
    engine
        .db()
        .set_livetv_channel_streams("ch-stale", &bindings)
        .await
        .unwrap();
    let mut bound = engine
        .db()
        .list_livetv_channel_bound_streams("ch-stale")
        .await
        .unwrap();
    assert_eq!(bound.len(), 2);

    let mut tracker = FailoverTracker::new();
    bound[0].stream.stale = true;
    let fresh = bound[1].stream.id.clone();
    assert_eq!(
        tracker
            .pick_next_candidate(&bound, false)
            .map(|c| &c.stream.id),
        Some(&fresh)
    );
    tracker.register_failure(&fresh);
    assert!(tracker.pick_next_candidate(&bound, false).is_none());

    bound[1].stream.stale = true;
    let tracker = FailoverTracker::new();
    assert!(tracker.pick_next_candidate(&bound, false).is_some());
}

#[tokio::test]
async fn forced_guide_refresh_and_changed_settings_ignore_the_cached_version() {
    let (provider, base) = FakeProvider::start().await;
    let dir = tempdir().unwrap();
    let engine = test_engine(LiveTvModuleConfig::default(), dir.path());
    add_guide_source(&engine, &base).await;
    provider.set("/guide.xml", xmltv(&[Utc::now().timestamp() + 3600]));

    let scheduled_sync = || async {
        let source = engine
            .db()
            .get_livetv_epg_source("guide")
            .await
            .unwrap()
            .unwrap();
        crate::epg::sync_epg_source(
            engine.db(),
            &engine.vault,
            &engine.http,
            &engine.admission,
            &engine.memory,
            &engine.events,
            dir.path(),
            &source,
            false,
        )
        .await
        .unwrap();
        // Whether the last request was conditional.
        let sent = provider.requests_for("/guide.xml");
        sent.last().unwrap().contains_key(header::IF_NONE_MATCH)
    };
    assert!(!scheduled_sync().await);
    assert!(scheduled_sync().await);

    engine.livetv_sync_epg_source("guide").await.unwrap();
    let sent = provider.requests_for("/guide.xml");
    assert_eq!(sent.len(), 3);
    assert!(!sent[2].contains_key(header::IF_NONE_MATCH));
    assert!(!sent[2].contains_key(header::IF_MODIFIED_SINCE));
    assert!(scheduled_sync().await);

    for change in [
        json!({ "retention_future_hours": 24 }),
        json!({ "ingest_matched_only": true }),
        json!({ "url": format!("{base}/guide.xml") }),
    ] {
        let mut req = change.clone();
        req["id"] = json!("guide");
        engine.livetv_upsert_epg_source(req).await.unwrap();
        assert!(!scheduled_sync().await, "{change}");
        assert!(scheduled_sync().await, "{change}");
    }
    // A new name says nothing about the guide itself.
    engine
        .livetv_upsert_epg_source(json!({ "id": "guide", "name": "Renamed" }))
        .await
        .unwrap();
    assert!(scheduled_sync().await);
}

#[tokio::test]
async fn only_a_complete_guide_removes_moved_programmes() {
    let (provider, base) = FakeProvider::start().await;
    let dir = tempdir().unwrap();
    let engine = test_engine(LiveTvModuleConfig::default(), dir.path());
    add_guide_source(&engine, &base).await;
    let now = Utc::now().timestamp();
    let (airing, old, new) = (now - 600, now + 7200, now + 5400);

    provider.set("/guide.xml", xmltv(&[airing, old]));
    engine.livetv_sync_epg_source("guide").await.unwrap();
    assert_eq!(guide_starts(&engine, now).await, [airing, old]);

    // Cut off before the closing tag: the missing show may simply not have arrived.
    let cut = xmltv(&[new]).replace("</tv>", "");
    provider.set("/guide.xml", cut);
    let _ = engine.livetv_sync_epg_source("guide").await;
    assert_eq!(guide_starts(&engine, now).await, [airing, new, old]);

    provider.set("/guide.xml", xmltv(&[new]));
    engine.livetv_sync_epg_source("guide").await.unwrap();
    assert_eq!(guide_starts(&engine, now).await, [airing, new]);
}

#[tokio::test]
async fn programmes_with_an_unknown_time_zone_are_skipped_not_shifted() {
    let (provider, base) = FakeProvider::start().await;
    let dir = tempdir().unwrap();
    let engine = test_engine(LiveTvModuleConfig::default(), dir.path());
    add_guide_source(&engine, &base).await;
    let start = Utc::now().timestamp() + 7200;
    let local =
        |offset_secs: i64, zone: &str| xmltv_time(start + offset_secs).replace("+0000", zone);
    let doc = |zone_time: String| {
        format!(
            r#"<tv><channel id="c1"><display-name>One</display-name></channel><programme channel="c1" start="{zone_time}"><title>Show</title></programme></tv>"#
        )
    };

    provider.set("/guide.xml", doc(local(0, "NOWHERE")));
    engine.livetv_sync_epg_source("guide").await.unwrap();
    assert!(guide_starts(&engine, start - 86_000).await.is_empty());

    provider.set("/guide.xml", doc(local(2 * 3600, "CEST")));
    engine.livetv_sync_epg_source("guide").await.unwrap();
    assert_eq!(guide_starts(&engine, start - 3600).await, [start]);
}

#[tokio::test]
async fn schedules_direct_lists_every_station_but_schedules_only_matched_ones() {
    let (provider, base) = FakeProvider::start().await;
    let dir = tempdir().unwrap();
    let engine = test_engine(LiveTvModuleConfig::default(), dir.path());
    let start = Utc::now().timestamp() + 7200;
    let air_time = DateTime::<Utc>::from_timestamp(start, 0)
        .unwrap()
        .to_rfc3339();
    provider.set("/token", r#"{"token":"t"}"#);
    provider.set(
        "/lineups/L1",
        r#"{"stations":[{"stationID":"100","name":"One"},{"stationID":"200","name":"Two"}]}"#,
    );
    provider.set(
        "/schedules",
        json!([{ "stationID": "100", "programs": [
            { "programID": "P1", "airDateTime": air_time, "duration": 3600 }
        ]}])
        .to_string(),
    );
    provider.set(
        "/programs",
        r#"[{"programID":"P1","titles":[{"title120":"Show"}]}]"#,
    );
    engine
        .livetv_upsert_epg_source(json!({
            "id": "guide", "name": "SD", "kind": "schedules_direct",
            "username": "u", "password": "p", "api_base": base, "lineups": ["L1"],
            "allow_private_ip": true, "ingest_matched_only": true
        }))
        .await
        .unwrap();

    // Nothing is matched yet, and without the station rows nothing ever could be.
    engine.livetv_sync_epg_source("guide").await.unwrap();
    let stations = engine
        .db()
        .list_livetv_epg_channels(Some("guide"))
        .await
        .unwrap();
    assert_eq!(stations.len(), 2);
    assert!(provider.requests_for("/schedules").is_empty());

    let one = stations.iter().find(|s| s.xmltv_id == "100").unwrap();
    engine
        .livetv_upsert_channel(json!({
            "id": "ch-sd", "name": "One",
            "epg_channel_id": one.id, "epg_match_mode": "manual"
        }))
        .await
        .unwrap();
    engine.livetv_sync_epg_source("guide").await.unwrap();
    assert_eq!(provider.requests_for("/schedules").len(), 1);
    assert_eq!(guide_starts(&engine, start - 60).await, [start]);
}

fn vod_row(kind: &str, external_id: &str, category: Option<&str>) -> LiveTvVodMappingRow {
    let now = Utc::now().to_rfc3339();
    LiveTvVodMappingRow {
        id: format!("map-{kind}-{external_id}"),
        source_id: "xc".into(),
        stream_id: None,
        vod_kind: kind.into(),
        external_id: external_id.into(),
        title: format!("Title {external_id}"),
        year: None,
        tmdb_id: None,
        catalog_item_id: None,
        category_name: category.map(str::to_string),
        container_ext: Some("mp4".into()),
        metadata_json: "{}".into(),
        enabled: true,
        created_at: now.clone(),
        updated_at: now,
    }
}

/// An engine with one Xtream source and these VOD items, plus a client login `user/password`.
async fn engine_with_vod(
    dir: &std::path::Path,
    base: &str,
    rows: &[LiveTvVodMappingRow],
) -> (LiveTvEngine, String) {
    let engine = test_engine(LiveTvModuleConfig::default(), dir);
    add_source(
        &engine,
        json!({
            "id": "xc", "kind": "xtream", "server_url": base,
            "username": "u", "password": "p", "max_connections": 4,
            "headers": { "X-Source-Token": "s3cret" }
        }),
    )
    .await;
    engine
        .db()
        .upsert_livetv_vod_mappings_batch(rows)
        .await
        .unwrap();
    let client = engine
        .livetv_upsert_client(json!({
            "name": "Client", "allow_xc": true, "allow_vod": true, "max_concurrent_streams": 4
        }))
        .await
        .unwrap();
    let login = format!(
        "{}/{}",
        client["xc_username"].as_str().unwrap(),
        client["raw_xc_password"].as_str().unwrap()
    );
    (engine, login)
}

async fn get(engine: &LiveTvEngine, uri: String) -> (StatusCode, Vec<u8>) {
    let resp = engine
        .protocol_router()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let body = to_bytes(resp.into_body(), 16 * 1024 * 1024).await.unwrap();
    (status, body.to_vec())
}

#[tokio::test]
async fn series_episode_plays_through_its_parent_series_access() {
    let (provider, base) = FakeProvider::start().await;
    let dir = tempdir().unwrap();
    let (engine, login) = engine_with_vod(
        dir.path(),
        &base,
        &[
            vod_row("series", "50", Some("Drama")),
            vod_row("series", "60", Some("Adult XXX")),
        ],
    )
    .await;
    provider.set("/series/u/p/9001.mkv", "EPISODE");
    provider.set("/series/u/p/9002.mkv", "HIDDEN");
    let info = |id: &str| {
        json!({ "episodes": { "1": [
            { "id": id, "episode_num": 1, "title": "Pilot", "container_extension": "mkv" }
        ]}})
    };
    provider.set("get_series_info", info("9001").to_string());

    let not_found = (StatusCode::NOT_FOUND, b"VOD item not found".to_vec());
    let play = |id: &str| get(&engine, format!("/xc/series/{login}/{id}.mkv"));
    assert_eq!(play("9001").await, not_found);

    let (user, pass) = login.split_once('/').unwrap();
    let (status, _) = get(
        &engine,
        format!(
            "/xc/player_api.php?username={user}&password={pass}&action=get_series_info&series_id=50"
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(play("9001").await, (StatusCode::OK, b"EPISODE".to_vec()));
    let sent = provider.requests_for("/series/u/p/9001.mkv");
    assert_eq!(sent[0]["x-source-token"], "s3cret");

    // An episode of a series this client may not see looks exactly like an unknown one.
    engine
        .xc_episodes()
        .remember("map-series-60", &info("9002"));
    assert_eq!(play("9002").await, not_found);
    assert_eq!(play("9999").await, not_found);
    assert!(provider.requests_for("/series/u/p/9002.mkv").is_empty());
}

#[tokio::test]
async fn vod_list_is_complete_and_filtered_by_category() {
    let dir = tempdir().unwrap();
    let mut rows: Vec<LiveTvVodMappingRow> = (0..2100)
        .map(|i| {
            let category = if i % 2 == 0 { "Action" } else { "Comedy" };
            vod_row("movie", &(1000 + i).to_string(), Some(category))
        })
        .collect();
    rows.push(vod_row("movie", "9000", None));
    rows.push(vod_row("movie", "9001", Some("Adult XXX")));
    let (engine, login) = engine_with_vod(dir.path(), "http://127.0.0.1:9", &rows).await;
    let (user, pass) = login.split_once('/').unwrap();
    let api = |query: &str| {
        let uri = format!("/xc/player_api.php?username={user}&password={pass}&action={query}");
        let engine = &engine;
        async move {
            let (status, body) = get(engine, uri).await;
            assert_eq!(status, StatusCode::OK);
            serde_json::from_slice::<Vec<Value>>(&body).unwrap()
        }
    };

    // Everything except the adult item, across the 2000-row page limit, each item once.
    let all = api("get_vod_streams").await;
    let ids: std::collections::HashSet<i64> = all
        .iter()
        .map(|m| m["stream_id"].as_i64().unwrap())
        .collect();
    assert_eq!((all.len(), ids.len()), (2101, 2101));
    assert!(!ids.contains(&9001));

    let categories = api("get_vod_categories").await;
    let mut counts = HashMap::new();
    for c in &categories {
        let id = c["category_id"].as_str().unwrap();
        let items = api(&format!("get_vod_streams&category_id={id}")).await;
        assert!(items.iter().all(|m| m["category_id"] == id));
        counts.insert(c["category_name"].as_str().unwrap(), items.len());
    }
    assert_eq!(
        counts,
        HashMap::from([("Action", 1050), ("Comedy", 1050), ("Uncategorized", 1)])
    );
    assert!(api("get_vod_streams&category_id=999").await.is_empty());
}

#[tokio::test]
async fn series_episode_can_be_queued_for_download() {
    let (provider, base) = FakeProvider::start().await;
    let dir = tempdir().unwrap();
    let (engine, _) =
        engine_with_vod(dir.path(), &base, &[vod_row("series", "50", Some("Drama"))]).await;
    provider.set(
        "get_series_info",
        json!({ "episodes": { "1": [
            { "id": "9001", "episode_num": 1, "title": "Pilot", "container_extension": "mkv" }
        ]}})
        .to_string(),
    );
    let queued = engine
        .livetv_vod_queue_download(json!({
            "vod_id": "map-series-50", "episode_id": "9001", "season_num": 1, "episode_num": 1
        }))
        .await
        .unwrap();
    assert_eq!(queued["vod_kind"], "series");
    let stored = engine
        .db()
        .get_livetv_vod_download(queued["id"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.vod_kind, "series");
    assert_eq!(stored.external_id, "9001");
}

#[tokio::test]
async fn epg_channel_search_guide_enrichment_and_xmltv_pin_resolution() {
    use monarr_db::livetv::{LiveTvEpgChannelRow, LiveTvEpgProgrammeRow, LiveTvEpgSourceRow};

    let dir = tempdir().unwrap();
    let engine = test_engine(LiveTvModuleConfig::default(), dir.path());
    let now_iso = Utc::now().to_rfc3339();
    let now_utc = Utc::now().timestamp();

    engine
        .db()
        .upsert_livetv_epg_source(&LiveTvEpgSourceRow {
            id: "epg-src-1".into(),
            name: "Main XMLTV".into(),
            kind: "xmltv_url".into(),
            source_id: None,
            vault_secret_key: Some("livetv.epg.epg-src-1".into()),
            url_hint: Some("https://guide.example/xmltv.xml".into()),
            priority: 100,
            refresh_interval_secs: 3600,
            retention_past_hours: 12,
            retention_future_hours: 72,
            ingest_matched_only: false,
            allow_private_ip: false,
            enabled: true,
            etag: None,
            last_modified: None,
            last_sync_at: Some(now_iso.clone()),
            last_channel_count: 3,
            last_programme_count: 1,
            last_error: None,
            created_at: now_iso.clone(),
            updated_at: now_iso.clone(),
        })
        .await
        .unwrap();

    let abc_id = crate::epg::xmltv::deterministic_epg_channel_id("epg-src-1", "abc.us");
    let lit_id = crate::epg::xmltv::deterministic_epg_channel_id("epg-src-1", "100%_news.us");
    let espn_id = crate::epg::xmltv::deterministic_epg_channel_id("epg-src-1", "espn.us");

    engine
        .db()
        .upsert_livetv_epg_channels_batch(&[
            LiveTvEpgChannelRow {
                id: abc_id.clone(),
                epg_source_id: "epg-src-1".into(),
                xmltv_id: "abc.us".into(),
                display_name: "ABC East HD".into(),
                normalized_name: "abc".into(),
                icon_url_hint: None,
            },
            LiveTvEpgChannelRow {
                id: lit_id.clone(),
                epg_source_id: "epg-src-1".into(),
                xmltv_id: "100%_news.us".into(),
                display_name: "100%_News".into(),
                normalized_name: "100 news".into(),
                icon_url_hint: None,
            },
            LiveTvEpgChannelRow {
                id: espn_id.clone(),
                epg_source_id: "epg-src-1".into(),
                xmltv_id: "espn.us".into(),
                display_name: "ESPN Sports".into(),
                normalized_name: "espn sports".into(),
                icon_url_hint: None,
            },
        ])
        .await
        .unwrap();

    engine
        .db()
        .upsert_livetv_epg_programmes_chunked(&[LiveTvEpgProgrammeRow {
            id: 0,
            epg_channel_id: abc_id.clone(),
            start_utc: now_utc - 600,
            stop_utc: now_utc + 1800,
            title: "Evening News".into(),
            subtitle: None,
            description: Some("Headlines".into()),
            category: Some("News".into()),
            icon_url_hint: None,
            season_num: None,
            episode_num: None,
            catchup_id: None,
            flags: 0,
        }])
        .await
        .unwrap();

    // Search matches display_name/xmltv_id, escapes LIKE wildcards, attaches source name, and leaks no secrets/hints.
    let res = engine
        .livetv_list_epg_channels(json!({ "q": "100%_News", "limit": 999 }))
        .await
        .unwrap();
    assert_eq!(res["total_returned"], 1);
    let item = &res["epg_channels"][0];
    assert_eq!(item["id"], lit_id);
    assert_eq!(item["epg_source_name"], "Main XMLTV");
    assert_eq!(item["xmltv_id"], "100%_news.us");
    assert!(item.get("url_hint").is_none());
    assert!(item.get("vault_secret_key").is_none());

    // Limit=0 clamps to 1.
    let clamped = engine
        .livetv_list_epg_channels(json!({ "limit": 0 }))
        .await
        .unwrap();
    assert_eq!(clamped["total_returned"], 1);

    // Pinning a channel using raw xmltv_id resolves to the deterministic ec-... ID.
    let upserted = engine
        .livetv_upsert_channel(json!({
            "id": "ch-abc",
            "name": "US: ABC East",
            "epg_match_mode": "manual",
            "epg_channel_id": "abc.us"
        }))
        .await
        .unwrap();
    assert_eq!(upserted["channel"]["epg_channel_id"], abc_id);

    // Guide enriches linked channels with human-readable display name and xmltv_id.
    let guide = engine
        .livetv_epg_guide(json!({ "start": now_utc - 900, "hours": 3 }))
        .await
        .unwrap();
    let ch = guide["channels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "ch-abc")
        .unwrap();
    assert_eq!(ch["epg_channel_display_name"], "ABC East HD");
    assert_eq!(ch["epg_xmltv_id"], "abc.us");
    assert_eq!(ch["programmes"].as_array().unwrap().len(), 1);
}
