//! Local-only Lidarr v1 lookup handlers (`/api/v1/album/lookup` and `/api/v1/artist/lookup`).

use crate::{json_err, monarr_err_response, WebAppState};
use axum::extract::{OriginalUri, State};
use axum::http::header::HeaderName;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::Value;
use uuid::Uuid;

const MAX_LOOKUP_TERM_LEN: usize = 256;
const LOOKUP_SCOPE_HEADER: HeaderName = HeaderName::from_static("x-monarr-lookup-scope");
const LOOKUP_SCOPE_VALUE: HeaderValue = HeaderValue::from_static("catalog");

#[derive(Debug, Clone, PartialEq, Eq)]
enum LookupTerm {
    Uuid(Uuid),
    Text(String),
}

fn strip_lidarr_prefix(s: &str) -> Option<&str> {
    const PREFIX: &str = "lidarr:";
    if s.len() >= PREFIX.len()
        && s.is_char_boundary(PREFIX.len())
        && s[..PREFIX.len()].eq_ignore_ascii_case(PREFIX)
    {
        Some(&s[PREFIX.len()..])
    } else {
        None
    }
}

fn parse_lookup_term(raw: &str) -> Result<LookupTerm, Response> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "invalid term: must be non-empty",
        ));
    }
    if trimmed.len() > MAX_LOOKUP_TERM_LEN {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid term: exceeds max length of {MAX_LOOKUP_TERM_LEN} bytes"),
        ));
    }
    if trimmed.bytes().any(|b| b.is_ascii_control()) {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "invalid term: control characters are not allowed",
        ));
    }

    if let Some(rest) = strip_lidarr_prefix(trimmed) {
        let uuid = Uuid::parse_str(rest).map_err(|_| {
            json_err(
                StatusCode::BAD_REQUEST,
                "invalid lidarr: lookup term: expected valid UUID",
            )
        })?;
        return Ok(LookupTerm::Uuid(uuid));
    }

    if let Ok(uuid) = Uuid::parse_str(trimmed) {
        return Ok(LookupTerm::Uuid(uuid));
    }

    Ok(LookupTerm::Text(trimmed.to_lowercase()))
}

fn parse_lookup_query(uri: &OriginalUri) -> Result<LookupTerm, Response> {
    let mut raw_term: Option<String> = None;
    for (k, v) in url::form_urlencoded::parse(uri.0.query().unwrap_or_default().as_bytes()) {
        match k.as_ref() {
            "term" => {
                super::reject_duplicate_param(&raw_term, "term")?;
                raw_term = Some(v.into_owned());
            }
            _ => {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    "unsupported query parameter",
                ));
            }
        }
    }

    let Some(raw_term) = raw_term else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "missing required query parameter 'term'",
        ));
    };

    parse_lookup_term(&raw_term)
}

fn matches_uuid_field(item: &Value, field: &str, target: Uuid) -> bool {
    item.get(field)
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s.trim()).ok())
        == Some(target)
}

