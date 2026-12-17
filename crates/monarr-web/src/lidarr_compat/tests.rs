use crate::{build_router, WebAppState};
use async_trait::async_trait;
use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use monarr_core::config::WebConfig;
use monarr_core::{EventBus, ModuleDescriptor, ModuleId, MonarrError, Result, SecretString};
use monarr_kernel::ControlPlane;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

struct MockMusicControl {
    music_enabled: bool,
    snapshot_calls: Mutex<Vec<Option<u64>>>,
    commands: Mutex<Vec<Value>>,
    command_execute_calls: Mutex<Vec<(Value, Option<String>)>>,
    idempotency_keys: Mutex<HashMap<String, (Value, Value)>>,
}

impl MockMusicControl {
    fn new(music_enabled: bool) -> Self {
        Self {
            music_enabled,
            snapshot_calls: Mutex::new(Vec::new()),
            commands: Mutex::new(Vec::new()),
            command_execute_calls: Mutex::new(Vec::new()),
            idempotency_keys: Mutex::new(HashMap::new()),
        }
    }

    fn calls(&self) -> Vec<Option<u64>> {
        self.snapshot_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn command_execute_calls(&self) -> Vec<(Value, Option<String>)> {
        self.command_execute_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

#[async_trait]
impl ControlPlane for MockMusicControl {
    async fn require_module_enabled(&self, id: ModuleId) -> Result<()> {
        if id == ModuleId::MediaMusic && !self.music_enabled {
            return Err(MonarrError::ModuleDisabled(id));
        }
        Ok(())
    }

    async fn status_json(&self) -> Result<Value> {
        Ok(json!({ "instance_name": "monarr-test" }))
    }

    async fn list_modules(&self) -> Vec<ModuleDescriptor> {
        Vec::new()
    }

    async fn toggle_module(&self, id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
        Err(MonarrError::ModuleNotCompiled(id))
    }

    async fn get_redacted_config(&self) -> Result<Value> {
        Ok(json!({}))
    }

    async fn patch_config(&self, _patch: Value) -> Result<Value> {
        Ok(json!({}))
    }

    async fn seerr_auth_check(&self) -> Result<Value> {
        Ok(json!({ "users_total": 0, "setup_required": true }))
    }

    async fn music_catalog_snapshot(&self, artist_id: Option<u64>) -> Result<Value> {
        if !self.music_enabled {
            return Err(MonarrError::ModuleDisabled(ModuleId::MediaMusic));
        }
        self.snapshot_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(artist_id);

        let artists = vec![
            json!({
                "id": 10,
                "artistName": "Boards of Canada",
                "foreignArtistId": "69158f97-4c07-4c4e-baf8-4e4ab1ed666e",
                "mbId": "69158f97-4c07-4c4e-baf8-4e4ab1ed666e",
                "path": "/music/Boards of Canada",
                "monitored": true
            }),
            json!({
                "id": 20,
                "artistName": "Aphex Twin",
                "foreignArtistId": "f22942a1-6f70-4f48-866e-238cb2308fbd",
                "mbId": "f22942a1-6f70-4f48-866e-238cb2308fbd",
                "path": "/music/Aphex Twin",
                "monitored": true
            }),
        ];

        let albums = vec![
            json!({
                "id": 100,
                "title": "Geogaddi",
                "artistId": 10,
                "foreignAlbumId": "a1111111-1111-1111-1111-111111111111",
                "monitored": true,
                "releases": [
                    { "id": 1001, "albumId": 100, "title": "Original Edition", "monitored": true },
                    { "id": 1002, "albumId": 100, "title": "Japanese Bonus Edition", "monitored": false }
                ]
            }),
            json!({
                "id": 200,
                "title": "Selected Ambient Works 85-92",
                "artistId": 20,
                "foreignAlbumId": "b2222222-2222-2222-2222-222222222222",
                "monitored": true,
                "releases": [
                    { "id": 2001, "albumId": 200, "title": "1992 UK", "monitored": true }
                ]
            }),
        ];

        let tracks = vec![
            json!({
                "id": 3001,
                "artistId": 10,
                "albumId": 100,
                "albumReleaseId": 1001,
                "foreignTrackId": "t-3001",
                "foreignRecordingId": "rec-3001",
                "trackFileId": 4001,
                "trackNumber": "1",
                "title": "Ready Lets Go",
                "duration": 59000,
                "mediumNumber": 1,
                "hasFile": true
            }),
            json!({
                "id": 3002,
                "artistId": 10,
                "albumId": 100,
                "albumReleaseId": 1002,
                "foreignTrackId": "t-3002",
                "foreignRecordingId": "rec-3002",
                "trackFileId": 4002,
                "trackNumber": "24",
                "title": "From One Source All Things Depend",
                "duration": 130000,
                "mediumNumber": 1,
                "hasFile": true
            }),
            json!({
                "id": 3003,
                "artistId": 20,
                "albumId": 200,
                "albumReleaseId": 2001,
                "foreignTrackId": "t-3003",
                "foreignRecordingId": "rec-3003",
                "trackFileId": 4003,
                "trackNumber": "1",
                "title": "Xtal",
                "duration": 294000,
                "mediumNumber": 1,
                "hasFile": true
            }),
        ];

        let track_files = vec![
            json!({
                "id": 4001,
                "artistId": 10,
                "albumId": 100,
                "path": "/music/Boards of Canada/Geogaddi/01 - Ready Lets Go.flac",
                "size": 12000000
            }),
            json!({
                "id": 4002,
                "artistId": 10,
                "albumId": 100,
                "path": "/music/Boards of Canada/Geogaddi/24 - Bonus.flac",
                "size": 24000000
            }),
            json!({
                "id": 4003,
                "artistId": 20,
                "albumId": 200,
                "path": "/music/Aphex Twin/SAW/01 - Xtal.flac",
                "size": 36000000
            }),
            json!({
                "id": 4004,
                "artistId": 0,
                "albumId": 0,
                "path": "/music/unmapped/unknown.flac",
                "size": 8000000
            }),
        ];

        Ok(json!({
            "artists": artists.into_iter().filter(|a| artist_id.is_none_or(|id| a["id"].as_u64() == Some(id))).collect::<Vec<_>>(),
            "albums": albums.into_iter().filter(|a| artist_id.is_none_or(|id| a["artistId"].as_u64() == Some(id))).collect::<Vec<_>>(),
            "tracks": tracks.into_iter().filter(|t| artist_id.is_none_or(|id| t["artistId"].as_u64() == Some(id))).collect::<Vec<_>>(),
            "trackFiles": track_files.into_iter().filter(|tf| artist_id.is_none_or(|id| tf["artistId"].as_u64() == Some(id))).collect::<Vec<_>>(),
        }))
    }

    async fn lidarr_command_list(&self) -> Result<Value> {
        if !self.music_enabled {
            return Err(MonarrError::ModuleDisabled(ModuleId::MediaMusic));
        }
        let commands = self
            .commands
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        Ok(Value::Array(commands))
    }

    async fn lidarr_command_get(&self, id: u64) -> Result<Value> {
        if !self.music_enabled {
            return Err(MonarrError::ModuleDisabled(ModuleId::MediaMusic));
        }
        let commands = self.commands.lock().unwrap_or_else(|e| e.into_inner());
        commands
            .iter()
            .find(|c| c.get("id").and_then(Value::as_u64) == Some(id))
            .cloned()
            .ok_or_else(|| MonarrError::NotFound(format!("lidarr command {id} not found")))
    }

    async fn lidarr_command_execute(
        &self,
        body: Value,
        idempotency_key: Option<String>,
    ) -> Result<Value> {
        if !self.music_enabled {
            return Err(MonarrError::ModuleDisabled(ModuleId::MediaMusic));
        }
        self.command_execute_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((body.clone(), idempotency_key.clone()));

        if let Some(ref key) = idempotency_key {
            let idem = self
                .idempotency_keys
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some((prev_body, prev_resp)) = idem.get(key) {
                if *prev_body == body {
                    return Ok(prev_resp.clone());
                }
                return Err(MonarrError::Policy(
                    "idempotency key already bound to different command payload".into(),
                ));
            }
        }

        let mut commands = self.commands.lock().unwrap_or_else(|e| e.into_inner());
        let id = (commands.len() as u64) + 1;
        let cmd = json!({
            "id": id,
            "name": "RescanFolders",
            "commandName": "RescanFolders",
            "status": "queued",
            "body": body,
        });
        commands.push(cmd.clone());
        drop(commands);

        if let Some(key) = idempotency_key {
            self.idempotency_keys
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, (body, cmd.clone()));
        }

        Ok(cmd)
    }
}

fn app_with_lidarr_rescan(
    enable_lidarr_compat: bool,
    enable_lidarr_rescan: bool,
    lidarr_compat_api_key: Option<&str>,
    auth_token: Option<&str>,
    control: Arc<MockMusicControl>,
) -> axum::Router {
    let cfg = WebConfig {
        enable_lidarr_compat,
        enable_lidarr_rescan,
        lidarr_compat_api_key: lidarr_compat_api_key.map(|s| SecretString::new(s.to_string())),
        auth_token: auth_token.map(|s| SecretString::new(s.to_string())),
        ..Default::default()
    };
    build_router(
        WebAppState {
            cfg,
            control,
            mcp: None,
            events: EventBus::default(),
        },
        None,
    )
}

fn app_with_lidarr(
    enable_lidarr_compat: bool,
    lidarr_compat_api_key: Option<&str>,
    auth_token: Option<&str>,
    control: Arc<MockMusicControl>,
) -> axum::Router {
    let cfg = WebConfig {
        enable_lidarr_compat,
        lidarr_compat_api_key: lidarr_compat_api_key.map(|s| SecretString::new(s.to_string())),
        auth_token: auth_token.map(|s| SecretString::new(s.to_string())),
        ..Default::default()
    };
    build_router(
        WebAppState {
            cfg,
            control,
            mcp: None,
            events: EventBus::default(),
        },
        None,
    )
}

async fn read_json(resp: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(resp.into_body(), 512 * 1024)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn lidarr_compat_disabled_returns_404() {
    let ctrl = Arc::new(MockMusicControl::new(true));
    let app = app_with_lidarr(false, Some("lidarr-key"), Some("admin-key"), ctrl);
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/lidarr/api/v1/artist")
                .header("x-api-key", "lidarr-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn lidarr_compat_auth_x_api_key_vs_wrong_credential_and_admin_denied() {
    let ctrl = Arc::new(MockMusicControl::new(true));
    let app = app_with_lidarr(true, Some("lidarr-key"), Some("admin-key"), ctrl);

    let ok_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/lidarr/api/v1/artist")
                .header("x-api-key", "lidarr-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);

    let wrong_key = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/lidarr/api/v1/artist")
                .header("x-api-key", "wrong-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wrong_key.status(), StatusCode::UNAUTHORIZED);

    let admin_bearer = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/lidarr/api/v1/artist")
                .header(header::AUTHORIZATION, "Bearer admin-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        matches!(
            admin_bearer.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ),
        "admin bearer must be denied, got {}",
        admin_bearer.status()
    );

    let admin_as_api_key = app
        .oneshot(
            Request::builder()
                .uri("/lidarr/api/v1/artist")
                .header("x-api-key", "admin-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(admin_as_api_key.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn lidarr_compat_post_denied() {
    let ctrl = Arc::new(MockMusicControl::new(true));
    let app = app_with_lidarr(true, Some("lidarr-key"), Some("admin-key"), ctrl);

    for path in [
        "/lidarr/api/v1/artist",
        "/lidarr/api/v1/album",
        "/lidarr/api/v1/track",
        "/lidarr/api/v1/trackfile",
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(path)
                    .header("x-api-key", "lidarr-key")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED, "{path}");
    }
}

#[tokio::test]
async fn lidarr_compat_filters_by_artist_edition_and_strips_internal_key() {
    let ctrl = Arc::new(MockMusicControl::new(true));
    let app = app_with_lidarr(
        true,
        Some("lidarr-key"),
        Some("admin-key"),
        Arc::clone(&ctrl),
    );

    let artist_mb = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/lidarr/api/v1/artist?mbId=69158f97-4c07-4c4e-baf8-4e4ab1ed666e")
                .header("x-api-key", "lidarr-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(artist_mb.status(), StatusCode::OK);
    let artist_mb_json = read_json(artist_mb).await;
    assert_eq!(artist_mb_json.as_array().unwrap().len(), 1);
    assert_eq!(artist_mb_json[0]["id"], 10);

    let albums_by_artist = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/lidarr/api/v1/album?artistId=10&includeAllArtistAlbums=true")
                .header("x-api-key", "lidarr-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(albums_by_artist.status(), StatusCode::OK);
    let albums_json = read_json(albums_by_artist).await;
    assert_eq!(albums_json.as_array().unwrap().len(), 1);
    assert_eq!(albums_json[0]["id"], 100);
    assert_eq!(albums_json[0]["releases"].as_array().unwrap().len(), 2);

    let tracks_by_edition = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/lidarr/api/v1/track?artistId=10&albumReleaseId=1002")
                .header("x-api-key", "lidarr-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(tracks_by_edition.status(), StatusCode::OK);
    let tracks_json = read_json(tracks_by_edition).await;
    let tracks_arr = tracks_json.as_array().unwrap();
    assert_eq!(tracks_arr.len(), 1);
    assert_eq!(tracks_arr[0]["id"], 3002);
    assert!(tracks_arr[0].get("albumReleaseId").is_none());

    let track_detail = app
        .oneshot(
            Request::builder()
                .uri("/lidarr/api/v1/track/3001")
                .header("x-api-key", "lidarr-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(track_detail.status(), StatusCode::OK);
    let detail_json = read_json(track_detail).await;
    assert_eq!(detail_json["id"], 3001);
    assert!(detail_json.get("albumReleaseId").is_none());

    assert!(ctrl.calls().contains(&Some(10)));
}

#[tokio::test]
async fn lidarr_compat_repeated_recording_and_trackfile_ids() {
    let ctrl = Arc::new(MockMusicControl::new(true));
    let app = app_with_lidarr(true, Some("lidarr-key"), Some("admin-key"), ctrl);

    let tracks_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/lidarr/api/v1/track?trackIds=3001&trackIds=3003&trackIds=3001")
                .header("x-api-key", "lidarr-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(tracks_resp.status(), StatusCode::OK);
    let tracks_json = read_json(tracks_resp).await;
    let tracks_arr = tracks_json.as_array().unwrap();
    assert_eq!(tracks_arr.len(), 2);
    assert!(tracks_arr.iter().all(|t| t.get("albumReleaseId").is_none()));

    let files_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/lidarr/api/v1/trackfile?trackFileIds=4001&trackFileIds=4003&trackFileIds=4001")
                .header("x-api-key", "lidarr-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(files_resp.status(), StatusCode::OK);
    let files_json = read_json(files_resp).await;
    assert_eq!(files_json.as_array().unwrap().len(), 2);

    let unmapped_resp = app
        .oneshot(
            Request::builder()
                .uri("/lidarr/api/v1/trackfile?unmapped=true")
                .header("x-api-key", "lidarr-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unmapped_resp.status(), StatusCode::OK);
    let unmapped_json = read_json(unmapped_resp).await;
    assert_eq!(unmapped_json.as_array().unwrap().len(), 1);
    assert_eq!(unmapped_json[0]["id"], 4004);
}

#[tokio::test]
async fn lidarr_compat_rejects_malformed_ids_and_unsupported_combos() {
    let ctrl = Arc::new(MockMusicControl::new(true));
    let app = app_with_lidarr(true, Some("lidarr-key"), Some("admin-key"), ctrl);

    for bad_uri in [
        "/lidarr/api/v1/artist/0",
        "/lidarr/api/v1/artist/-1",
        "/lidarr/api/v1/artist/abc",
        "/lidarr/api/v1/artist/2147483648",
        "/lidarr/api/v1/artist?mbId=not-a-uuid",
        "/lidarr/api/v1/album?artistId=0",
        "/lidarr/api/v1/album?albumIds=100,0",
        "/lidarr/api/v1/album?artistId=10&albumIds=100",
        "/lidarr/api/v1/album?includeAllArtistAlbums=true",
        "/lidarr/api/v1/track?trackIds=3001&albumReleaseId=1001",
        "/lidarr/api/v1/track?albumReleaseId=abc",
        "/lidarr/api/v1/track?unknown=1",
        "/lidarr/api/v1/trackfile?trackFileIds=4001&artistId=10",
        "/lidarr/api/v1/trackfile?unmapped=true&artistId=10",
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(bad_uri)
                    .header("x-api-key", "lidarr-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{bad_uri}");
    }
}

#[tokio::test]
async fn lidarr_compat_rescan_disabled_preserves_read_only_behavior() {
    let ctrl = Arc::new(MockMusicControl::new(true));
    let app = app_with_lidarr_rescan(
        true,
        false,
        Some("lidarr-key"),
        Some("admin-key"),
        Arc::clone(&ctrl),
    );

    let artist_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/lidarr/api/v1/artist")
                .header("x-api-key", "lidarr-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(artist_resp.status(), StatusCode::OK);

    for path in ["/lidarr/api/v1/command", "/lidarr/api/v1/command/1"] {
        let get_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(path)
                    .header("x-api-key", "lidarr-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_resp.status(), StatusCode::NOT_FOUND, "GET {path}");
    }

    let post_cmd = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/lidarr/api/v1/command")
                .header("x-api-key", "lidarr-key")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "name": "RescanFolders", "artistIds": [10] }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        matches!(
            post_cmd.status(),
            StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_FOUND
        ),
        "POST /command when rescan disabled must be denied, got {}",
        post_cmd.status()
    );
    assert!(ctrl.command_execute_calls().is_empty());
}

#[tokio::test]
async fn lidarr_compat_rescan_auth_scope_and_no_post_to_other_resources() {
    let ctrl = Arc::new(MockMusicControl::new(true));
    let app = app_with_lidarr_rescan(
        true,
        true,
        Some("lidarr-key"),
        Some("admin-key"),
        Arc::clone(&ctrl),
    );

    // Wrong key, query credential, and admin credentials without lidarr x-api-key must fail.
    for req in [
        Request::builder()
            .uri("/lidarr/api/v1/command")
            .header("x-api-key", "wrong-key")
            .body(Body::empty())
            .unwrap(),
        Request::builder()
            .method(Method::POST)
            .uri("/lidarr/api/v1/command")
            .header("x-api-key", "wrong-key")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "name": "RescanFolders", "artistIds": [10] }).to_string(),
            ))
            .unwrap(),
        Request::builder()
            .uri("/lidarr/api/v1/command?apikey=lidarr-key")
            .header("x-api-key", "lidarr-key")
            .body(Body::empty())
            .unwrap(),
        Request::builder()
            .method(Method::POST)
            .uri("/lidarr/api/v1/command?apikey=lidarr-key")
            .body(Body::from("{}"))
            .unwrap(),
        Request::builder()
            .method(Method::POST)
            .uri("/lidarr/api/v1/command")
            .header("x-api-key", "admin-key")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "name": "RescanFolders", "artistIds": [10] }).to_string(),
            ))
            .unwrap(),
        Request::builder()
            .method(Method::POST)
            .uri("/lidarr/api/v1/command")
            .header(header::AUTHORIZATION, "Bearer admin-key")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "name": "RescanFolders", "artistIds": [10] }).to_string(),
            ))
            .unwrap(),
    ] {
        let resp = app.clone().oneshot(req).await.unwrap();
        assert!(
            matches!(
                resp.status(),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
            ),
            "expected auth failure, got {}",
            resp.status()
        );
    }

    // Read-only resources must still reject POST even when enable_lidarr_rescan = true.
    for path in [
        "/lidarr/api/v1/artist",
        "/lidarr/api/v1/album",
        "/lidarr/api/v1/track",
        "/lidarr/api/v1/trackfile",
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(path)
                    .header("x-api-key", "lidarr-key")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED, "{path}");
    }
    assert!(ctrl.command_execute_calls().is_empty());
}

#[tokio::test]
async fn lidarr_compat_rescan_post_201_and_get_same_id() {
    let ctrl = Arc::new(MockMusicControl::new(true));
    let app = app_with_lidarr_rescan(
        true,
        true,
        Some("lidarr-key"),
        Some("admin-key"),
        Arc::clone(&ctrl),
    );

    let post_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/lidarr/api/v1/command")
                .header("x-api-key", "lidarr-key")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "name": "RescanFolders",
                        "artistIds": [10],
                        "folders": ["/music/Boards of Canada"],
                        "addNewArtists": false
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(post_resp.status(), StatusCode::CREATED);
    let created = read_json(post_resp).await;
    let cmd_id = created["id"].as_u64().expect("created command id");
    assert!(cmd_id > 0);
    assert_eq!(created["name"], "RescanFolders");

    let get_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/lidarr/api/v1/command/{cmd_id}"))
                .header("x-api-key", "lidarr-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(get_resp.status(), StatusCode::OK);
    let fetched = read_json(get_resp).await;
    assert_eq!(fetched["id"], cmd_id);

    let list_resp = app
        .oneshot(
            Request::builder()
                .uri("/lidarr/api/v1/command")
                .header("x-api-key", "lidarr-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list_resp.status(), StatusCode::OK);
    let list = read_json(list_resp).await;
    assert!(list
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["id"].as_u64() == Some(cmd_id)));

    let calls = ctrl.command_execute_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].0,
        json!({
            "name": "RescanFolders",
            "artistIds": [10],
            "folders": ["/music/Boards of Canada"]
        })
    );
    assert_eq!(calls[0].1, None);
}

#[tokio::test]
async fn lidarr_compat_rescan_without_folders_forwards_minimal_body() {
    let ctrl = Arc::new(MockMusicControl::new(true));
    let app = app_with_lidarr_rescan(
        true,
        true,
        Some("lidarr-key"),
        Some("admin-key"),
        Arc::clone(&ctrl),
    );

    let post_resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/lidarr/api/v1/command")
                .header("x-api-key", "lidarr-key")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "name": "RescanFolders",
                        "artistIds": [10]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(post_resp.status(), StatusCode::CREATED);

    let calls = ctrl.command_execute_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].0,
        json!({ "name": "RescanFolders", "artistIds": [10] })
    );
    assert_eq!(calls[0].1, None);
}

