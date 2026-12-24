//! Sonarr/Radarr v3 settings endpoints against a control plane that stores what it is given.

use crate::{build_router, WebAppState};
use async_trait::async_trait;
use axum::body::{to_bytes, Body};
use axum::http::{header, Request, StatusCode};
use axum::Router;
use monarr_core::config::WebConfig;
use monarr_core::{
    EventBus, MediaKind, ModuleDescriptor, ModuleId, MonarrError, Result, SecretString,
};
use monarr_kernel::ControlPlane;
use monarr_scoring::{ArrQualityProfile, CustomFormat};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

/// Rows by table, written and read the way the real control plane does it.
#[derive(Default)]
struct SettingsControl {
    tables: Mutex<HashMap<&'static str, Vec<Value>>>,
}

impl SettingsControl {
    fn seed(&self, table: &'static str, rows: Value) {
        let rows = rows.as_array().unwrap().clone();
        self.tables.lock().unwrap().insert(table, rows);
    }

    fn rows(&self, table: &str) -> Vec<Value> {
        let tables = self.tables.lock().unwrap();
        tables.get(table).cloned().unwrap_or_default()
    }

    fn row(&self, table: &str, id: &str) -> Value {
        let rows = self.rows(table);
        rows.into_iter().find(|r| r["id"] == id).unwrap()
    }

    fn of_kind(&self, table: &str, kind: Option<MediaKind>) -> Vec<Value> {
        let mut rows = self.rows(table);
        rows.retain(|r| kind.is_none_or(|k| r["kind"] == k.as_str() || r["kind"] == "any"));
        rows
    }

    /// Replaces the whole row, as every upsert of the real control plane does.
    fn put(&self, table: &'static str, mut row: Value) -> Value {
        let mut tables = self.tables.lock().unwrap();
        let rows = tables.entry(table).or_default();
        if !row["id"].is_string() {
            row["id"] = json!(uuid::Uuid::new_v4().to_string());
        }
        match rows.iter_mut().find(|r| r["id"] == row["id"]) {
            Some(slot) => *slot = row.clone(),
            None => rows.push(row.clone()),
        }
        row
    }

    fn remove(&self, table: &'static str, id: &str) -> Value {
        let mut tables = self.tables.lock().unwrap();
        let rows = tables.entry(table).or_default();
        let before = rows.len();
        rows.retain(|r| r["id"] != id);
        json!({ "deleted": rows.len() < before })
    }

    fn quality_profiles_v3(&self, kind: MediaKind) -> Value {
        let formats: Vec<(u64, CustomFormat)> = self
            .of_kind("formats", Some(kind))
            .iter()
            .map(|r| {
                let id = r["id"].as_str().unwrap().to_string();
                let format = CustomFormat {
                    name: r["name"].as_str().unwrap().to_string(),
                    include_when_renaming: false,
                    specifications: Vec::new(),
                    default_score: None,
                    id: id.clone(),
                };
                (monarr_scoring::compat_row_id(&id), format)
            })
            .collect();
        let formats: Vec<(u64, &CustomFormat)> = formats.iter().map(|(n, f)| (*n, f)).collect();
        let rows = self.of_kind("profiles", Some(kind));
        rows.iter()
            .map(|r| {
                let id = r["id"].as_str().unwrap();
                ArrQualityProfile::from_canonical_or_legacy_json(
                    &r["profile_json"],
                    id,
                    r["name"].as_str().unwrap(),
                    kind,
                )
                .unwrap()
                .to_arr_v3_json(monarr_scoring::compat_row_id(id), &formats)
            })
            .collect()
    }
}

