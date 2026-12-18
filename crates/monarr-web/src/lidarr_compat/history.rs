//! Native Lidarr v1 history handlers (`/api/v1/history`, `/since`, `/artist`).

use super::reject_duplicate_param;
use crate::{json_err, monarr_err_response, WebAppState};
use axum::extract::{OriginalUri, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use monarr_core::{lidarr_history_event_name, LidarrHistoryQuery};

const DEFAULT_PAGE: u32 = 1;
const DEFAULT_PAGE_SIZE: u32 = 10;
const MAX_PAGE_SIZE: u32 = 1000;
const MAX_FILTER_ITEMS: usize = 1024;
const MAX_DOWNLOAD_ID_LEN: usize = 256;

const LIDARR_EVENT_TYPES: &[&str] = &[
    "unknown",
    "grabbed",
    "artistFolderImported",
    "trackFileImported",
    "downloadFailed",
    "trackFileDeleted",
    "trackFileRenamed",
    "albumImportIncomplete",
    "downloadImported",
    "trackFileRetagged",
    "downloadIgnored",
];

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_strict(raw: &str) -> Result<String, Response> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                if i + 2 >= bytes.len() {
                    return Err(json_err(
                        StatusCode::BAD_REQUEST,
                        "malformed percent-encoding in query parameter",
                    ));
                }
                let hi = hex_nibble(bytes[i + 1]).ok_or_else(|| {
                    json_err(
                        StatusCode::BAD_REQUEST,
                        "malformed percent-encoding in query parameter",
                    )
                })?;
                let lo = hex_nibble(bytes[i + 2]).ok_or_else(|| {
                    json_err(
                        StatusCode::BAD_REQUEST,
                        "malformed percent-encoding in query parameter",
                    )
                })?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out)
        .map_err(|_| json_err(StatusCode::BAD_REQUEST, "non-UTF-8 query parameter"))
}

fn split_query_pairs(raw_query: Option<&str>) -> Result<Vec<(String, String)>, Response> {
    let Some(raw) = raw_query.filter(|s| !s.is_empty()) else {
        return Ok(Vec::new());
    };
    let mut pairs = Vec::new();
    for part in raw.split('&') {
        if part.is_empty() {
            continue;
        }
        let (raw_k, raw_v) = part.split_once('=').unwrap_or((part, ""));
        let key = percent_decode_strict(raw_k)?;
        if key.is_empty() {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                "empty query parameter name",
            ));
        }
        let val = percent_decode_strict(raw_v)?;
        pairs.push((key, val));
    }
    Ok(pairs)
}

fn parse_positive_i32_canonical(raw: &str, label: &str) -> Result<u64, Response> {
    if raw.is_empty() || raw.starts_with('0') || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid {label}: expected positive int32"),
        ));
    }
    let parsed = raw.parse::<i32>().map_err(|_| {
        json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid {label}: expected positive int32"),
        )
    })?;
    if parsed <= 0 {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid {label}: expected positive int32"),
        ));
    }
    Ok(parsed as u64)
}

fn parse_bool_no_echo(raw: &str, label: &str) -> Result<bool, Response> {
    if raw.eq_ignore_ascii_case("true") {
        Ok(true)
    } else if raw.eq_ignore_ascii_case("false") {
        Ok(false)
    } else {
        Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid {label}: expected boolean"),
        ))
    }
}

fn parse_rfc3339_tz(raw: &str, label: &str) -> Result<DateTime<Utc>, Response> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid {label}: expected RFC3339 date-time with timezone"),
        ));
    }
    DateTime::parse_from_rfc3339(trimmed)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|_| {
            json_err(
                StatusCode::BAD_REQUEST,
                format!("invalid {label}: expected RFC3339 date-time with timezone"),
            )
        })
}

fn parse_download_id(raw: &str) -> Result<String, Response> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_DOWNLOAD_ID_LEN
        || trimmed.bytes().any(|b| b.is_ascii_control())
    {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "invalid downloadId: expected non-empty printable string",
        ));
    }
    Ok(trimmed.to_string())
}

fn normalize_event_type_token(raw: &str) -> Result<&'static str, Response> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "invalid eventType: unsupported event type",
        ));
    }
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        if trimmed.len() > 1 && trimmed.starts_with('0') {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                "invalid eventType: unsupported event type",
            ));
        }
        let code = trimmed.parse::<u32>().map_err(|_| {
            json_err(
                StatusCode::BAD_REQUEST,
                "invalid eventType: unsupported event type",
            )
        })?;
        return lidarr_history_event_name(code).ok_or_else(|| {
            json_err(
                StatusCode::BAD_REQUEST,
                "invalid eventType: unsupported event type",
            )
        });
    }
    LIDARR_EVENT_TYPES
        .iter()
        .copied()
        .find(|name| name.eq_ignore_ascii_case(trimmed))
        .ok_or_else(|| {
            json_err(
                StatusCode::BAD_REQUEST,
                "invalid eventType: unsupported event type",
            )
        })
}