#[tokio::test]
async fn lidarr_compat_rescan_rejects_invalid_payloads_headers_and_queries() {
    let ctrl = Arc::new(MockMusicControl::new(true));
    let app = app_with_lidarr_rescan(
        true,
        true,
        Some("lidarr-key"),
        Some("admin-key"),
        Arc::clone(&ctrl),
    );

    for bad_body in [
        json!({ "name": "RescanArtist", "artistIds": [10] }),
        json!({ "name": "RescanFolders", "artistIds": [] }),
        json!({ "name": "RescanFolders", "artistIds": [0] }),
        json!({ "name": "RescanFolders", "artistIds": [-1] }),
        json!({ "name": "RescanFolders", "artistIds": [10, 20] }),
        json!({ "name": "RescanFolders", "artistIds": [10], "folders": ["/music"] }),
        json!({ "name": "RescanFolders", "artistIds": [10], "folders": ["/music/Aphex Twin"] }),
        json!({ "name": "RescanFolders", "artistIds": [10], "addNewArtists": true }),
        json!({ "name": "RescanFolders", "artistIds": [10], "unknownField": true }),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/lidarr/api/v1/command")
                    .header("x-api-key", "lidarr-key")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(bad_body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{bad_body}");
    }

    // Duplicate Idempotency-Key header, blank/whitespace/oversized Idempotency-Key denied.
    let dup_idem = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/lidarr/api/v1/command")
                .header("x-api-key", "lidarr-key")
                .header("idempotency-key", "k1")
                .header("idempotency-key", "k2")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "name": "RescanFolders", "artistIds": [10] }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dup_idem.status(), StatusCode::BAD_REQUEST);

    for bad_key in ["", "   ", "has space", &"a".repeat(512)] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/lidarr/api/v1/command")
                    .header("x-api-key", "lidarr-key")
                    .header("idempotency-key", bad_key)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "name": "RescanFolders", "artistIds": [10] }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "bad key: {bad_key:?}"
        );
    }

    // Duplicate X-Api-Key header denied.
    let dup_api_key = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/lidarr/api/v1/command")
                .header("x-api-key", "lidarr-key")
                .header("x-api-key", "lidarr-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dup_api_key.status(), StatusCode::UNAUTHORIZED);

    // Unsupported query params and malformed command IDs denied.
    for bad_uri in [
        "/lidarr/api/v1/command?unknown=1",
        "/lidarr/api/v1/command/1?unknown=1",
        "/lidarr/api/v1/command/0",
        "/lidarr/api/v1/command/-1",
        "/lidarr/api/v1/command/abc",
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(bad_uri)
                    .header("x-api-key", "lidarr-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{bad_uri}");
    }

    let post_bad_query = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/lidarr/api/v1/command?unknown=1")
                .header("x-api-key", "lidarr-key")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "name": "RescanFolders", "artistIds": [10] }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(post_bad_query.status(), StatusCode::BAD_REQUEST);
    assert!(ctrl.command_execute_calls().is_empty());
}

