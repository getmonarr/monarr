//! Shared Sonarr/Radarr v3 video history endpoints (`/api/v3/history/since`, `/series`, `/movie`).

use crate::arr_compat::{check_arr_auth, unauth_response, ArrCompatDomain};
use crate::{json_err, monarr_err_response, WebAppState};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use monarr_core::VideoHistoryQuery;
use serde_json::Value;
use std::collections::HashSet;

const SONARR_EVENT_TYPES: &[&str] = &[
    "unknown",
    "grabbed",
    "seriesFolderImported",
    "downloadFolderImported",
    "downloadFailed",
    "episodeFileDeleted",
    "episodeFileRenamed",
    "downloadIgnored",
];

const RADARR_EVENT_TYPES: &[&str] = &[
    "unknown",
    "grabbed",
    "downloadFolderImported",
    "downloadFailed",
    "movieFileDeleted",
    "movieFolderImported",
    "movieFileRenamed",
    "downloadIgnored",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HistoryMode {
    Since,
    Item,
}

pub(crate) async fn history_since(
    st: WebAppState,
    domain: ArrCompatDomain,
    headers: HeaderMap,
    raw_query: Option<String>,
) -> Response {
    handle_video_history(st, domain, HistoryMode::Since, headers, raw_query).await
}

pub(crate) async fn history_series(
    st: WebAppState,
    headers: HeaderMap,
    raw_query: Option<String>,
) -> Response {
    handle_video_history(
        st,
        ArrCompatDomain::Sonarr,
        HistoryMode::Item,
        headers,
        raw_query,
    )
    .await
}

pub(crate) async fn history_movie(
    st: WebAppState,
    headers: HeaderMap,
    raw_query: Option<String>,
) -> Response {
    handle_video_history(
        st,
        ArrCompatDomain::Radarr,
        HistoryMode::Item,
        headers,
        raw_query,
    )
    .await
}

async fn handle_video_history(
    st: WebAppState,
    domain: ArrCompatDomain,
    mode: HistoryMode,
    headers: HeaderMap,
    raw_query: Option<String>,
) -> Response {
    let auth_apikey = extract_auth_apikey(raw_query.as_deref());
    if !check_arr_auth(&st.cfg, domain, &headers, auth_apikey.as_deref()) {
        return unauth_response();
    }

    let query = match parse_video_history_query(domain, mode, raw_query.as_deref()) {
        Ok(q) => q,
        Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
    };

    match st.control.video_history(domain.media_kind(), query).await {
        Ok(Value::Array(rows)) => Json(Value::Array(rows)).into_response(),
        Ok(_) => json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "video history backend returned a non-array payload",
        ),
        Err(e) => monarr_err_response(&e),
    }
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(raw: &str) -> std::result::Result<String, &'static str> {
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
                    return Err("malformed percent-encoding in query parameter");
                }
                let hi = hex_nibble(bytes[i + 1])
                    .ok_or("malformed percent-encoding in query parameter")?;
                let lo = hex_nibble(bytes[i + 2])
                    .ok_or("malformed percent-encoding in query parameter")?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| "non-UTF-8 query parameter")
}

fn split_query_pairs(
    raw_query: Option<&str>,
) -> std::result::Result<Vec<(String, String)>, String> {
    let Some(raw) = raw_query.filter(|s| !s.is_empty()) else {
        return Ok(Vec::new());
    };
    let mut pairs = Vec::new();
    for part in raw.split('&') {
        if part.is_empty() {
            continue;
        }
        let (raw_k, raw_v) = part.split_once('=').unwrap_or((part, ""));
        let key = percent_decode(raw_k).map_err(str::to_string)?;
        let val = percent_decode(raw_v).map_err(str::to_string)?;
        pairs.push((key, val));
    }
    Ok(pairs)
}