fn parse_event_type_array(target: &mut Vec<String>, raw: &str) -> Result<(), Response> {
    if raw.is_empty() {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "invalid eventType: empty value",
        ));
    }
    for part in raw.split(',') {
        let canonical = normalize_event_type_token(part)?;
        if !target.iter().any(|existing| existing == canonical) {
            if target.len() >= MAX_FILTER_ITEMS {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    format!("too many eventType values (max {MAX_FILTER_ITEMS})"),
                ));
            }
            target.push(canonical.to_string());
        }
    }
    Ok(())
}

fn parse_id_array_canonical(target: &mut Vec<u64>, raw: &str, label: &str) -> Result<(), Response> {
    if raw.is_empty() {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid {label}: empty ID value"),
        ));
    }
    for part in raw.split(',') {
        let id = parse_positive_i32_canonical(part, label)?;
        if !target.contains(&id) {
            if target.len() >= MAX_FILTER_ITEMS {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    format!("too many {label} values (max {MAX_FILTER_ITEMS})"),
                ));
            }
            target.push(id);
        }
    }
    Ok(())
}

fn parse_sort_key(raw: &str) -> Result<(), Response> {
    if raw == "date" {
        Ok(())
    } else {
        Err(json_err(
            StatusCode::BAD_REQUEST,
            "unsupported sortKey: expected date",
        ))
    }
}

fn parse_sort_direction_ascending(raw: &str) -> Result<bool, Response> {
    if raw.eq_ignore_ascii_case("ascending") {
        Ok(true)
    } else if raw.eq_ignore_ascii_case("descending") {
        Ok(false)
    } else {
        Err(json_err(
            StatusCode::BAD_REQUEST,
            "unsupported sortDirection: expected ascending or descending",
        ))
    }
}

fn parse_list_query(raw_query: Option<&str>) -> Result<LidarrHistoryQuery, Response> {
    let mut page: Option<u32> = None;
    let mut page_size: Option<u32> = None;
    let mut sort_key_seen: Option<()> = None;
    let mut ascending: Option<bool> = None;
    let mut event_types: Vec<String> = Vec::new();
    let mut album_id: Option<u64> = None;
    let mut download_id: Option<String> = None;
    let mut artist_ids: Vec<u64> = Vec::new();
    let mut include_artist: Option<bool> = None;
    let mut include_album: Option<bool> = None;
    let mut include_track: Option<bool> = None;

    for (k, v) in split_query_pairs(raw_query)? {
        match k.as_str() {
            "page" => {
                reject_duplicate_param(&page, "page")?;
                let parsed = parse_positive_i32_canonical(&v, "page")?;
                page = Some(parsed as u32);
            }
            "pageSize" => {
                reject_duplicate_param(&page_size, "pageSize")?;
                let parsed = parse_positive_i32_canonical(&v, "pageSize")?;
                page_size = Some((parsed as u32).clamp(1, MAX_PAGE_SIZE));
            }
            "sortKey" => {
                reject_duplicate_param(&sort_key_seen, "sortKey")?;
                parse_sort_key(&v)?;
                sort_key_seen = Some(());
            }
            "sortDirection" => {
                reject_duplicate_param(&ascending, "sortDirection")?;
                ascending = Some(parse_sort_direction_ascending(&v)?);
            }
            "eventType" => {
                parse_event_type_array(&mut event_types, &v)?;
            }
            "albumId" => {
                reject_duplicate_param(&album_id, "albumId")?;
                album_id = Some(parse_positive_i32_canonical(&v, "albumId")?);
            }
            "downloadId" => {
                reject_duplicate_param(&download_id, "downloadId")?;
                download_id = Some(parse_download_id(&v)?);
            }
            "artistIds" => {
                parse_id_array_canonical(&mut artist_ids, &v, "artistIds")?;
            }
            "includeArtist" => {
                reject_duplicate_param(&include_artist, "includeArtist")?;
                include_artist = Some(parse_bool_no_echo(&v, "includeArtist")?);
            }
            "includeAlbum" => {
                reject_duplicate_param(&include_album, "includeAlbum")?;
                include_album = Some(parse_bool_no_echo(&v, "includeAlbum")?);
            }
            "includeTrack" => {
                reject_duplicate_param(&include_track, "includeTrack")?;
                include_track = Some(parse_bool_no_echo(&v, "includeTrack")?);
            }
            "quality" => {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    "unsupported query parameter: quality filtering is not supported",
                ));
            }
            _ => {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    "unsupported query parameter",
                ));
            }
        }
    }

    Ok(LidarrHistoryQuery {
        since: None,
        artist_ids,
        album_id,
        download_id,
        event_types,
        include_artist: include_artist.unwrap_or(false),
        include_album: include_album.unwrap_or(false),
        include_track: include_track.unwrap_or(false),
        ascending: ascending.unwrap_or(false),
        page: Some(page.unwrap_or(DEFAULT_PAGE)),
        page_size: page_size.unwrap_or(DEFAULT_PAGE_SIZE),
    })
}