fn parse_optional_uuid_field(item: &Value, field: &str) -> Result<Option<Uuid>, ()> {
    let Some(val) = item.get(field) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(raw) = val.as_str() else {
        return Err(());
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    Uuid::parse_str(trimmed).map(Some).map_err(|_| ())
}

fn canonical_artist_uuid(item: &Value) -> Option<Uuid> {
    let mb_id = parse_optional_uuid_field(item, "mbId").ok()?;
    let foreign_id = parse_optional_uuid_field(item, "foreignArtistId").ok()?;
    match (mb_id, foreign_id) {
        (Some(mb), Some(foreign)) if mb != foreign => None,
        (mb, foreign) => mb.or(foreign),
    }
}

fn matches_album_uuid(item: &Value, target: Uuid) -> bool {
    matches_uuid_field(item, "foreignAlbumId", target)
}

fn matches_artist_uuid(item: &Value, target: Uuid) -> bool {
    canonical_artist_uuid(item) == Some(target)
}

fn matches_text_field(item: &Value, field: &str, needle_lower: &str) -> bool {
    item.get(field)
        .and_then(Value::as_str)
        .is_some_and(|s| s.to_lowercase().contains(needle_lower))
}

fn sanitize_lookup_resource(item: &mut Value) {
    if let Some(tracks) = item.get_mut("tracks").and_then(Value::as_array_mut) {
        for track in tracks {
            super::strip_internal_track_fields(track);
        }
    }
}

async fn run_local_lookup(
    st: WebAppState,
    uri: OriginalUri,
    array_key: &str,
    matches_uuid: fn(&Value, Uuid) -> bool,
    text_field: &str,
) -> Response {
    let term = match parse_lookup_query(&uri) {
        Ok(term) => term,
        Err(resp) => return resp,
    };

    let mut snapshot = match st.control.music_catalog_snapshot(None).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let mut items = match super::take_snapshot_array(&mut snapshot, array_key) {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    items.retain(|item| match &term {
        LookupTerm::Uuid(uuid) => matches_uuid(item, *uuid),
        LookupTerm::Text(needle) => matches_text_field(item, text_field, needle),
    });

    for item in &mut items {
        sanitize_lookup_resource(item);
    }

    let mut resp = Json(items).into_response();
    resp.headers_mut()
        .insert(LOOKUP_SCOPE_HEADER, LOOKUP_SCOPE_VALUE);
    resp
}

/// Local-only album lookup backed by `ControlPlane::music_catalog_snapshot(None)`.
pub(super) async fn albums(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    run_local_lookup(st, uri, "albums", matches_album_uuid, "title").await
}

/// Local-only artist lookup backed by `ControlPlane::music_catalog_snapshot(None)`.
pub(super) async fn artists(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    run_local_lookup(st, uri, "artists", matches_artist_uuid, "artistName").await
}

#[cfg(test)]
mod tests {
    use super::{
        albums, artists, canonical_artist_uuid, matches_artist_uuid, parse_lookup_query,
        LookupTerm, MAX_LOOKUP_TERM_LEN,
    };
    use crate::WebAppState;
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::extract::OriginalUri;
    use axum::http::{Request, StatusCode, Uri};
    use axum::routing::get;
    use axum::Router;
    use monarr_core::config::WebConfig;
    use monarr_core::{EventBus, ModuleDescriptor, ModuleId, MonarrError, Result};
    use monarr_kernel::ControlPlane;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;
    use uuid::Uuid;

    struct MockLookupControl {
        music_enabled: bool,
        snapshot_calls: Mutex<Vec<Option<u64>>>,
    }

    impl MockLookupControl {
        fn new(music_enabled: bool) -> Self {
            Self {
                music_enabled,
                snapshot_calls: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<Option<u64>> {
            self.snapshot_calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        }
    }

    #[async_trait]
    impl ControlPlane for MockLookupControl {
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

            Ok(json!({
                "artists": [
                    {
                        "id": 10,
                        "artistName": "Boards of Canada",
                        "mbId": "69158f97-4c07-4c4e-baf8-4e4ab1ed666e",
                        "monitored": true
                    },
                    {
                        "id": 20,
                        "artistName": "Aphex Twin",
                        "mbId": "f22942a1-6f70-4f48-866e-238cb2308fbd",
                        "monitored": true
                    }
                ],
                "albums": [
                    {
                        "id": 100,
                        "title": "Geogaddi",
                        "artistId": 10,
                        "foreignAlbumId": "a1111111-1111-1111-1111-111111111111",
                        "monitored": true,
                        "tracks": [
                            { "id": 3001, "title": "Ready Lets Go", "albumReleaseId": 1001 }
                        ]
                    },
                    {
                        "id": 200,
                        "title": "Selected Ambient Works 85-92",
                        "artistId": 20,
                        "foreignAlbumId": "b2222222-2222-2222-2222-222222222222",
                        "monitored": true
                    }
                ]
            }))
        }
    }

    fn test_router(control: Arc<MockLookupControl>) -> Router {
        let state = WebAppState {
            cfg: WebConfig::default(),
            control,
            mcp: None,
            events: EventBus::default(),
        };
        Router::new()
            .route("/api/v1/album/lookup", get(albums))
            .route("/api/v1/artist/lookup", get(artists))
            .with_state(state)
    }

    #[test]
    fn lookup_query_parsing_validates_bounds_prefix_and_mixed_params() {
        let uuid = Uuid::parse_str("69158f97-4c07-4c4e-baf8-4e4ab1ed666e").unwrap();

        let text_uri = OriginalUri(
            "/api/v1/artist/lookup?term=%20Boards%20"
                .parse::<Uri>()
                .unwrap(),
        );
        assert_eq!(
            parse_lookup_query(&text_uri).unwrap(),
            LookupTerm::Text("boards".to_string())
        );

        let bare_uuid_uri = OriginalUri(
            "/api/v1/artist/lookup?term=69158F97-4C07-4C4E-BAF8-4E4AB1ED666E"
                .parse::<Uri>()
                .unwrap(),
        );
        assert_eq!(
            parse_lookup_query(&bare_uuid_uri).unwrap(),
            LookupTerm::Uuid(uuid)
        );

        let prefixed_uuid_uri = OriginalUri(
            "/api/v1/artist/lookup?term=lidarr:69158f97-4c07-4c4e-baf8-4e4ab1ed666e"
                .parse::<Uri>()
                .unwrap(),
        );
        assert_eq!(
            parse_lookup_query(&prefixed_uuid_uri).unwrap(),
            LookupTerm::Uuid(uuid)
        );

        let overlong = "a".repeat(MAX_LOOKUP_TERM_LEN + 1);
        for bad in [
            "/api/v1/album/lookup",
            "/api/v1/album/lookup?term=",
            "/api/v1/album/lookup?term=%20%20",
            "/api/v1/album/lookup?term=a&term=b",
            "/api/v1/album/lookup?term=geogaddi&artistId=10",
            "/api/v1/album/lookup?term=lidarr:",
            "/api/v1/album/lookup?term=lidarr:not-a-uuid",
            &format!("/api/v1/album/lookup?term={overlong}"),
        ] {
            let uri = OriginalUri(bad.parse::<Uri>().unwrap());
            let resp = parse_lookup_query(&uri).err().unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "uri={bad}");
        }
    }

    #[tokio::test]
    async fn lookup_denies_malformed_and_mixed_queries_before_snapshot() {
        let ctrl = Arc::new(MockLookupControl::new(true));
        let app = test_router(Arc::clone(&ctrl));

        for uri in [
            "/api/v1/album/lookup",
            "/api/v1/album/lookup?term=lidarr:bad-uuid",
            "/api/v1/artist/lookup?term=boards&mbId=69158f97-4c07-4c4e-baf8-4e4ab1ed666e",
        ] {
            let resp = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "uri={uri}");
        }

        assert!(ctrl.calls().is_empty());
    }

    #[tokio::test]
    async fn lookup_matches_text_and_uuid_tags_scope_and_strips_internal_track_fields() {
        let ctrl = Arc::new(MockLookupControl::new(true));
        let app = test_router(Arc::clone(&ctrl));

        let album_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/album/lookup?term=%20GEOGADDI%20")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(album_resp.status(), StatusCode::OK);
        assert_eq!(
            album_resp
                .headers()
                .get("x-monarr-lookup-scope")
                .and_then(|v| v.to_str().ok()),
            Some("catalog")
        );
        let album_bytes = axum::body::to_bytes(album_resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let albums_json: Value = serde_json::from_slice(&album_bytes).unwrap();
        let arr = albums_json.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["id"].as_u64(), Some(100));
        assert!(arr[0]["tracks"][0].get("albumReleaseId").is_none());

        let artist_resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/artist/lookup?term=lidarr:69158F97-4C07-4C4E-BAF8-4E4AB1ED666E")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(artist_resp.status(), StatusCode::OK);
        assert_eq!(
            artist_resp
                .headers()
                .get("x-monarr-lookup-scope")
                .and_then(|v| v.to_str().ok()),
            Some("catalog")
        );
        let artist_bytes = axum::body::to_bytes(artist_resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let artists_json: Value = serde_json::from_slice(&artist_bytes).unwrap();
        let artist_arr = artists_json.as_array().unwrap();
        assert_eq!(artist_arr.len(), 1);
        assert_eq!(
            artist_arr[0]["artistName"].as_str(),
            Some("Boards of Canada")
        );
        assert_eq!(ctrl.calls(), vec![None, None]);
    }

    #[test]
    fn artist_uuid_lookup_supports_mb_id_or_foreign_artist_id_and_fails_closed_on_conflict() {
        let primary = Uuid::parse_str("69158f97-4c07-4c4e-baf8-4e4ab1ed666e").unwrap();
        let other = Uuid::parse_str("f22942a1-6f70-4f48-866e-238cb2308fbd").unwrap();

        let mb_only = json!({ "mbId": primary.to_string() });
        assert_eq!(canonical_artist_uuid(&mb_only), Some(primary));
        assert!(matches_artist_uuid(&mb_only, primary));

        let foreign_only = json!({ "foreignArtistId": primary.to_string() });
        assert_eq!(canonical_artist_uuid(&foreign_only), Some(primary));
        assert!(matches_artist_uuid(&foreign_only, primary));

        let matching_both = json!({
            "mbId": primary.to_string(),
            "foreignArtistId": primary.to_string().to_uppercase(),
        });
        assert_eq!(canonical_artist_uuid(&matching_both), Some(primary));
        assert!(matches_artist_uuid(&matching_both, primary));

        let conflicting = json!({
            "mbId": primary.to_string(),
            "foreignArtistId": other.to_string(),
        });
        assert_eq!(canonical_artist_uuid(&conflicting), None);
        assert!(!matches_artist_uuid(&conflicting, primary));
        assert!(!matches_artist_uuid(&conflicting, other));

        let malformed = json!({
            "mbId": "not-a-uuid",
            "foreignArtistId": primary.to_string(),
        });
        assert_eq!(canonical_artist_uuid(&malformed), None);
        assert!(!matches_artist_uuid(&malformed, primary));
    }
}