/// Extract `apikey` for pre-validation auth without rejecting malformed/duplicate query params
/// before authentication is enforced.
fn extract_auth_apikey(raw_query: Option<&str>) -> Option<String> {
    let raw = raw_query.filter(|s| !s.is_empty())?;
    let mut found: Option<String> = None;
    let mut count = 0usize;
    for part in raw.split('&') {
        if part.is_empty() {
            continue;
        }
        let (raw_k, raw_v) = part.split_once('=').unwrap_or((part, ""));
        let Ok(key) = percent_decode(raw_k) else {
            continue;
        };
        if key == "apikey" {
            count += 1;
            if count > 1 {
                return None;
            }
            found = percent_decode(raw_v).ok();
        }
    }
    found
}

fn parse_exact_bool(name: &str, raw: &str) -> std::result::Result<bool, String> {
    match raw {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(format!(
            "query parameter '{name}' must be 'true' or 'false'"
        )),
    }
}

fn parse_positive_u64(name: &str, raw: &str) -> std::result::Result<u64, String> {
    let val = raw
        .parse::<u64>()
        .map_err(|_| format!("query parameter '{name}' must be a positive integer"))?;
    if val == 0 {
        return Err(format!(
            "query parameter '{name}' must be a positive integer"
        ));
    }
    Ok(val)
}

fn parse_nonnegative_i32(name: &str, raw: &str) -> std::result::Result<i32, String> {
    let val = raw
        .parse::<i32>()
        .map_err(|_| format!("query parameter '{name}' must be a non-negative integer"))?;
    if val < 0 {
        return Err(format!("query parameter '{name}' must be non-negative"));
    }
    Ok(val)
}

fn parse_rfc3339_utc(name: &str, raw: &str) -> std::result::Result<DateTime<Utc>, String> {
    if raw.is_empty() {
        return Err(format!(
            "query parameter '{name}' must be a valid RFC3339 timestamp"
        ));
    }
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|_| format!("query parameter '{name}' must be a valid RFC3339 timestamp"))
}

fn validate_event_type(domain: ArrCompatDomain, raw: &str) -> std::result::Result<String, String> {
    let allowed = match domain {
        ArrCompatDomain::Sonarr => SONARR_EVENT_TYPES,
        ArrCompatDomain::Radarr => RADARR_EVENT_TYPES,
    };
    if allowed.contains(&raw) {
        Ok(raw.to_string())
    } else {
        Err("unsupported 'eventType' for this domain".to_string())
    }
}