fn parse_since_query(raw_query: Option<&str>) -> Result<LidarrHistoryQuery, Response> {
    let mut date: Option<DateTime<Utc>> = None;
    let mut event_type: Option<&'static str> = None;
    let mut include_artist: Option<bool> = None;
    let mut include_album: Option<bool> = None;
    let mut include_track: Option<bool> = None;

    for (k, v) in split_query_pairs(raw_query)? {
        match k.as_str() {
            "date" => {
                reject_duplicate_param(&date, "date")?;
                date = Some(parse_rfc3339_tz(&v, "date")?);
            }
            "eventType" => {
                reject_duplicate_param(&event_type, "eventType")?;
                event_type = Some(normalize_event_type_token(&v)?);
            }
            "includeArtist" => {
                reject_duplicate_param(&include_artist, "includeArtist")?;
                include_artist = Some(parse_bool_no_echo(&v, "includeArtist")?);
            }
            "includeAlbum" => {
                reject_duplicate_param(&include_album, "includeAlbum")?;
                include_album = Some(parse_bool_no_echo(&v, "includeAlbum")?);
            }
            "includeTrack" => {
                reject_duplicate_param(&include_track, "includeTrack")?;
                include_track = Some(parse_bool_no_echo(&v, "includeTrack")?);
            }
            _ => {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    "unsupported query parameter",
                ));
            }
        }
    }

    let Some(since) = date else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "missing required query parameter 'date'",
        ));
    };

    Ok(LidarrHistoryQuery {
        since: Some(since),
        artist_ids: Vec::new(),
        album_id: None,
        download_id: None,
        event_types: event_type.into_iter().map(str::to_string).collect(),
        include_artist: include_artist.unwrap_or(false),
        include_album: include_album.unwrap_or(false),
        include_track: include_track.unwrap_or(false),
        ascending: true,
        page: None,
        page_size: 0,
    })
}

fn parse_artist_query(raw_query: Option<&str>) -> Result<LidarrHistoryQuery, Response> {
    let mut artist_id: Option<u64> = None;
    let mut album_id: Option<u64> = None;
    let mut event_type: Option<&'static str> = None;
    let mut include_artist: Option<bool> = None;
    let mut include_album: Option<bool> = None;
    let mut include_track: Option<bool> = None;

    for (k, v) in split_query_pairs(raw_query)? {
        match k.as_str() {
            "artistId" => {
                reject_duplicate_param(&artist_id, "artistId")?;
                artist_id = Some(parse_positive_i32_canonical(&v, "artistId")?);
            }
            "albumId" => {
                reject_duplicate_param(&album_id, "albumId")?;
                album_id = Some(parse_positive_i32_canonical(&v, "albumId")?);
            }
            "eventType" => {
                reject_duplicate_param(&event_type, "eventType")?;
                event_type = Some(normalize_event_type_token(&v)?);
            }
            "includeArtist" => {
                reject_duplicate_param(&include_artist, "includeArtist")?;
                include_artist = Some(parse_bool_no_echo(&v, "includeArtist")?);
            }
            "includeAlbum" => {
                reject_duplicate_param(&include_album, "includeAlbum")?;
                include_album = Some(parse_bool_no_echo(&v, "includeAlbum")?);
            }
            "includeTrack" => {
                reject_duplicate_param(&include_track, "includeTrack")?;
                include_track = Some(parse_bool_no_echo(&v, "includeTrack")?);
            }
            _ => {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    "unsupported query parameter",
                ));
            }
        }
    }

    let Some(aid) = artist_id else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "missing required query parameter 'artistId'",
        ));
    };

    Ok(LidarrHistoryQuery {
        since: None,
        artist_ids: vec![aid],
        album_id,
        download_id: None,
        event_types: event_type.into_iter().map(str::to_string).collect(),
        include_artist: include_artist.unwrap_or(false),
        include_album: include_album.unwrap_or(false),
        include_track: include_track.unwrap_or(false),
        ascending: false,
        page: None,
        page_size: 0,
    })
}