#[async_trait]
impl ControlPlane for SettingsControl {
    async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
        Ok(())
    }
    async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
        Ok(())
    }
    async fn status_json(&self) -> Result<Value> {
        Ok(json!({ "ok": true }))
    }
    async fn list_modules(&self) -> Vec<ModuleDescriptor> {
        Vec::new()
    }
    async fn toggle_module(&self, _id: ModuleId, _on: bool) -> Result<ModuleDescriptor> {
        Err(MonarrError::ModuleUnavailable("mock".into()))
    }
    async fn get_redacted_config(&self) -> Result<Value> {
        Ok(json!({}))
    }
    async fn patch_config(&self, _patch: Value) -> Result<Value> {
        Ok(json!({}))
    }
    async fn arr_compat_tags(&self, _domain: &str) -> Result<Value> {
        Ok(json!([{ "id": 7, "label": "4k" }, { "id": 8, "label": "anime" }]))
    }
    async fn list_indexers(&self) -> Result<Value> {
        Ok(json!({ "indexers": self.rows("indexers") }))
    }

    async fn custom_formats_list(&self, kind: Option<MediaKind>) -> Result<Value> {
        Ok(json!(self.of_kind("formats", kind)))
    }
    async fn arr_compat_custom_formats(&self, kind: MediaKind) -> Result<Value> {
        let mut rows = self.of_kind("formats", Some(kind));
        for row in &mut rows {
            row["id"] = json!(monarr_scoring::compat_row_id(row["id"].as_str().unwrap()));
        }
        Ok(json!(rows))
    }
    async fn custom_format_upsert(&self, req: Value) -> Result<Value> {
        Ok(self.put("formats", req))
    }
    async fn delete_custom_format(&self, id: &str) -> Result<Value> {
        Ok(self.remove("formats", id))
    }

    async fn quality_profiles_list(&self, kind: Option<MediaKind>) -> Result<Value> {
        Ok(json!(self.of_kind("profiles", kind)))
    }
    async fn radarr_compat_quality_profiles(&self) -> Result<Value> {
        Ok(self.quality_profiles_v3(MediaKind::Movie))
    }
    async fn sonarr_compat_quality_profiles(&self) -> Result<Value> {
        Ok(self.quality_profiles_v3(MediaKind::Tv))
    }
    async fn quality_profile_upsert(&self, req: Value) -> Result<Value> {
        let kind = MediaKind::parse(req["kind"].as_str().unwrap_or("tv")).unwrap();
        let name = req["name"].as_str().unwrap().to_string();
        let id = req["id"]
            .as_str()
            .map_or_else(|| format!("monarr:{}:{name}", kind.as_str()), Into::into);
        let raw = req.get("profile_json").unwrap_or(&req);
        let profile = ArrQualityProfile::from_canonical_or_legacy_json(raw, &id, &name, kind)
            .map_err(MonarrError::Parse)?;
        Ok(self.put(
            "profiles",
            json!({ "id": id, "name": name, "kind": kind.as_str(), "profile_json": profile }),
        ))
    }
    async fn delete_quality_profile(&self, id: &str, _reassign_to: Option<&str>) -> Result<Value> {
        Ok(self.remove("profiles", id))
    }

    async fn delay_profiles_list(&self, kind: Option<MediaKind>) -> Result<Value> {
        Ok(json!(self.of_kind("delays", kind)))
    }
    async fn upsert_delay_profile(&self, req: Value) -> Result<Value> {
        Ok(self.put("delays", req))
    }
    async fn delete_delay_profile(&self, id: &str) -> Result<Value> {
        Ok(self.remove("delays", id))
    }
    async fn release_profiles_list(&self, kind: Option<MediaKind>) -> Result<Value> {
        Ok(json!(self.of_kind("releases", kind)))
    }
    async fn upsert_release_profile(&self, req: Value) -> Result<Value> {
        Ok(self.put("releases", req))
    }

    async fn list_import_lists(&self, kind: Option<MediaKind>) -> Result<Value> {
        Ok(json!({ "items": self.of_kind("lists", kind) }))
    }
    async fn upsert_import_list(&self, req: Value) -> Result<Value> {
        const PROVIDERS: [&str; 7] = [
            "trakt",
            "tmdb",
            "imdb",
            "mdblist",
            "plex_watchlist",
            "rss",
            "stevenlu",
        ];
        if !PROVIDERS.contains(&req["provider"].as_str().unwrap_or_default()) {
            return Err(MonarrError::Parse(
                "unsupported import list provider".into(),
            ));
        }
        Ok(self.put("lists", req))
    }

    async fn notification_list_channels(&self) -> Result<Value> {
        Ok(json!({ "channels": self.rows("channels") }))
    }
    async fn notification_upsert_channel(&self, req: Value) -> Result<Value> {
        Ok(self.put("channels", req))
    }
}