pub(crate) fn parse_video_history_query(
    domain: ArrCompatDomain,
    mode: HistoryMode,
    raw_query: Option<&str>,
) -> std::result::Result<VideoHistoryQuery, String> {
    let pairs = split_query_pairs(raw_query)?;
    let mut seen = HashSet::with_capacity(pairs.len());

    let mut since: Option<DateTime<Utc>> = None;
    let mut item_id: Option<u64> = None;
    let mut season: Option<i32> = None;
    let mut event_type: Option<String> = None;
    let mut include_item = false;
    let mut include_episode = false;

    for (key, val) in pairs {
        if key.is_empty() {
            return Err("empty query parameter name".to_string());
        }
        if !seen.insert(key.clone()) {
            return Err(format!("duplicate query parameter '{key}'"));
        }

        match key.as_str() {
            "apikey" => {}
            "date" => {
                if mode != HistoryMode::Since {
                    return Err(
                        "query parameter 'date' is only valid on /history/since".to_string()
                    );
                }
                since = Some(parse_rfc3339_utc("date", &val)?);
            }
            "seriesId" => {
                if domain != ArrCompatDomain::Sonarr || mode != HistoryMode::Item {
                    return Err(
                        "query parameter 'seriesId' is only valid on Sonarr /history/series"
                            .to_string(),
                    );
                }
                item_id = Some(parse_positive_u64("seriesId", &val)?);
            }
            "movieId" => {
                if domain != ArrCompatDomain::Radarr || mode != HistoryMode::Item {
                    return Err(
                        "query parameter 'movieId' is only valid on Radarr /history/movie"
                            .to_string(),
                    );
                }
                item_id = Some(parse_positive_u64("movieId", &val)?);
            }
            "seasonNumber" => {
                if domain != ArrCompatDomain::Sonarr || mode != HistoryMode::Item {
                    return Err(
                        "query parameter 'seasonNumber' is only valid on Sonarr /history/series"
                            .to_string(),
                    );
                }
                season = Some(parse_nonnegative_i32("seasonNumber", &val)?);
            }
            "eventType" => {
                event_type = Some(validate_event_type(domain, &val)?);
            }
            "includeSeries" => {
                if domain != ArrCompatDomain::Sonarr {
                    return Err(
                        "query parameter 'includeSeries' is not supported for Radarr".to_string(),
                    );
                }
                include_item = parse_exact_bool("includeSeries", &val)?;
            }
            "includeEpisode" => {
                if domain != ArrCompatDomain::Sonarr {
                    return Err(
                        "query parameter 'includeEpisode' is not supported for Radarr".to_string(),
                    );
                }
                include_episode = parse_exact_bool("includeEpisode", &val)?;
            }
            "includeMovie" => {
                if domain != ArrCompatDomain::Radarr {
                    return Err(
                        "query parameter 'includeMovie' is not supported for Sonarr".to_string()
                    );
                }
                include_item = parse_exact_bool("includeMovie", &val)?;
            }
            _ => {
                return Err(format!("unknown query parameter '{key}'"));
            }
        }
    }

    match (domain, mode) {
        (_, HistoryMode::Since) if since.is_none() => {
            return Err("missing required query parameter 'date'".to_string());
        }
        (ArrCompatDomain::Sonarr, HistoryMode::Item) if item_id.is_none() => {
            return Err("missing required query parameter 'seriesId'".to_string());
        }
        (ArrCompatDomain::Radarr, HistoryMode::Item) if item_id.is_none() => {
            return Err("missing required query parameter 'movieId'".to_string());
        }
        _ => {}
    }

    Ok(VideoHistoryQuery {
        since,
        item_id,
        season,
        event_type,
        include_item,
        include_episode,
        ascending: mode == HistoryMode::Since,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{build_router, WebAppState};
    use async_trait::async_trait;
    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use monarr_core::config::WebConfig;
    use monarr_core::{EventBus, MediaKind, ModuleDescriptor, ModuleId, Result, SecretString};
    use monarr_kernel::ControlPlane;
    use serde_json::json;
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    #[test]
    fn video_history_query_accepts_valid_sonarr_and_radarr_since_and_item_filters() {
        let sonarr_since = parse_video_history_query(
            ArrCompatDomain::Sonarr,
            HistoryMode::Since,
            Some("date=2026-12-01T10%3A20%3A30Z&eventType=downloadFolderImported&includeSeries=true&includeEpisode=false&apikey=ignored"),
        )
        .unwrap();
        assert_eq!(
            sonarr_since.since,
            Some(
                DateTime::parse_from_rfc3339("2026-12-01T10:20:30Z")
                    .unwrap()
                    .with_timezone(&Utc)
            )
        );
        assert_eq!(sonarr_since.item_id, None);
        assert_eq!(sonarr_since.season, None);
        assert_eq!(
            sonarr_since.event_type.as_deref(),
            Some("downloadFolderImported")
        );
        assert!(sonarr_since.include_item);
        assert!(!sonarr_since.include_episode);
        assert!(sonarr_since.ascending);

        let radarr_since = parse_video_history_query(
            ArrCompatDomain::Radarr,
            HistoryMode::Since,
            Some("date=2026-12-01T12%3A00%3A00%2B02%3A00&eventType=movieFolderImported&includeMovie=true"),
        )
        .unwrap();
        assert_eq!(
            radarr_since.since,
            Some(
                DateTime::parse_from_rfc3339("2026-12-01T10:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc)
            )
        );
        assert_eq!(
            radarr_since.event_type.as_deref(),
            Some("movieFolderImported")
        );
        assert!(radarr_since.include_item);
        assert!(!radarr_since.include_episode);
        assert!(radarr_since.ascending);

        let sonarr_item = parse_video_history_query(
            ArrCompatDomain::Sonarr,
            HistoryMode::Item,
            Some("seriesId=42&seasonNumber=0&eventType=episodeFileRenamed&includeSeries=false&includeEpisode=true"),
        )
        .unwrap();
        assert_eq!(sonarr_item.since, None);
        assert_eq!(sonarr_item.item_id, Some(42));
        assert_eq!(sonarr_item.season, Some(0));
        assert_eq!(
            sonarr_item.event_type.as_deref(),
            Some("episodeFileRenamed")
        );
        assert!(!sonarr_item.include_item);
        assert!(sonarr_item.include_episode);
        assert!(!sonarr_item.ascending);

        let radarr_item = parse_video_history_query(
            ArrCompatDomain::Radarr,
            HistoryMode::Item,
            Some("movieId=99&eventType=movieFileDeleted&includeMovie=true"),
        )
        .unwrap();
        assert_eq!(radarr_item.since, None);
        assert_eq!(radarr_item.item_id, Some(99));
        assert_eq!(radarr_item.season, None);
        assert_eq!(radarr_item.event_type.as_deref(), Some("movieFileDeleted"));
        assert!(radarr_item.include_item);
        assert!(!radarr_item.include_episode);
        assert!(!radarr_item.ascending);
    }

    #[test]
    fn video_history_query_rejects_unknown_duplicated_wrong_domain_and_malformed_filters() {
        let invalid_cases = [
            // Missing required parameters
            (ArrCompatDomain::Sonarr, HistoryMode::Since, None),
            (ArrCompatDomain::Radarr, HistoryMode::Since, Some("")),
            (
                ArrCompatDomain::Sonarr,
                HistoryMode::Item,
                Some("seasonNumber=1"),
            ),
            (
                ArrCompatDomain::Radarr,
                HistoryMode::Item,
                Some("includeMovie=true"),
            ),
            // Malformed values
            (
                ArrCompatDomain::Sonarr,
                HistoryMode::Since,
                Some("date=not-a-date"),
            ),
            (
                ArrCompatDomain::Sonarr,
                HistoryMode::Since,
                Some("date=2026-12-01"),
            ),
            (
                ArrCompatDomain::Sonarr,
                HistoryMode::Since,
                Some("date=2026-12-01T00%ZZ00%3A00Z"),
            ),
            (
                ArrCompatDomain::Sonarr,
                HistoryMode::Item,
                Some("seriesId=0"),
            ),
            (
                ArrCompatDomain::Sonarr,
                HistoryMode::Item,
                Some("seriesId=abc"),
            ),
            (
                ArrCompatDomain::Radarr,
                HistoryMode::Item,
                Some("movieId=0"),
            ),
            (
                ArrCompatDomain::Sonarr,
                HistoryMode::Item,
                Some("seriesId=1&seasonNumber=-1"),
            ),
            (
                ArrCompatDomain::Sonarr,
                HistoryMode::Item,
                Some("seriesId=1&seasonNumber=abc"),
            ),
            // Wrong mode / wrong domain filters
            (
                ArrCompatDomain::Sonarr,
                HistoryMode::Since,
                Some("date=2026-12-01T00:00:00Z&seriesId=1"),
            ),
            (
                ArrCompatDomain::Sonarr,
                HistoryMode::Since,
                Some("date=2026-12-01T00:00:00Z&seasonNumber=1"),
            ),
            (
                ArrCompatDomain::Radarr,
                HistoryMode::Item,
                Some("movieId=1&seasonNumber=1"),
            ),
            (
                ArrCompatDomain::Sonarr,
                HistoryMode::Item,
                Some("seriesId=1&date=2026-12-01T00:00:00Z"),
            ),
            (
                ArrCompatDomain::Sonarr,
                HistoryMode::Item,
                Some("seriesId=1&movieId=2"),
            ),
            (
                ArrCompatDomain::Radarr,
                HistoryMode::Item,
                Some("movieId=1&seriesId=2"),
            ),
            (
                ArrCompatDomain::Sonarr,
                HistoryMode::Since,
                Some("date=2026-12-01T00:00:00Z&includeMovie=true"),
            ),
            (
                ArrCompatDomain::Radarr,
                HistoryMode::Since,
                Some("date=2026-12-01T00:00:00Z&includeSeries=true"),
            ),
            (
                ArrCompatDomain::Radarr,
                HistoryMode::Since,
                Some("date=2026-12-01T00:00:00Z&includeEpisode=true"),
            ),
            // Non-canonical / cross-domain eventType
            (
                ArrCompatDomain::Sonarr,
                HistoryMode::Since,
                Some("date=2026-12-01T00:00:00Z&eventType=movieFileDeleted"),
            ),
            (
                ArrCompatDomain::Radarr,
                HistoryMode::Since,
                Some("date=2026-12-01T00:00:00Z&eventType=episodeFileDeleted"),
            ),
            (
                ArrCompatDomain::Sonarr,
                HistoryMode::Since,
                Some("date=2026-12-01T00:00:00Z&eventType=Grabbed"),
            ),
            (
                ArrCompatDomain::Sonarr,
                HistoryMode::Since,
                Some("date=2026-12-01T00:00:00Z&eventType=1"),
            ),
            // Non-exact booleans
            (
                ArrCompatDomain::Sonarr,
                HistoryMode::Since,
                Some("date=2026-12-01T00:00:00Z&includeSeries=1"),
            ),
            (
                ArrCompatDomain::Sonarr,
                HistoryMode::Since,
                Some("date=2026-12-01T00:00:00Z&includeEpisode=TRUE"),
            ),
            (
                ArrCompatDomain::Radarr,
                HistoryMode::Since,
                Some("date=2026-12-01T00:00:00Z&includeMovie=yes"),
            ),
            // Duplicated parameters
            (
                ArrCompatDomain::Sonarr,
                HistoryMode::Since,
                Some("date=2026-12-01T00:00:00Z&date=2026-12-02T00:00:00Z"),
            ),
            (
                ArrCompatDomain::Sonarr,
                HistoryMode::Item,
                Some("seriesId=1&seriesId=2"),
            ),
            (
                ArrCompatDomain::Radarr,
                HistoryMode::Item,
                Some("movieId=1&includeMovie=true&includeMovie=false"),
            ),
            (
                ArrCompatDomain::Sonarr,
                HistoryMode::Item,
                Some("seriesId=1&apikey=a&apikey=b"),
            ),
            // Unknown parameters
            (
                ArrCompatDomain::Sonarr,
                HistoryMode::Since,
                Some("date=2026-12-01T00:00:00Z&page=1"),
            ),
            (
                ArrCompatDomain::Radarr,
                HistoryMode::Item,
                Some("movieId=1&foo=bar"),
            ),
            (
                ArrCompatDomain::Radarr,
                HistoryMode::Item,
                Some("movieId=1&=bar"),
            ),
        ];

        for (domain, mode, raw) in invalid_cases {
            let res = parse_video_history_query(domain, mode, raw);
            assert!(
                res.is_err(),
                "expected error for domain={domain:?} mode={mode:?} raw={raw:?}, got {res:?}"
            );
        }
    }

    #[derive(Default)]
    struct VideoHistoryMockControl {
        calls: Mutex<Vec<(MediaKind, VideoHistoryQuery)>>,
    }

    #[async_trait]
    impl ControlPlane for VideoHistoryMockControl {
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
        async fn toggle_module(&self, _id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(monarr_core::MonarrError::ModuleUnavailable("mock".into()))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn video_history(&self, kind: MediaKind, query: VideoHistoryQuery) -> Result<Value> {
            self.calls.lock().unwrap().push((kind, query.clone()));
            Ok(json!([{
                "id": 1,
                "eventType": query.event_type.unwrap_or_else(|| "grabbed".to_string()),
            }]))
        }
    }

    #[tokio::test]
    async fn video_history_router_enforces_auth_first_rejects_invalid_without_side_effects_and_returns_bare_array(
    ) {
        let mock = Arc::new(VideoHistoryMockControl::default());
        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    enable_sonarr_compat: true,
                    enable_radarr_compat: true,
                    sonarr_compat_api_key: Some(SecretString::new("sonarr-secret-xyz")),
                    radarr_compat_api_key: Some(SecretString::new("radarr-secret-xyz")),
                    ..Default::default()
                },
                control: Arc::clone(&mock) as Arc<dyn ControlPlane>,
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        // 1. Auth checked FIRST even when query is malformed or has unknown params
        for uri in [
            "/sonarr/api/v3/history/since?unknown=1",
            "/sonarr/api/v3/history/series?seriesId=bad",
            "/radarr/api/v3/history/since?date=bad",
            "/radarr/api/v3/history/movie?movieId=1&apikey=wrong",
        ] {
            let resp = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "uri={uri}");
        }
        assert!(mock.calls.lock().unwrap().is_empty());

        // 2. Authenticated invalid requests fail with 400 and never invoke ControlPlane or leak secrets
        for (uri, key) in [
            ("/sonarr/api/v3/history/since?date=bad&apikey=sonarr-secret-xyz", "sonarr-secret-xyz"),
            ("/sonarr/api/v3/history/series?seriesId=1&seasonNumber=-1", "sonarr-secret-xyz"),
            ("/sonarr/api/v3/history/series?seriesId=1&includeMovie=true", "sonarr-secret-xyz"),
            ("/radarr/api/v3/history/since?date=2026-12-01T00:00:00Z&eventType=episodeFileDeleted", "radarr-secret-xyz"),
            ("/radarr/api/v3/history/movie?movieId=1&movieId=2", "radarr-secret-xyz"),
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("X-Api-Key", key)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "uri={uri}");
            let body = to_bytes(resp.into_body(), 1024 * 64).await.unwrap();
            let text = String::from_utf8_lossy(&body);
            assert!(!text.contains(key), "error leaked secret for uri={uri}");
        }
        assert!(mock.calls.lock().unwrap().is_empty());

        // 3. Authenticated valid requests return bare JSON arrays and pass exact VideoHistoryQuery
        let valid_requests = [
            (
                "/sonarr/api/v3/history/since?date=2026-12-01T00:00:00Z&includeSeries=true&includeEpisode=true",
                "sonarr-secret-xyz",
                MediaKind::Tv,
                true,
            ),
            (
                "/sonarr/api/v3/history/series?seriesId=12&seasonNumber=2&eventType=grabbed",
                "sonarr-secret-xyz",
                MediaKind::Tv,
                false,
            ),
            (
                "/radarr/api/v3/history/since?date=2026-12-01T00:00:00Z&includeMovie=true",
                "radarr-secret-xyz",
                MediaKind::Movie,
                true,
            ),
            (
                "/radarr/api/v3/history/movie?movieId=34&eventType=movieFileRenamed",
                "radarr-secret-xyz",
                MediaKind::Movie,
                false,
            ),
        ];

        for (uri, key, expected_kind, expected_asc) in valid_requests {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("X-Api-Key", key)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "uri={uri}");
            let bytes = to_bytes(resp.into_body(), 1024 * 64).await.unwrap();
            let val: Value = serde_json::from_slice(&bytes).unwrap();
            assert!(val.is_array(), "expected bare array for uri={uri}");
            assert_eq!(val.as_array().unwrap().len(), 1);
            let calls = mock.calls.lock().unwrap();
            let last = calls.last().unwrap();
            assert_eq!(last.0, expected_kind);
            assert_eq!(last.1.ascending, expected_asc);
        }
        assert_eq!(mock.calls.lock().unwrap().len(), 4);

        // 4. Disabled compat gates reject the new history routes
        let gated_app = build_router(
            WebAppState {
                cfg: WebConfig::default(),
                control: Arc::clone(&mock) as Arc<dyn ControlPlane>,
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );
        for uri in [
            "/sonarr/api/v3/history/since?date=2026-12-01T00:00:00Z",
            "/sonarr/api/v3/history/series?seriesId=1",
            "/radarr/api/v3/history/since?date=2026-12-01T00:00:00Z",
            "/radarr/api/v3/history/movie?movieId=1",
        ] {
            let resp = gated_app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "gated uri={uri}");
        }
    }
}