pub(super) async fn list(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    let query = match parse_list_query(uri.0.query()) {
        Ok(q) => q,
        Err(resp) => return resp,
    };
    match st.control.lidarr_history(query).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn since(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    let query = match parse_since_query(uri.0.query()) {
        Ok(q) => q,
        Err(resp) => return resp,
    };
    match st.control.lidarr_history(query).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn artist(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    let query = match parse_artist_query(uri.0.query()) {
        Ok(q) => q,
        Err(resp) => return resp,
    };
    match st.control.lidarr_history(query).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{build_router, WebAppState};
    use async_trait::async_trait;
    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use monarr_core::config::WebConfig;
    use monarr_core::{EventBus, ModuleDescriptor, ModuleId, MonarrError, Result, SecretString};
    use monarr_kernel::ControlPlane;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    #[derive(Default)]
    struct MockHistoryControl {
        music_enabled: bool,
        queries: Mutex<Vec<LidarrHistoryQuery>>,
    }

    impl MockHistoryControl {
        fn new(music_enabled: bool) -> Self {
            Self {
                music_enabled,
                queries: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl ControlPlane for MockHistoryControl {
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
        async fn lidarr_history(&self, query: LidarrHistoryQuery) -> Result<Value> {
            if !self.music_enabled {
                return Err(MonarrError::ModuleDisabled(ModuleId::MediaMusic));
            }
            let is_paged = query.page.is_some();
            self.queries
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(query);
            if is_paged {
                Ok(json!({
                    "page": 1,
                    "pageSize": 10,
                    "sortKey": "date",
                    "sortDirection": "descending",
                    "totalRecords": 0,
                    "records": []
                }))
            } else {
                Ok(json!([]))
            }
        }
    }

    fn test_app(ctrl: Arc<MockHistoryControl>) -> axum::Router {
        let cfg = WebConfig {
            enable_lidarr_compat: true,
            lidarr_compat_api_key: Some(SecretString::new("lidarr-key".to_string())),
            ..Default::default()
        };
        build_router(
            WebAppState {
                cfg,
                control: ctrl,
                mcp: None,
                events: EventBus::new(16),
            },
            None,
        )
    }

    #[test]
    fn lidarr_history_list_defaults_and_full_filters() {
        let defaults = parse_list_query(None).unwrap();
        assert_eq!(defaults.page, Some(1));
        assert_eq!(defaults.page_size, 10);
        assert!(!defaults.ascending);
        assert!(defaults.artist_ids.is_empty());
        assert_eq!(defaults.album_id, None);
        assert_eq!(defaults.download_id, None);
        assert!(defaults.event_types.is_empty());
        assert!(!defaults.include_artist);
        assert!(!defaults.include_album);
        assert!(!defaults.include_track);

        let full = parse_list_query(Some(
            "page=2&pageSize=2500&sortKey=date&sortDirection=ascending&eventType=1,downloadImported&eventType=3&albumId=100&downloadId=dl-1&artistIds=10,20&artistIds=30&includeArtist=true&includeAlbum=true&includeTrack=true",
        ))
        .unwrap();
        assert_eq!(full.page, Some(2));
        assert_eq!(full.page_size, 1000);
        assert!(full.ascending);
        assert_eq!(
            full.event_types,
            vec![
                "grabbed".to_string(),
                "downloadImported".to_string(),
                "trackFileImported".to_string(),
            ]
        );
        assert_eq!(full.album_id, Some(100));
        assert_eq!(full.download_id.as_deref(), Some("dl-1"));
        assert_eq!(full.artist_ids, vec![10, 20, 30]);
        assert!(full.include_artist);
        assert!(full.include_album);
        assert!(full.include_track);
    }

    #[tokio::test]
    async fn lidarr_history_list_rejects_quality_duplicates_and_invalid_params_without_echo() {
        for bad in [
            "quality=FLAC-secret",
            "page=0",
            "page=01",
            "page=2147483648",
            "page=1&page=2",
            "pageSize=0",
            "sortKey=title",
            "sortDirection=sideways",
            "eventType=99",
            "eventType=01",
            "eventType=invalidEventToken",
            "eventType=",
            "albumId=-5",
            "artistIds=10,0",
            "downloadId=%20",
            "includeArtist=yes",
            "untrustedSecretKey=secretVal",
            "apikey=secret-api-key",
        ] {
            let err = parse_list_query(Some(bad)).err().unwrap();
            assert_eq!(err.status(), StatusCode::BAD_REQUEST, "query: {bad}");
            let body = to_bytes(err.into_body(), 64 * 1024).await.unwrap();
            let text = String::from_utf8_lossy(&body);
            assert!(!text.contains("FLAC-secret"));
            assert!(!text.contains("invalidEventToken"));
            assert!(!text.contains("untrustedSecretKey"));
            assert!(!text.contains("secretVal"));
            assert!(!text.contains("secret-api-key"));
        }
    }

    #[test]
    fn lidarr_history_since_requires_rfc3339_timezone_and_single_event_type() {
        let ok = parse_since_query(Some(
            "date=2026-12-01T12%3A00%3A00%2B02%3A00&eventType=8&includeArtist=true&includeAlbum=false&includeTrack=true",
        ))
        .unwrap();
        assert_eq!(
            ok.since,
            Some(
                DateTime::parse_from_rfc3339("2026-12-01T10:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc)
            )
        );
        assert_eq!(ok.event_types, vec!["downloadImported".to_string()]);
        assert!(ok.include_artist);
        assert!(!ok.include_album);
        assert!(ok.include_track);
        assert!(ok.ascending);
        assert_eq!(ok.page, None);

        for bad in [
            None,
            Some("date=2026-12-01"),
            Some("date=2026-12-01T12:00:00"),
            Some("date=2026-12-01T00:00:00Z&date=2026-12-02T00:00:00Z"),
            Some("date=2026-12-01T00:00:00Z&eventType=1,2"),
            Some("date=2026-12-01T00:00:00Z&eventType=1&eventType=2"),
            Some("date=2026-12-01T00:00:00Z&page=1"),
            Some("date=2026-12-01T00:00:00Z&artistId=10"),
        ] {
            let err = parse_since_query(bad).err().unwrap();
            assert_eq!(err.status(), StatusCode::BAD_REQUEST);
        }
    }

    #[test]
    fn lidarr_history_artist_requires_artist_id_and_orders_newest_first() {
        let ok = parse_artist_query(Some(
            "artistId=10&albumId=100&eventType=grabbed&includeArtist=true&includeAlbum=true&includeTrack=false",
        ))
        .unwrap();
        assert_eq!(ok.artist_ids, vec![10]);
        assert_eq!(ok.album_id, Some(100));
        assert_eq!(ok.event_types, vec!["grabbed".to_string()]);
        assert!(ok.include_artist);
        assert!(ok.include_album);
        assert!(!ok.include_track);
        assert!(!ok.ascending);
        assert_eq!(ok.page, None);

        for bad in [
            None,
            Some("albumId=100"),
            Some("artistId=0"),
            Some("artistId=010"),
            Some("artistId=10&artistId=20"),
            Some("artistId=10&artistIds=10"),
            Some("artistId=10&eventType=1,3"),
            Some("artistId=10&page=1"),
        ] {
            let err = parse_artist_query(bad).err().unwrap();
            assert_eq!(err.status(), StatusCode::BAD_REQUEST);
        }
    }

    #[tokio::test]
    async fn lidarr_history_endpoints_enforce_header_auth_and_reject_query_apikey() {
        let ctrl = Arc::new(MockHistoryControl::new(true));
        let app = test_app(Arc::clone(&ctrl));

        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/lidarr/api/v1/history")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let query_key = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/lidarr/api/v1/history?apikey=lidarr-key")
                    .header("x-api-key", "lidarr-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(query_key.status(), StatusCode::UNAUTHORIZED);

        for uri in [
            "/lidarr/api/v1/history",
            "/lidarr/api/v1/history/since?date=2026-12-01T00:00:00Z",
            "/lidarr/api/v1/history/artist?artistId=10",
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("x-api-key", "lidarr-key")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "uri: {uri}");
        }

        assert_eq!(
            ctrl.queries.lock().unwrap_or_else(|e| e.into_inner()).len(),
            3
        );
    }

    #[tokio::test]
    async fn lidarr_history_endpoints_return_503_when_music_module_disabled() {
        let ctrl = Arc::new(MockHistoryControl::default());
        let app = test_app(Arc::clone(&ctrl));

        for uri in [
            "/lidarr/api/v1/history",
            "/lidarr/api/v1/history/since?date=2026-12-01T00:00:00Z",
            "/lidarr/api/v1/history/artist?artistId=10",
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("x-api-key", "lidarr-key")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "uri: {uri}");
        }

        assert!(ctrl
            .queries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty());
    }
}