#[tokio::test]
async fn lidarr_compat_rescan_idempotency_key_replay_and_rebind_conflict() {
    let ctrl = Arc::new(MockMusicControl::new(true));
    let app = app_with_lidarr_rescan(
        true,
        true,
        Some("lidarr-key"),
        Some("admin-key"),
        Arc::clone(&ctrl),
    );
    let raw_key = "rescan-artist-10-idem-key";

    let first = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/lidarr/api/v1/command")
                .header("x-api-key", "lidarr-key")
                .header("idempotency-key", raw_key)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "name": "RescanFolders", "artistIds": [10] }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::CREATED);
    assert!(first.headers().get("idempotency-key").is_none());
    let first_json = read_json(first).await;
    assert!(!first_json.to_string().contains(raw_key));
    let first_id = first_json["id"].as_u64().expect("first command id");

    let replay = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/lidarr/api/v1/command")
                .header("x-api-key", "lidarr-key")
                .header("idempotency-key", raw_key)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "name": "RescanFolders", "artistIds": [10] }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(replay.status().is_success());
    let replay_json = read_json(replay).await;
    assert_eq!(replay_json["id"].as_u64(), Some(first_id));

    let rebind = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/lidarr/api/v1/command")
                .header("x-api-key", "lidarr-key")
                .header("idempotency-key", raw_key)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "name": "RescanFolders", "artistIds": [20] }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rebind.status(), StatusCode::FORBIDDEN);
    assert!(rebind.headers().get("idempotency-key").is_none());
    let rebind_body = axum::body::to_bytes(rebind.into_body(), 512 * 1024)
        .await
        .unwrap();
    let rebind_text = String::from_utf8_lossy(&rebind_body);
    assert!(!rebind_text.contains(raw_key));
    assert!(!rebind_text.contains("/music/Boards of Canada"));
    assert!(!rebind_text.contains("Boards of Canada"));
    assert!(!rebind_text.contains(&first_id.to_string()));
    assert!(!rebind_text.contains("10"));
    assert!(!rebind_text.contains("20"));

    let list_after = app
        .oneshot(
            Request::builder()
                .uri("/lidarr/api/v1/command")
                .header("x-api-key", "lidarr-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list_after.status(), StatusCode::OK);
    let list_json = read_json(list_after).await;
    assert_eq!(list_json.as_array().unwrap().len(), 1);
    assert_eq!(list_json[0]["id"].as_u64(), Some(first_id));
}

#[tokio::test]
async fn lidarr_compat_rescan_rebind_conflict_with_folder_hides_original_folder_and_id() {
    let ctrl = Arc::new(MockMusicControl::new(true));
    let app = app_with_lidarr_rescan(
        true,
        true,
        Some("lidarr-key"),
        Some("admin-key"),
        Arc::clone(&ctrl),
    );
    let raw_key = "rescan-artist-10-folder-idem-key";

    let first = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/lidarr/api/v1/command")
                .header("x-api-key", "lidarr-key")
                .header("idempotency-key", raw_key)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "name": "RescanFolders",
                        "artistIds": [10],
                        "folders": ["/music/Boards of Canada"]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::CREATED);
    let first_json = read_json(first).await;
    let first_id = first_json["id"].as_u64().expect("first command id");

    let rebind = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/lidarr/api/v1/command")
                .header("x-api-key", "lidarr-key")
                .header("idempotency-key", raw_key)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "name": "RescanFolders", "artistIds": [20] }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rebind.status(), StatusCode::FORBIDDEN);
    assert!(rebind.headers().get("idempotency-key").is_none());
    let rebind_body = axum::body::to_bytes(rebind.into_body(), 512 * 1024)
        .await
        .unwrap();
    let rebind_text = String::from_utf8_lossy(&rebind_body);
    assert!(!rebind_text.contains(raw_key));
    assert!(!rebind_text.contains("/music/Boards of Canada"));
    assert!(!rebind_text.contains("Boards of Canada"));
    assert!(!rebind_text.contains(&first_id.to_string()));
    assert!(!rebind_text.contains("10"));

    let list_after = app
        .oneshot(
            Request::builder()
                .uri("/lidarr/api/v1/command")
                .header("x-api-key", "lidarr-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list_after.status(), StatusCode::OK);
    let list_json = read_json(list_after).await;
    assert_eq!(list_json.as_array().unwrap().len(), 1);
    assert_eq!(list_json[0]["id"].as_u64(), Some(first_id));
}