fn settings_app() -> (Arc<SettingsControl>, Router) {
    let control = Arc::new(SettingsControl::default());
    let state = WebAppState {
        cfg: WebConfig {
            auth_token: Some(SecretString::new("adm-tok")),
            enable_sonarr_compat: true,
            enable_radarr_compat: true,
            ..Default::default()
        },
        control: control.clone(),
        mcp: None,
        events: EventBus::default(),
    };
    (control, build_router(state, None))
}

async fn send(app: &Router, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(path)
        .header("x-api-key", "adm-tok")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn get(app: &Router, path: &str) -> Value {
    let (status, body) = send(app, "GET", path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "GET {path}: {body}");
    body
}

/// Ids in a listing by name.
fn ids_by_name(listing: &Value) -> HashMap<String, u64> {
    listing
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["name"].as_str().unwrap().to_string(),
                r["id"].as_u64().unwrap(),
            )
        })
        .collect()
}

fn format_row(id: &str, name: &str, kind: &str) -> Value {
    json!({
        "id": id,
        "name": name,
        "kind": kind,
        "include_when_renaming": false,
        "specs_json": [],
    })
}

#[tokio::test]
async fn custom_format_ids_survive_deletes_and_never_hit_another_row() {
    for (app_name, kind) in [("sonarr", "tv"), ("radarr", "movie")] {
        let (control, app) = settings_app();
        control.seed(
            "formats",
            json!([
                format_row(
                    "trash:496f355514737f7d83bf7aa4d24f8169",
                    "TrueHD Atmos",
                    kind
                ),
                format_row("0b7c3f0e-5d3c-4d7e-9c55-0f3a4f1f2a11", "Own Format", kind),
                format_row("trash:0f12c086e289cf966fa5948eac571f44", "Hybrid", kind),
                format_row(&format!("monarr:cf:{kind}:12"), "Imported", kind),
            ]),
        );
        let base = format!("/{app_name}/api/v3/customformat");
        let before = ids_by_name(&get(&app, &base).await);
        assert_eq!(before["Imported"], 12);
        assert!(before.values().all(|&id| id <= i32::MAX as u64));
        for (name, id) in &before {
            assert_eq!(get(&app, &format!("{base}/{id}")).await["name"], **name);
        }

        let gone = format!("{base}/{}", before["TrueHD Atmos"]);
        let (status, _) = send(&app, "DELETE", &gone, Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        let mut expected = before.clone();
        expected.remove("TrueHD Atmos");
        assert_eq!(ids_by_name(&get(&app, &base).await), expected);

        // Neither the id that is gone nor one that never existed reaches another row.
        let rows = control.rows("formats");
        for path in [gone, format!("{base}/999")] {
            for method in ["GET", "PUT", "DELETE"] {
                let body = json!({ "name": "X", "specifications": [] });
                let (status, _) = send(&app, method, &path, body).await;
                assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}");
            }
        }
        assert_eq!(control.rows("formats"), rows);

        // Two rows with the same numeric suffix: refuse instead of picking one.
        control.seed(
            "formats",
            json!([
                format_row("a:7", "First", kind),
                format_row("b:7", "Second", kind)
            ]),
        );
        for method in ["GET", "PUT", "DELETE"] {
            let body = json!({ "name": "X", "specifications": [] });
            let (status, _) = send(&app, method, &format!("{base}/7"), body).await;
            assert_eq!(status, StatusCode::CONFLICT, "{method} {base}/7");
        }
        assert_eq!(control.rows("formats").len(), 2);
    }
}

