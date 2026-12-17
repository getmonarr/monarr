use super::*;
use axum::{
    extract::State,
    http::{HeaderMap, Method, Uri},
    Json, Router,
};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

#[derive(Default)]
struct MockPlex {
    wrong_server: AtomicBool,
    enabled: AtomicBool,
    writes: AtomicUsize,
    ignore_write: AtomicBool,
}

async fn plex(
    State(state): State<Arc<MockPlex>>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
) -> Json<Value> {
    assert_eq!(headers["X-Plex-Token"], "private-token");
    if uri.path() == "/identity" {
        let machine = if state.wrong_server.load(SeqCst) {
            "m2"
        } else {
            "m1"
        };
        return Json(json!({"MediaContainer":{"machineIdentifier":machine}}));
    }
    assert_eq!(uri.path(), "/:/prefs");
    if method == Method::PUT {
        state.writes.fetch_add(1, SeqCst);
        let enabled = match uri.query().unwrap() {
            "FSEventLibraryUpdatesEnabled=1" => true,
            "FSEventLibraryUpdatesEnabled=0" => false,
            q => panic!("unexpected preferences query {q}"),
        };
        if !state.ignore_write.load(SeqCst) {
            state.enabled.store(enabled, SeqCst);
        }
    }
    Json(json!({"MediaContainer":{"Setting":[
        {"id":"FSEventLibraryUpdatesEnabled","type":"bool","value":state.enabled.load(SeqCst),"label":"private-label"},
        {"id":"ScheduledLibraryUpdateInterval","type":"int","value":"3600","enumValues":"900:quarterly|3600:hourly"},
        {"id":"LibraryVideoPlayedAtBehaviour","type":"text","value":"3","enumValues":"0:threshold|3:earliest|4:unknown"},
        {"id":"PlexOnlineToken","type":"text","value":"private-token"},
        {"id":"TranscoderThrottleBuffer","type":"int","value":100,"hidden":true},
        {"id":"HardwareAcceleratedEncoders","type":"bool","value":false,"readOnly":true}
    ]}}))
}

#[tokio::test]
async fn preferences_filter_preview_bind_identity_check_runtime_lock_and_verify_write() {
    let state = Arc::new(MockPlex::default());
    let app = Router::new().fallback(plex).with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = MonarrConfig::default();
    cfg.general.data_dir = tmp.path().to_owned();
    cfg.plex.enabled = true;
    cfg.plex.url = Some(format!("http://{addr}"));
    cfg.plex.machine_id = Some("m1".into());
    cfg.plex.token = Some(SecretString::new("private-token"));
    let engine = PlexEngine::new(
        &cfg,
        Database::open_in_memory().unwrap(),
        EventBus::new(16),
        vec![9u8; 32],
    )
    .await
    .unwrap();

    let ok = || async { Ok(()) };
    let patch = json!({"FSEventLibraryUpdatesEnabled":true,"ScheduledLibraryUpdateInterval":3600,"LibraryVideoPlayedAtBehaviour":"3"});
    let preview = engine
        .server_settings(patch.clone(), None, ok)
        .await
        .unwrap();
    let revision = preview["revision"].as_str();
    assert!(revision.is_some());
    assert_eq!(preview["would_change"], true);
    assert_eq!(preview["settings"].as_object().unwrap().len(), 3);
    assert_eq!(
        preview["settings"]["LibraryVideoPlayedAtBehaviour"]["choices"],
        json!(["0", "3"])
    );
    assert_eq!(
        preview["settings"]["ScheduledLibraryUpdateInterval"]["choices"],
        json!([900, 3600])
    );
    assert!(!preview.to_string().contains("private-"));
    for invalid in [
        json!({"FSEventLibraryUpdatesEnabled":"1"}),
        json!({"ScheduledLibraryUpdateInterval":1800}),
        json!({"LibraryVideoPlayedAtBehaviour":0}),
        json!({"LibraryVideoPlayedAtBehaviour":"1"}),
        json!({"LibraryVideoPlayedAtBehaviour":"4"}),
        json!({"TranscoderThrottleBuffer":200}),
        json!({"PlexOnlineToken":"private-token"}),
        json!({"HardwareAcceleratedEncoders":true}),
        json!({"FSEventLibraryUpdatesEnabled&allowedNetworks":"bad"}),
    ] {
        let err = engine.server_settings(invalid, None, ok).await.unwrap_err();
        assert!(!err.to_string().contains("private-"));
    }
    state.wrong_server.store(true, SeqCst);
    assert!(engine
        .server_settings(patch.clone(), revision, ok)
        .await
        .is_err());
    state.wrong_server.store(false, SeqCst);
    state.enabled.store(true, SeqCst);
    assert!(engine
        .server_settings(patch.clone(), revision, ok)
        .await
        .is_err());
    state.enabled.store(false, SeqCst);
    assert!(engine
        .server_settings(patch.clone(), revision, || async {
            Err(MonarrError::Policy("locked".into()))
        })
        .await
        .is_err());
    assert_eq!(state.writes.load(SeqCst), 0);
    let applied = engine
        .server_settings(patch.clone(), revision, ok)
        .await
        .unwrap();
    assert_eq!(applied["verified"], true);
    assert_eq!(applied["values"], patch);
    assert_eq!(state.writes.load(SeqCst), 1);

    let current = engine
        .server_settings(patch.clone(), None, ok)
        .await
        .unwrap();
    assert_eq!(current["would_change"], false);
    let noop = engine
        .server_settings(patch, current["revision"].as_str(), ok)
        .await
        .unwrap();
    assert_eq!(noop["changed"], false);
    assert_eq!(state.writes.load(SeqCst), 1);
    state.ignore_write.store(true, SeqCst);
    let disable = json!({"FSEventLibraryUpdatesEnabled":false});
    let review = engine
        .server_settings(disable.clone(), None, ok)
        .await
        .unwrap();
    let failed = engine
        .server_settings(disable, review["revision"].as_str(), ok)
        .await
        .unwrap_err();
    assert!(failed.to_string().contains("readback"));
    assert_eq!(state.writes.load(SeqCst), 2);
    cfg.plex.url = Some(format!("http://{addr}?token=private-token"));
    engine.update_config(&cfg);
    let bad_base = engine
        .server_settings(json!({}), None, ok)
        .await
        .unwrap_err();
    assert!(matches!(bad_base, MonarrError::Config(_)));
    assert!(!bad_base.to_string().contains("private-"));
    server.abort();
}