#[tokio::test]
async fn quality_profile_round_trip_keeps_each_score_on_its_format() {
    for (app_name, kind) in [("sonarr", MediaKind::Tv), ("radarr", MediaKind::Movie)] {
        let (control, app) = settings_app();
        let k = kind.as_str();
        control.seed(
            "formats",
            json!([
                format_row("trash:496f355514737f7d83bf7aa4d24f8169", "TrueHD Atmos", k),
                format_row("0b7c3f0e-5d3c-4d7e-9c55-0f3a4f1f2a11", "Own Format", k),
                format_row("trash:0f12c086e289cf966fa5948eac571f44", "Hybrid", k),
            ]),
        );
        let mut profile = ArrQualityProfile::preset("uhd-remux", kind);
        profile.format_scores = [
            ("trash:496f355514737f7d83bf7aa4d24f8169".to_string(), 100),
            ("trash:0f12c086e289cf966fa5948eac571f44".to_string(), -50),
        ]
        .into_iter()
        .collect();
        let row = |id: String, name: &str| {
            let profile = ArrQualityProfile {
                name: name.to_string(),
                ..profile.clone()
            };
            json!({ "id": id, "name": name, "kind": k, "profile_json": profile })
        };
        control.seed(
            "profiles",
            json!([
                row(format!("{app_name}:4"), "Imported"),
                row(format!("monarr:{k}:own"), "Own"),
            ]),
        );
        let base = format!("/{app_name}/api/v3/qualityprofile");
        let ids = ids_by_name(&get(&app, &base).await);
        let own = monarr_scoring::compat_row_id(&format!("monarr:{k}:own"));
        assert_eq!((ids["Imported"], ids["Own"]), (4, own));

        // One format is gone, so positions shift; then the listing goes back unchanged but for one
        // score.
        control.remove("formats", "0b7c3f0e-5d3c-4d7e-9c55-0f3a4f1f2a11");
        for (name, id) in &ids {
            let path = format!("{base}/{id}");
            let mut dto = get(&app, &path).await;
            assert_eq!(dto["name"], **name);
            let items = dto["formatItems"].as_array_mut().unwrap();
            assert_eq!(items.len(), 2);
            let hybrid = items.iter_mut().find(|i| i["name"] == "Hybrid").unwrap();
            assert_eq!(hybrid["score"], -50);
            hybrid["score"] = json!(0);
            let sent = items.clone();
            // Clients also send zeros for formats they still know from an earlier listing.
            items.push(json!({ "format": 999, "name": "Gone", "score": 0 }));
            let (status, saved) = send(&app, "PUT", &path, dto.clone()).await;
            assert_eq!(status, StatusCode::OK, "{saved}");
            assert_eq!(saved["id"], *id);
            assert_eq!(get(&app, &path).await["formatItems"], json!(sent));

            // A score for a format that does not exist cannot be kept, so it is refused.
            dto["formatItems"][2]["score"] = json!(25);
            let (status, _) = send(&app, "PUT", &path, dto).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
        assert_eq!(control.rows("profiles").len(), 2);

        for method in ["GET", "PUT", "DELETE"] {
            let body = json!({ "name": "X", "cutoff": 1, "items": [] });
            let (status, _) = send(&app, method, &format!("{base}/55"), body).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method}");
        }
        let (status, _) = send(&app, "DELETE", &format!("{base}/{own}"), Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(control.rows("profiles")[0]["name"], "Imported");
        assert_eq!(control.rows("profiles").len(), 1);
    }
}

#[tokio::test]
async fn delay_profile_writes_use_the_engine_format_and_keep_omitted_fields() {
    for (app_name, kind) in [("sonarr", MediaKind::Tv), ("radarr", MediaKind::Movie)] {
        let (control, app) = settings_app();
        let base = format!("/{app_name}/api/v3/delayprofile");
        let (status, created) = send(
            &app,
            "POST",
            &base,
            json!({
                "enableUsenet": true,
                "enableTorrent": true,
                "preferredProtocol": "torrent",
                "usenetDelay": 15,
                "torrentDelay": 60,
                "bypassIfHighestQuality": true,
                "order": 2,
                "tags": [7],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(created["tags"], json!([7]));
        let engine = |row: &Value| -> monarr_scoring::DelayProfile {
            serde_json::from_value(row["profile_json"].clone()).unwrap()
        };
        let stored = control.rows("delays")[0].clone();
        let dp = engine(&stored);
        assert_eq!((dp.usenet_delay_mins, dp.torrent_delay_mins), (15, 60));
        assert_eq!((dp.kind, dp.order), (kind, 2));
        assert_eq!(dp.tags, ["4k"]);

        // Fields the client leaves out stay as they are.
        let path = format!("{base}/{}", created["id"]);
        let (status, _) = send(&app, "PUT", &path, json!({ "torrentDelay": 5 })).await;
        assert_eq!(status, StatusCode::OK);
        let dp = engine(&control.rows("delays")[0]);
        assert_eq!((dp.usenet_delay_mins, dp.torrent_delay_mins), (15, 5));
        assert_eq!(dp.tags, ["4k"]);
        assert_eq!(dp.order, 2);

        let before = control.rows("delays");
        for bad in [
            json!({ "torrentDelay": "soon" }),
            json!({ "tags": [99] }),
            json!({ "order": "first" }),
        ] {
            let (status, _) = send(&app, "PUT", &path, bad.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
        }
        assert_eq!(control.rows("delays"), before);

        // Moving a profile to the front changes what the engine sorts by.
        send(&app, "POST", &base, json!({ "name": "B", "order": 3 })).await;
        let second = &control.rows("delays")[1];
        let second_id = second["id"].as_str().unwrap().to_string();
        let move_first = format!(
            "{base}/reorder/{}?after=0",
            monarr_scoring::compat_row_id(&second_id)
        );
        let (status, listed) = send(&app, "PUT", &move_first, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        let first = control.row("delays", stored["id"].as_str().unwrap());
        let second = control.row("delays", &second_id);
        assert!(engine(&second).order < engine(&first).order);
        assert_eq!(engine(&second).order as i64, second["order_index"]);
        assert_eq!(engine(&first).tags, ["4k"]);
    }
}

#[tokio::test]
async fn release_profile_writes_keep_tags_and_indexer() {
    for app_name in ["sonarr", "radarr"] {
        let (control, app) = settings_app();
        control.seed("indexers", json!([{ "id": "idx-alpha", "name": "Alpha" }]));
        let indexer = monarr_scoring::compat_row_id("idx-alpha");
        let base = format!("/{app_name}/api/v3/releaseprofile");
        let (status, created) = send(
            &app,
            "POST",
            &base,
            json!({
                "name": "No CAM",
                "enabled": true,
                "required": ["x265"],
                "ignored": ["CAM"],
                "indexerId": indexer,
                "tags": [8],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(created["indexerId"], indexer);
        assert_eq!(created["tags"], json!([8]));

        let path = format!("{base}/{}", created["id"]);
        let (status, updated) = send(&app, "PUT", &path, json!({ "ignored": ["TS"] })).await;
        assert_eq!(status, StatusCode::OK, "{updated}");
        let rp: monarr_scoring::ReleaseProfile =
            serde_json::from_value(control.rows("releases")[0]["profile_json"].clone()).unwrap();
        assert_eq!(rp.required, ["x265"]);
        assert_eq!(rp.ignored, ["TS"]);
        assert_eq!(rp.indexer_ids, ["idx-alpha"]);
        assert_eq!(rp.tags, ["anime"]);

        for bad in [
            json!({ "indexerId": 12345 }),
            json!({ "enabled": "maybe" }),
            json!({ "tags": [99] }),
        ] {
            let (status, _) = send(&app, "PUT", &path, bad.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
        }
    }
}

#[tokio::test]
async fn import_list_schema_names_work_and_updates_keep_the_stored_settings() {
    let (control, app) = settings_app();
    for (path, implementation, fields, provider, config) in [
        (
            "/radarr/api/v3/importlist",
            "TMDbListImport",
            json!([{ "name": "listId", "value": "8136" }]),
            "tmdb",
            json!({ "endpoint": "list/8136" }),
        ),
        (
            "/radarr/api/v3/importlist",
            "TraktListImport",
            json!([{ "name": "username", "value": "Jo Doe" }, { "name": "listname", "value": "Best of" }]),
            "trakt",
            json!({ "endpoint": "users/jo-doe/lists/best-of/items" }),
        ),
        (
            "/radarr/api/v3/importlist",
            "IMDbListImport",
            json!([{ "name": "listId", "value": "ls001" }]),
            "imdb",
            json!({ "list_id": "ls001" }),
        ),
        (
            "/radarr/api/v3/importlist",
            "RSSImport",
            json!([{ "name": "link", "value": "https://feed.example/rss" }]),
            "rss",
            json!({ "url": "https://feed.example/rss" }),
        ),
        (
            "/sonarr/api/v3/importlist",
            "rss_feed",
            json!([{ "name": "url", "value": "https://feed.example/tv" }]),
            "rss",
            json!({ "url": "https://feed.example/tv" }),
        ),
        (
            "/sonarr/api/v3/importlist",
            "trakt_list",
            json!([{ "name": "listname", "value": "jo/shows" }]),
            "trakt",
            json!({ "endpoint": "users/jo/lists/shows/items" }),
        ),
        (
            "/sonarr/api/v3/importlist",
            "imdb_list",
            json!([{ "name": "listId", "value": "ls002" }]),
            "imdb",
            json!({ "list_id": "ls002" }),
        ),
        (
            "/sonarr/api/v3/importlist",
            "plex_watchlist",
            json!([]),
            "plex_watchlist",
            json!({}),
        ),
    ] {
        let body = json!({
            "name": implementation,
            "implementation": implementation,
            "rootFolderPath": "/media/x",
            "fields": fields,
        });
        let (status, created) = send(&app, "POST", path, body).await;
        assert_eq!(status, StatusCode::CREATED, "{implementation}: {created}");
        let row = control.rows("lists").pop().unwrap();
        assert_eq!(row["provider"], provider);
        assert_eq!(row["config_json"], config);
    }
    let count = control.rows("lists").len();
    for body in [
        json!({ "name": "A", "implementation": "SimklImport", "rootFolderPath": "/media/x" }),
        json!({ "name": "A", "implementation": "RSSImport", "rootFolderPath": "/media/x" }),
        json!({ "name": "A", "implementation": "TMDbListImport", "rootFolderPath": "/media/x" }),
    ] {
        let (status, _) = send(&app, "POST", "/radarr/api/v3/importlist", body.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    assert_eq!(control.rows("lists").len(), count);

    for (app_name, kind) in [("sonarr", "tv"), ("radarr", "movie")] {
        let stored = json!({
            "id": "0b7c3f0e-5d3c-4d7e-9c55-0f3a4f1f2a11",
            "name": "Feed",
            "kind": kind,
            "provider": "rss",
            "enabled": true,
            "enable_auto_add": false,
            "search_on_add": true,
            "monitor_mode": "future",
            "quality_profile": "UHD",
            "root_path": "/media/x",
            "tags": ["4k", "no-tag-row"],
            "config_json": { "url": "https://feed.example/rss?apikey=s3cretkey", "extra": 1 },
            "vault_secret_key": "import.feed",
            "sync_interval_secs": 900,
        });
        control.seed("lists", json!([stored]));
        let id = monarr_scoring::compat_row_id(stored["id"].as_str().unwrap());
        let base = format!("/{app_name}/api/v3/importlist");
        let path = format!("{base}/{id}");

        let mut dto = get(&app, &path).await;
        assert!(!dto.to_string().contains("s3cretkey"), "{dto}");
        assert_eq!(dto["tags"], json!([7]));
        // What a client reads and sends back changes nothing, the hidden secret included.
        let (status, answer) = send(&app, "PUT", &path, dto.clone()).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(control.rows("lists")[0], stored);

        dto["name"] = json!("Renamed");
        send(&app, "PUT", &path, dto).await;
        let bulk = json!({ "ids": [id], "enableAuto": true });
        let (status, answer) = send(&app, "PUT", &format!("{base}/bulk"), bulk).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert!(!answer.to_string().contains("s3cretkey"), "{answer}");
        let mut expected = stored.clone();
        expected["name"] = json!("Renamed");
        expected["enable_auto_add"] = json!(true);
        assert_eq!(control.rows("lists")[0], expected);

        let (status, _) = send(&app, "PUT", &format!("{base}/5"), json!({ "name": "X" })).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(control.rows("lists").len(), 1);
    }
}

#[tokio::test]
async fn notification_writes_store_engine_events_and_keep_hidden_settings() {
    for app_name in ["sonarr", "radarr"] {
        let (control, app) = settings_app();
        let base = format!("/{app_name}/api/v3/notification");
        let (status, created) = send(
            &app,
            "POST",
            &base,
            json!({
                "name": "Hook",
                "implementation": "Webhook",
                "onGrab": true,
                "onDownload": true,
                "onHealthIssue": true,
                "fields": [{ "name": "url", "value": "https://hooks.example/a?token=s3cret" }],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(
            control.rows("channels")[0]["events"],
            json!(["media_grabbed", "file_imported", "health_warning"])
        );
        assert_eq!(created["onGrab"], true);
        assert_eq!(created["onUpgrade"], false);

        // `grab` is a name earlier versions stored, `transfer_failed` has no switch, and the
        // target is what the real control plane keeps of a sealed URL.
        let stored = json!({
            "id": "ch:9",
            "name": "Ops",
            "kind": "webhook",
            "target": "https://hooks.example/a?token=REDACTED",
            "enabled": true,
            "events": ["grab", "transfer_failed"],
            "config_json": { "username": "monarr" },
            "rate_limit_rpm": 5,
            "min_severity": "warning",
            "include_tags": ["4k"],
        });
        control.seed("channels", json!([stored]));
        let path = format!("{base}/9");
        let mut dto = get(&app, &path).await;
        assert_eq!(dto["onGrab"], true);
        assert_eq!(dto["onDownload"], false);
        let (status, answer) = send(&app, "PUT", &path, dto.clone()).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(control.rows("channels")[0], stored);

        dto["onDownload"] = json!(true);
        send(&app, "PUT", &path, dto.clone()).await;
        let mut expected = stored.clone();
        expected["events"] = json!(["transfer_failed", "media_grabbed", "file_imported"]);
        assert_eq!(control.rows("channels")[0], expected);

        // No events means all events to the engine, so switching everything off disables it.
        let mut only_grab = stored.clone();
        only_grab["events"] = json!(["media_grabbed"]);
        control.seed("channels", json!([only_grab]));
        send(&app, "PUT", &path, json!({ "onGrab": false })).await;
        let row = &control.rows("channels")[0];
        assert_eq!(
            (&row["enabled"], &row["events"]),
            (&json!(false), &json!([]))
        );

        let redacted = json!({
            "name": "New",
            "onGrab": true,
            "fields": [{ "name": "url", "value": "https://hooks.example/a?token=REDACTED" }],
        });
        let (status, _) = send(&app, "POST", &base, redacted).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = send(&app, "PUT", &format!("{base}/77"), dto).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}
